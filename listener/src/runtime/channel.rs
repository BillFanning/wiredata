//! Channel orchestration: wiring a transport to its pipeline and driving the
//! Channel lifecycle (spec §10, §97, §110, §111).
//!
//! `spawn_monitored_channel` is the runtime's per-Channel setup for a single
//! data-bearing transport (Serial or UDP): it creates the bounded
//! Transport→Pipeline queue (§97.2), spawns the pipeline task, hands the
//! transport its `out` sender, and adds the fault monitor. The returned
//! `MonitoredChannel` owns the cancellation tokens and join handles for
//! shutdown.
//!
//! `spawn_channel_tasks` is the lower-level primitive: it takes an externally
//! supplied event sender (so many channels can share one event stream) and
//! returns the raw `ChannelTasks`.
//!
//! Two shutdown paths:
//! - graceful (§110): stop reception first, then let the pipeline drain the
//!   already-queued accepted data before finishing.
//! - forced (§111, §113): cancel both halves at once without guaranteeing the
//!   backlog is drained.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config::MatchRule;
use crate::core::{ChannelId, RecordingTap, RuntimeEvent};
use crate::display::{DisplayView, RenderedOutput};
use crate::record::Recording;
use crate::transport::{
    DataTransportRunner, ReceivedData, SerialStallState, TransportJoinHandle, TransportNotice,
    TransportOutcome,
};

use super::lifecycle::Run;
use super::pipeline::{
    run_channel, ChannelPipeline, DisplayPause, DisplayRecordingSettings, PipelineCapacities,
    RawRecordingSettings,
};
use super::snapshot::{ChannelSnapshot, ChannelStats, PipelineRequest, StreamDelta};

/// Match Rule wiring for a Channel (§50.2, §165): the compiled rules plus the
/// optional Raw recording settings a `Record` action needs to lazily create a
/// recording. Bundled so the long `spawn_*` signatures gain one parameter, not two.
pub(crate) struct MatchSetup {
    pub(crate) rules: Vec<MatchRule>,
    /// The Channel's recording-fault tally, which outlives this run.
    pub(crate) recording_faults: RecordingFaultTally,
    /// The Channel's rule-firing tally, which outlives this run.
    pub(crate) match_firings: MatchFiringTally,
    /// The Channel's tally of datagrams the operating system dropped, which
    /// outlives this run.
    pub(crate) kernel_drops: KernelDropTally,
    pub(crate) recording_settings: Option<RawRecordingSettings>,
    /// Display sibling of `recording_settings` (§50.2/§54): what a match-triggered
    /// `Record { target: Display | Both }` needs to lazily create the `.disp`.
    pub(crate) display_recording_settings: Option<DisplayRecordingSettings>,
    /// "Record on start" (§53): the pipeline begins recording at startup. Set when the
    /// channel's `raw_recording.enabled` is true and a destination is configured.
    pub(crate) auto_begin_recording: bool,
    /// "Record on start" for the Display recording (§54): set from the
    /// channel's `display_recording.enabled`.
    pub(crate) auto_begin_display_recording: bool,
    /// The previous run's diagnostics, so a restarted Channel keeps its log across a
    /// stop/start within a session (§88). Empty for a first start.
    pub(crate) prior_diagnostics: Vec<crate::diagnostics::Diagnostic>,
    /// The configured Channel name, for diagnostics and the event log (§118).
    /// `None` names the Channel by its UUID.
    pub(crate) channel_name: Option<String>,
}

/// The recording faults and gaps a Channel has had, Raw then Display,
/// counted where the pipeline raises them rather than from the event queue
/// (LC-2). That queue is shared by every Channel and drops an event when it
/// is full, so a summary that counted events under-reported exactly the
/// runs that were busiest. The Channel's record holds it and each run's
/// pipeline adds to it, so it spans reconnects.
///
/// It also keeps whether each recording was failing when its latest run
/// stopped, which makes a CLI run degraded (ADR-107).
#[derive(Clone, Debug, Default)]
pub struct RecordingFaultTally(Arc<Tally>);

#[derive(Debug, Default)]
struct Tally {
    faults: [AtomicU64; 2],
    down_at_stop: [AtomicBool; 2],
}

fn slot(tap: RecordingTap) -> usize {
    match tap {
        RecordingTap::Raw => 0,
        RecordingTap::Display => 1,
    }
}

impl RecordingFaultTally {
    pub(crate) fn note(&self, tap: RecordingTap) {
        self.add(tap, 1);
    }

    pub(crate) fn add(&self, tap: RecordingTap, count: u64) {
        self.0.faults[slot(tap)].fetch_add(count, Ordering::Relaxed);
    }

    /// Faults and gaps so far, Raw then Display.
    pub fn counts(&self) -> [u64; 2] {
        [
            self.0.faults[0].load(Ordering::Relaxed),
            self.0.faults[1].load(Ordering::Relaxed),
        ]
    }

    /// Note how a recording's run ended: `true` when it was not recording
    /// at the stop. Each stop replaces the last, so a recording that failed
    /// in one run and worked in the next reads as working.
    pub(crate) fn note_stop(&self, tap: RecordingTap, down: bool) {
        self.0.down_at_stop[slot(tap)].store(down, Ordering::Relaxed);
    }

    /// Whether each recording, Raw then Display, was not recording when its
    /// latest run stopped: in a gap, faulted while stopping, or never begun.
    pub fn down_at_stop(&self) -> [bool; 2] {
        [
            self.0.down_at_stop[0].load(Ordering::Relaxed),
            self.0.down_at_stop[1].load(Ordering::Relaxed),
        ]
    }
}

/// How many times each of a Channel's Match Rules has fired, by its place
/// in the Channel's rule list, over every run of the Channel. Counted where
/// the rules fire, so none is lost with an event the queue dropped (LC-2);
/// the CLI's summary gives the totals (ADR-108). A rule list changed between
/// runs keeps counting by place.
#[derive(Clone, Debug, Default)]
pub struct MatchFiringTally(Arc<std::sync::Mutex<Vec<u64>>>);

impl MatchFiringTally {
    pub(crate) fn note(&self, rank: usize) {
        let mut counts = crate::core::sync::lock_recover(&self.0);
        if counts.len() <= rank {
            counts.resize(rank + 1, 0);
        }
        counts[rank] += 1;
    }

    /// Firings so far, by the rule's place in the list; a rule that has not
    /// fired may be missing from the end.
    pub fn counts(&self) -> Vec<u64> {
        crate::core::sync::lock_recover(&self.0).clone()
    }
}

/// Datagrams the operating system dropped on a Channel's UDP sockets over
/// every run of the Channel, and whether a run could not count them. Counted
/// in the pipeline as Linux reports them, so the CLI's summary can give the
/// total (ADR-111).
#[derive(Clone, Debug, Default)]
pub struct KernelDropTally(Arc<std::sync::Mutex<KernelDrops>>);

/// What a [`KernelDropTally`] holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KernelDrops {
    /// Datagrams dropped, at least: Linux reports drops when the next
    /// datagram arrives, so the last ones of a run may go uncounted.
    pub dropped: u64,
    /// A run of the Channel was on a system that cannot count them.
    pub uncountable: bool,
}

impl KernelDropTally {
    pub(crate) fn add(&self, dropped: u64) {
        let mut drops = crate::core::sync::lock_recover(&self.0);
        drops.dropped = drops.dropped.saturating_add(dropped);
    }

    pub(crate) fn note_uncountable(&self) {
        crate::core::sync::lock_recover(&self.0).uncountable = true;
    }

    pub fn get(&self) -> KernelDrops {
        *crate::core::sync::lock_recover(&self.0)
    }
}

impl MatchSetup {
    /// No Match Rules (test-only standalone channels).
    #[cfg(test)]
    pub(crate) fn none() -> Self {
        Self {
            rules: Vec::new(),
            recording_faults: RecordingFaultTally::default(),
            match_firings: MatchFiringTally::default(),
            kernel_drops: KernelDropTally::default(),
            recording_settings: None,
            display_recording_settings: None,
            auto_begin_recording: false,
            auto_begin_display_recording: false,
            prior_diagnostics: Vec::new(),
            channel_name: None,
        }
    }
}

/// Bounded request channel for on-demand snapshots (§137, ADR-006). Tiny: a
/// requester sends a oneshot reply and awaits; the pipeline answers between reads.
const SNAPSHOT_REQUESTS: usize = 8;

/// How long a status request waits for the pipeline's reply. A healthy
/// pipeline answers within one loop pass (milliseconds); the longest honest
/// delay is a Begin landing detached stops (`RETIRE_WAIT`), which a status
/// poll should not wait out. 300 ms keeps a poll that visits every Channel
/// in turn responsive even when a few of them are stuck, yet is long enough
/// that a briefly busy pipeline is not mistaken for a stuck one.
const STATUS_REPLY_WAIT: Duration = Duration::from_millis(300);

/// How long a command waits for a bounded queue to take it: a recording
/// command for the pipeline, or a control-line command for a serial reader.
/// The GUI's driver awaits the hand-off, so the wait must be short for the same
/// reason as [`STATUS_REPLY_WAIT`], and the same figure serves: a healthy
/// consumer takes a command in microseconds, and a full queue means the
/// consumer is stuck. Only the hand-off is bounded, as there is no reply.
pub(crate) const COMMAND_HANDOFF_WAIT: Duration = STATUS_REPLY_WAIT;

/// How long one round of status polling may run before it leaves the Channels
/// it has not reached for the next round: two request waits, so that a few
/// unresponsive Channels cannot multiply [`STATUS_REPLY_WAIT`] by their number
/// and hold up every other Channel's readout.
pub(crate) const POLL_ROUND_LIMIT: Duration =
    Duration::from_millis(2 * STATUS_REPLY_WAIT.as_millis() as u64);

/// Why a command was not handed to a Channel's queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HandOffError {
    /// The receiving task has ended.
    Ended,
    /// The queue stayed full for [`COMMAND_HANDOFF_WAIT`].
    TimedOut,
}

/// Put `command` on a bounded queue, waiting at most [`COMMAND_HANDOFF_WAIT`].
pub(crate) async fn hand_off<T>(sender: &Sender<T>, command: T) -> Result<(), HandOffError> {
    sender
        .send_timeout(command, COMMAND_HANDOFF_WAIT)
        .await
        .map_err(|err| match err {
            tokio::sync::mpsc::error::SendTimeoutError::Timeout(_) => HandOffError::TimedOut,
            tokio::sync::mpsc::error::SendTimeoutError::Closed(_) => HandOffError::Ended,
        })
}

/// Bounded capacity for the transport-notice channel (§95, §101, ADR-007).
///
/// Advisory stall notices are bounded and use `try_send` (§99): blocking the live
/// reader to announce a reader stall would cause the very stall being reported.
/// The capacity is large enough for a short burst. Every data-transport monitor also retains a
/// sender for its one terminal fault cause; that post-reception path awaits capacity
/// through [`report_transport_fault`] instead of dropping (ADR-020).
pub(crate) const TRANSPORT_NOTICES: usize = 16;

/// Deliver a terminal transport fault to the pipeline after reception has ended.
///
/// Unlike advisory notices emitted from a live receive loop, this path may await
/// bounded capacity: no reader remains to stall, and losing the terminal cause
/// would leave the retained diagnostics unable to explain the faulted state.
/// Returns whether the pipeline was still there to take it.
pub(crate) async fn report_transport_fault(
    notices: &Sender<TransportNotice>,
    channel_id: ChannelId,
    cause: String,
) -> bool {
    notices
        .send(TransportNotice::TransportFaulted { channel_id, cause })
        .await
        .is_ok()
}

/// Record why a Channel faulted: in its pipeline's diagnostics when the pipeline
/// is there to take the notice, otherwise straight in the event log (§118). A
/// pipeline that ended unexpectedly cannot record its own end, and the cause
/// must not be lost with it.
async fn record_fault_cause(
    notices: &Sender<TransportNotice>,
    channel_id: ChannelId,
    channel_name: &str,
    cause: String,
) {
    if report_transport_fault(notices, channel_id, cause.clone()).await {
        return;
    }
    let diagnostic =
        crate::diagnostics::Diagnostic::error(format!("fault on channel {channel_name}: {cause}"));
    crate::diagnostics::emit_to_event_log(channel_name, channel_id, &diagnostic);
}

/// The transport + pipeline tasks for one Channel. A plain holder, destructured
/// by [`spawn_monitored_channel`], which does its own transport-outcome
/// monitoring.
pub(crate) struct ChannelTasks {
    pub(crate) channel_id: ChannelId,
    pub(crate) transport_cancel: CancellationToken,
    pub(crate) pipeline_cancel: CancellationToken,
    pub(crate) transport: TransportJoinHandle,
    pub(crate) pipeline_task: JoinHandle<ChannelPipeline>,
    pub(crate) display_pause: DisplayPause,
    /// Sender for snapshot/stats requests served by the pipeline task while it runs.
    pub(crate) requests: Sender<PipelineRequest>,
}

/// Wire a bound data-bearing transport to a fresh pipeline and start both tasks,
/// emitting events into the supplied sender (§97.2, §102, §137).
// Internal wiring with distinct, meaningful per-channel inputs.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_channel_tasks<R: DataTransportRunner>(
    channel_id: ChannelId,
    runner: R,
    // A pre-built byte-exact Raw recorder (§53); production channels leave this
    // `None` and begin recording lazily via the recording settings (§55).
    raw_recorder: Option<Recording<Arc<ReceivedData>>>,
    display_recorder: Option<(DisplayView, Recording<RenderedOutput>)>,
    match_setup: MatchSetup,
    caps: PipelineCapacities,
    run: Run,
    events: Sender<RuntimeEvent>,
    notices_rx: Receiver<TransportNotice>,
    serial_stall_state: Option<SerialStallState>,
) -> ChannelTasks {
    // The bounded Transport→Pipeline queue — the only edge that may stall the
    // reader (§97.1, §99). No unbounded intermediate queue is introduced (§97.2).
    let (ingest_tx, ingest_rx) = mpsc::channel(caps.ingest);

    let mut pipeline = ChannelPipeline::new(channel_id, caps, run)
        .with_event_sender(events)
        .with_recording_fault_tally(match_setup.recording_faults.clone())
        .with_match_firing_tally(match_setup.match_firings.clone())
        .with_kernel_drop_tally(match_setup.kernel_drops.clone());
    if let Some(counter) = runner.socket_drops() {
        pipeline.watch_socket_drops(counter);
    }
    if let Some(name) = match_setup.channel_name {
        pipeline = pipeline.with_channel_name(name);
    }
    if let Some(state) = serial_stall_state {
        pipeline = pipeline.with_serial_stall_state(state);
    }
    // Carry the previous run's diagnostics forward (§88) so a restart keeps its log,
    // before the pipeline records anything new.
    if !match_setup.prior_diagnostics.is_empty() {
        pipeline = pipeline.with_prior_diagnostics(match_setup.prior_diagnostics);
    }
    // Match Rules (§50.2, §165): compile the rules and supply any Raw recording
    // settings a match-triggered `Record` needs before the pipeline starts.
    pipeline = pipeline.with_match_rules(&match_setup.rules);
    if let Some(settings) = match_setup.recording_settings {
        pipeline = pipeline.with_recording_settings(settings);
    }
    if let Some(settings) = match_setup.display_recording_settings {
        pipeline = pipeline.with_display_recording_settings(settings);
    }
    // "Record on start": the pipeline begins recording at startup (via the same path
    // as the live toggle), so it never pre-builds the recorder for this case.
    if match_setup.auto_begin_recording {
        pipeline = pipeline.with_auto_begin_recording();
    }
    if match_setup.auto_begin_display_recording {
        pipeline = pipeline.with_auto_begin_display_recording();
    }
    if let Some(r) = raw_recorder {
        pipeline = pipeline.with_raw_recorder(r);
    }
    if let Some((renderer, recording)) = display_recorder {
        pipeline.set_display_recorder(renderer, recording);
    }
    let display_pause = pipeline.display_pause();

    let transport_cancel = CancellationToken::new();
    let pipeline_cancel = CancellationToken::new();
    let (requests, request_rx) = mpsc::channel(SNAPSHOT_REQUESTS);

    let transport = runner.run(ingest_tx, transport_cancel.clone());
    #[expect(
        clippy::disallowed_methods,
        reason = "MonitoredChannel::stop joins it and logs a panic"
    )]
    let pipeline_task = tokio::spawn(run_channel(
        ingest_rx,
        request_rx,
        notices_rx,
        pipeline,
        pipeline_cancel.clone(),
    ));

    ChannelTasks {
        channel_id,
        transport_cancel,
        pipeline_cancel,
        transport,
        pipeline_task,
        display_pause,
        requests,
    }
}

/// A data Channel's controls plus a fault monitor. The transport's join handle
/// lives in the monitor task — which emits `ChannelFaulted` if the transport
/// ends on a spontaneous fault (§94/§101) — so `stop`/`abort` synchronize on the
/// pipeline draining rather than joining the transport directly.
pub(crate) struct MonitoredChannel {
    transport_cancel: CancellationToken,
    /// Cancels the pipeline half without draining — the §111 forced-stop path,
    /// reached only through the test-only [`abort`](Self::abort) today
    /// (production shutdown bounds the graceful drain instead, §113).
    #[cfg_attr(not(test), allow(dead_code))]
    pipeline_cancel: CancellationToken,
    pipeline_task: JoinHandle<ChannelPipeline>,
    monitor: JoinHandle<()>,
    display_pause: DisplayPause,
    requests: Sender<PipelineRequest>,
}

impl MonitoredChannel {
    /// Swap the request queue for a full one that nothing reads, as a
    /// pipeline stuck outside its request loop has (tests only).
    #[cfg(test)]
    pub(crate) fn fill_requests_for_test(&mut self) {
        let (requests, unread) = mpsc::channel(1);
        requests
            .try_send(PipelineRequest::SetRecording {
                enabled: false,
                settings: None,
            })
            .expect("a queue of one has room");
        // Kept open for the life of the test, so the sender never sees it close.
        std::mem::forget(unread);
        self.requests = requests;
    }

    /// The pause handle for this Channel's Display View (§11, §48).
    pub(crate) fn display_pause(&self) -> &DisplayPause {
        &self.display_pause
    }

    /// Request an on-demand snapshot of the running pipeline (§137, ADR-006).
    /// Returns `None` if the pipeline task has already ended (e.g. after a fault
    /// or stop) — the event stream remains the authoritative liveness signal.
    pub(crate) async fn snapshot(&self) -> Option<ChannelSnapshot> {
        self.ask(PipelineRequest::Snapshot).await
    }

    /// Send one status request and await its reply, for at most
    /// [`STATUS_REPLY_WAIT`] (send included: a stuck pipeline's request queue
    /// fills). `None` when the pipeline has ended *or* did not answer in time —
    /// a pipeline stuck inside `finish` (a recording close on a removed drive)
    /// never reads its requests, and callers already serve the retained state
    /// for `None`, so a poll cannot freeze behind one Channel.
    async fn ask<T>(
        &self,
        request: impl FnOnce(tokio::sync::oneshot::Sender<T>) -> PipelineRequest,
    ) -> Option<T> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tokio::time::timeout(STATUS_REPLY_WAIT, async {
            self.requests.send(request(reply_tx)).await.ok()?;
            reply_rx.await.ok()
        })
        .await
        .ok()
        .flatten()
    }

    /// Cheap O(1) liveness stats for a multi-channel overview (§91.1, ADR-006) —
    /// no stream-buffer copy. `None` if the pipeline task has already ended.
    pub(crate) async fn stats(&self) -> Option<ChannelStats> {
        self.ask(PipelineRequest::Stats).await
    }

    /// Incremental stream bytes since `since` (§87, ADR-009): only what is new, so
    /// a live viewer never re-ships the whole scrollback. `None` if the pipeline
    /// task has already ended.
    pub(crate) async fn stream_delta(&self, since: u64) -> Option<StreamDelta> {
        self.ask(|reply| PipelineRequest::StreamDelta { since, reply })
            .await
    }

    /// Begin/stop Raw recording live, without a restart (§50.2, ADR-012). Fire-and-
    /// forget: `Ok` if the command reached the pipeline's queue, an error if the
    /// task has ended or the queue stayed full for [`COMMAND_HANDOFF_WAIT`]. The
    /// outcome is observed via the next snapshot's recording state (and a
    /// `RecordingFaulted` event on a begin failure, §55).
    pub(crate) async fn set_recording(
        &self,
        enabled: bool,
        settings: Option<RawRecordingSettings>,
    ) -> Result<(), HandOffError> {
        hand_off(
            &self.requests,
            PipelineRequest::SetRecording { enabled, settings },
        )
        .await
    }

    /// Begin/stop **Display** recording live (§54, ADR-012) — the Raw variant's
    /// sibling; same fire-and-forget contract.
    pub(crate) async fn set_display_recording(
        &self,
        enabled: bool,
        settings: Option<DisplayRecordingSettings>,
    ) -> Result<(), HandOffError> {
        hand_off(
            &self.requests,
            PipelineRequest::SetDisplayRecording { enabled, settings },
        )
        .await
    }

    /// Graceful stop (§110): stop reception; the transport's sender drops, the
    /// pipeline drains the accepted backlog and returns, and the monitor ends.
    /// Closing the request queue ends a pipeline whose transport had already
    /// ended on a fault and which was answering status since.
    /// `None` if the pipeline task panicked — its final state (diagnostics,
    /// snapshot) is unrecoverable, but the stop itself still completes rather
    /// than propagating the panic into the orchestrator.
    pub(crate) async fn stop(self) -> Option<ChannelPipeline> {
        drop(self.requests);
        self.transport_cancel.cancel();
        let pipeline = match self.pipeline_task.await {
            Ok(pipeline) => Some(pipeline),
            Err(join_err) => {
                tracing::error!("channel pipeline task failed during stop: {join_err}");
                None
            }
        };
        if let Err(join_err) = self.monitor.await {
            tracing::error!("channel fault monitor failed during stop: {join_err}");
        }
        pipeline
    }

    /// Forced stop (§111, §113): cancel both halves; the backlog may be abandoned.
    /// Test-only today — production shutdown prefers the graceful [`stop`](Self::stop)
    /// under a timeout (`Listener::shutdown`), never an outright abort.
    #[cfg(test)]
    pub(crate) async fn abort(self) -> ChannelPipeline {
        self.transport_cancel.cancel();
        self.pipeline_cancel.cancel();
        let pipeline = self
            .pipeline_task
            .await
            .expect("pipeline task should not panic");
        let _ = self.monitor.await;
        pipeline
    }
}

/// Like [`spawn_channel_tasks`] but adds a fault monitor that awaits the
/// transport outcome and emits `ChannelFaulted` if it ended on a fault (§94,
/// §101). Used for standalone and orchestrated data channels.
///
/// `faulted` is the shared per-channel fault flag (listener ADR-006): the
/// detached monitor cannot mutate the method-based orchestrator's state, so it
/// flips this flag on a spontaneous fault. The orchestrator reads it to keep
/// `state()` and command validation honest; observers learn of the fault through
/// the `ChannelFaulted` event, which is authoritative for presentation.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_monitored_channel<R: DataTransportRunner>(
    channel_id: ChannelId,
    runner: R,
    raw_recorder: Option<Recording<Arc<ReceivedData>>>,
    display_recorder: Option<(DisplayView, Recording<RenderedOutput>)>,
    match_setup: MatchSetup,
    caps: PipelineCapacities,
    // What the Channel's open reserved; its recorders and checks hold it.
    run: Run,
    events: Sender<RuntimeEvent>,
    faulted: Arc<AtomicBool>,
    serial_stall_state: Option<SerialStallState>,
    // Both ends: the receiver feeds the pipeline; the monitor keeps the
    // sender so a spontaneous fault's CAUSE reaches the diagnostics log
    // (serial transports hold their own clone for stall notices).
    notices: (Sender<TransportNotice>, Receiver<TransportNotice>),
) -> MonitoredChannel {
    let (notices_tx, notices_rx) = notices;
    let monitor_events = events.clone();
    let channel_name = match_setup
        .channel_name
        .clone()
        .unwrap_or_else(|| channel_id.to_string());
    let ChannelTasks {
        channel_id,
        transport_cancel,
        pipeline_cancel,
        transport,
        pipeline_task,
        display_pause,
        requests,
    } = spawn_channel_tasks(
        channel_id,
        runner,
        raw_recorder,
        display_recorder,
        match_setup,
        caps,
        run,
        events,
        notices_rx,
        serial_stall_state,
    );

    let monitor_cancel = transport_cancel.clone();
    #[expect(
        clippy::disallowed_methods,
        reason = "MonitoredChannel::stop joins it and logs a panic"
    )]
    let monitor = tokio::spawn(async move {
        // A spontaneous fault surfaces as ChannelFaulted. `Cancelled` is a normal
        // stop, and so is `Completed` once `transport_cancel` has fired: `stop`
        // and `abort` cancel it before anything else ends, and a token never
        // un-cancels, so a stop cannot be read as a fault however the two halves
        // finish. `Completed` while the Channel was never stopped means the
        // pipeline went away under the transport. The flag reconciles the
        // orchestrator's internal state (ADR-006); the event informs observers;
        // the CAUSE goes to the channel's diagnostics, or to the event log when
        // the pipeline that keeps them is gone.
        let fault = match transport.join().await {
            TransportOutcome::Faulted(cause) => Some(cause),
            TransportOutcome::Completed if !monitor_cancel.is_cancelled() => {
                Some("the channel's processing task ended unexpectedly".to_string())
            }
            TransportOutcome::Completed | TransportOutcome::Cancelled => None,
        };
        if let Some(cause) = fault {
            faulted.store(true, Ordering::Relaxed);
            record_fault_cause(&notices_tx, channel_id, &channel_name, cause).await;
            let _ = monitor_events.try_send(RuntimeEvent::ChannelFaulted(channel_id));
        }
    });

    MonitoredChannel {
        transport_cancel,
        pipeline_cancel,
        pipeline_task,
        monitor,
        display_pause,
        requests,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{ChunkTime, RuntimeEvent};
    use crate::transport::udp::{UdpMode, UdpTransport};
    use crate::transport::{ReceivedData, TransportOutcome};
    use std::time::Duration;
    use tokio::net::UdpSocket;

    /// A Channel spawned by `spawn_monitored_channel`, the production path the
    /// Listener uses, with its own event receiver, so its spawn, monitor and stop
    /// can be tested without a registry.
    struct RunningChannel {
        tasks: MonitoredChannel,
        events: mpsc::Receiver<RuntimeEvent>,
        faulted: Arc<AtomicBool>,
    }

    impl RunningChannel {
        /// Whether the transport has ended on a spontaneous fault (§94/§101). Set by
        /// the fault monitor; the `ChannelFaulted` event fires at the same time.
        pub fn is_faulted(&self) -> bool {
            self.faulted.load(Ordering::Relaxed)
        }

        /// Request an on-demand snapshot of this Channel's pipeline state (§137,
        /// ADR-006). `None` once the pipeline has ended.
        pub async fn snapshot(&self) -> Option<ChannelSnapshot> {
            self.tasks.snapshot().await
        }

        /// Incremental stream bytes since `since` (§87, ADR-009). `None` once the
        /// pipeline has ended.
        pub async fn stream_delta(&self, since: u64) -> Option<StreamDelta> {
            self.tasks.stream_delta(since).await
        }

        /// The runtime→UI event stream for this Channel (§137).
        pub fn events(&mut self) -> &mut mpsc::Receiver<RuntimeEvent> {
            &mut self.events
        }

        /// Graceful stop (§110). `None` if the pipeline task panicked (its final
        /// state is unrecoverable, but the stop still completes).
        pub async fn stop(self) -> Option<ChannelPipeline> {
            self.tasks.stop().await
        }

        /// Forced stop (§111, §113).
        pub async fn abort(self) -> ChannelPipeline {
            self.tasks.abort().await
        }
    }

    /// Spawn a standalone data channel through the production path.
    fn start_data_channel<R: DataTransportRunner>(
        channel_id: ChannelId,
        runner: R,
        caps: PipelineCapacities,
        raw_recorder: Option<Recording<Arc<ReceivedData>>>,
    ) -> RunningChannel {
        let (event_tx, event_rx) = mpsc::channel(caps.events);
        let faulted = Arc::new(AtomicBool::new(false));
        // A standalone channel has no serial loss reporter; the monitor still
        // holds the sender for fault-cause notices.
        let (notice_tx, notice_rx) = mpsc::channel(TRANSPORT_NOTICES);
        let tasks = spawn_monitored_channel(
            channel_id,
            runner,
            raw_recorder,
            None,               // no display recording on a standalone channel
            MatchSetup::none(), // no Match Rules on a standalone channel
            caps,
            crate::record::physical::test_run(),
            event_tx,
            faulted.clone(),
            None,
            (notice_tx, notice_rx),
        );
        RunningChannel {
            tasks,
            events: event_rx,
            faulted,
        }
    }

    /// A test transport that emits a fixed script of datagrams, then stays alive
    /// until cancelled. Lets shutdown tests control the accepted backlog.
    struct ScriptedTransport {
        channel_id: ChannelId,
        chunks: Vec<Vec<u8>>,
    }

    impl DataTransportRunner for ScriptedTransport {
        fn run(self, out: Sender<ReceivedData>, cancel: CancellationToken) -> TransportJoinHandle {
            let ScriptedTransport { channel_id, chunks } = self;
            let handle = tokio::spawn(async move {
                for chunk in chunks {
                    let data = ReceivedData {
                        channel_id,
                        payload: chunk,
                        received_at: ChunkTime::now(),
                    };
                    // Stops early if the pipeline is gone (forced shutdown).
                    if out.send(data).await.is_err() {
                        return TransportOutcome::Completed;
                    }
                }
                cancel.cancelled().await;
                TransportOutcome::Cancelled
            });
            TransportJoinHandle::Task(handle)
        }
    }

    #[tokio::test]
    async fn udp_channel_end_to_end_through_the_pipeline() {
        // Bind a UDP transport and run it through the orchestrated pipeline.
        let transport = UdpTransport::new(
            ChannelId::new(),
            "127.0.0.1:0".parse().unwrap(),
            UdpMode::Unicast,
        );
        let bound = transport.bind().await.unwrap();
        let server_addr = bound.local_addr().unwrap();
        let channel_id = bound.channel_id();

        let running = start_data_channel(channel_id, bound, PipelineCapacities::default(), None);

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(b"alpha", server_addr).await.unwrap();
        client.send_to(b"bravo", server_addr).await.unwrap();

        // Poll until both datagrams land in the stream scrollback, then fetch them
        // verbatim via the incremental stream path — concatenated in receive order
        // (no reframing, §18).
        let snapshot = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(s) = running.snapshot().await {
                    if s.stream_end_offset >= 10 {
                        break s;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("datagrams did not arrive");
        assert_eq!(snapshot.channel_id, channel_id);
        assert_eq!(snapshot.activity.total_bytes, 10);
        let delta = running.stream_delta(0).await.unwrap();
        assert_eq!(&*delta.bytes, b"alphabravo");
        assert_eq!(delta.end_offset, 10);

        let _ = running.stop().await;
    }

    #[tokio::test]
    async fn graceful_stop_drains_the_accepted_backlog() {
        // §110: graceful stop must finish processing already-accepted data.
        let cid = ChannelId::new();
        let transport = ScriptedTransport {
            channel_id: cid,
            chunks: (0u8..5).map(|i| vec![i]).collect(),
        };
        let running = start_data_channel(cid, transport, PipelineCapacities::default(), None);

        // Wait for the five 1-byte datagrams to be received, then stop.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(s) = running.snapshot().await {
                    if s.activity.total_bytes >= 5 {
                        return;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("datagrams did not arrive");
        let mut pipeline = tokio::time::timeout(Duration::from_secs(5), running.stop())
            .await
            .expect("graceful stop hung")
            .expect("pipeline task panicked");
        // All five datagrams' bytes were received before finalizing.
        assert_eq!(pipeline.snapshot().activity.total_bytes, 5);
    }

    #[tokio::test]
    async fn forced_abort_completes_without_hanging() {
        // §111: forced shutdown may abandon the backlog, but must terminate
        // promptly and cleanly rather than draining it.
        let cid = ChannelId::new();
        let transport = ScriptedTransport {
            channel_id: cid,
            chunks: (0..1000).map(|i| vec![(i % 256) as u8]).collect(),
        };
        let running = start_data_channel(cid, transport, PipelineCapacities::default(), None);

        let mut pipeline = tokio::time::timeout(Duration::from_secs(5), running.abort())
            .await
            .expect("forced abort hung");
        // It terminated; it cannot have received more than was produced.
        assert!(pipeline.snapshot().activity.total_bytes <= 1000);
    }

    #[tokio::test]
    async fn spontaneous_transport_fault_emits_channel_faulted() {
        // §94/§101: a transport that ends on a fault (not a stop) surfaces a
        // ChannelFaulted event via the channel's fault monitor.
        struct FaultingTransport;
        impl DataTransportRunner for FaultingTransport {
            fn run(
                self,
                _out: Sender<ReceivedData>,
                _cancel: CancellationToken,
            ) -> TransportJoinHandle {
                TransportJoinHandle::Task(tokio::spawn(async move {
                    TransportOutcome::Faulted("device error".to_string())
                }))
            }
        }

        let cid = ChannelId::new();
        let mut running =
            start_data_channel(cid, FaultingTransport, PipelineCapacities::default(), None);
        assert_eq!(
            running.events().recv().await.unwrap(),
            RuntimeEvent::ChannelFaulted(cid)
        );
        // The same fault flips the shared state flag (ADR-006), so an orchestrator
        // reading it reconciles to Faulted without waiting for a command.
        assert!(running.is_faulted());
        // The fault's CAUSE reaches the diagnostics, not only the event.
        let mut pipeline = running.stop().await.expect("pipeline returns");
        let snap = pipeline.snapshot();
        assert!(
            snap.diagnostics
                .errors
                .iter()
                .any(|d| d.message.contains("device error")),
            "diagnostics carry the transport fault cause: {:?}",
            snap.diagnostics.errors
        );
    }

    /// Wait for `ChannelFaulted`, skipping any other event, so a test fails by
    /// timeout rather than hanging when the fault never arrives.
    async fn expect_channel_faulted(running: &mut RunningChannel, cid: ChannelId) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = running.events().recv().await {
                if event == RuntimeEvent::ChannelFaulted(cid) {
                    return;
                }
            }
            panic!("event stream closed without ChannelFaulted");
        })
        .await
        .expect("ChannelFaulted never arrived");
    }

    #[tokio::test]
    async fn panicked_transport_task_faults_the_channel() {
        struct PanickingTransport;
        impl DataTransportRunner for PanickingTransport {
            fn run(
                self,
                _out: Sender<ReceivedData>,
                _cancel: CancellationToken,
            ) -> TransportJoinHandle {
                TransportJoinHandle::Task(tokio::spawn(async move {
                    panic!("receive loop blew up");
                }))
            }
        }

        let cid = ChannelId::new();
        let mut running =
            start_data_channel(cid, PanickingTransport, PipelineCapacities::default(), None);
        expect_channel_faulted(&mut running, cid).await;
        assert!(running.is_faulted());
        // The pipeline is still there, so the cause reaches its diagnostics.
        let mut pipeline = running.stop().await.expect("pipeline returns");
        let snap = pipeline.snapshot();
        assert!(
            snap.diagnostics
                .errors
                .iter()
                .any(|d| d.message.contains("receive task ended unexpectedly")),
            "diagnostics carry the cause: {:?}",
            snap.diagnostics.errors
        );
    }

    #[tokio::test]
    async fn transport_thread_that_drops_its_outcome_faults_the_channel() {
        struct SilentThread;
        impl DataTransportRunner for SilentThread {
            fn run(
                self,
                _out: Sender<ReceivedData>,
                _cancel: CancellationToken,
            ) -> TransportJoinHandle {
                let (done_tx, done_rx) = tokio::sync::oneshot::channel();
                drop(done_tx);
                TransportJoinHandle::Thread(done_rx)
            }
        }

        let cid = ChannelId::new();
        let mut running =
            start_data_channel(cid, SilentThread, PipelineCapacities::default(), None);
        expect_channel_faulted(&mut running, cid).await;
        assert!(running.is_faulted());
        let _ = running.stop().await;
    }

    #[tokio::test]
    async fn pipeline_ending_while_the_channel_runs_faults_it() {
        // The pipeline half ends on its own (here: cancelled by itself, standing
        // in for a panic) while the transport has not been told to stop. The
        // transport sees the closed queue and reports `Completed`.
        let cid = ChannelId::new();
        let transport = ScriptedTransport {
            channel_id: cid,
            chunks: (0..100_000).map(|i| vec![(i % 256) as u8]).collect(),
        };
        let mut running = start_data_channel(cid, transport, PipelineCapacities::default(), None);
        running.tasks.pipeline_cancel.cancel();
        expect_channel_faulted(&mut running, cid).await;
        assert!(running.is_faulted());
        let _ = running.stop().await;
    }

    #[test]
    fn a_fault_cause_the_pipeline_cannot_take_reaches_the_event_log() {
        // The pipeline is gone, so its end of the notice queue is closed and
        // its diagnostics cannot record anything. A current-thread runtime
        // keeps the emit on the thread whose log is being captured.
        let cid = ChannelId::new();
        let text = crate::diagnostics::test_support::capture(|| {
            let (notices, pipeline_end) = mpsc::channel(1);
            drop(pipeline_end);
            tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("a runtime")
                .block_on(record_fault_cause(
                    &notices,
                    cid,
                    "GPS",
                    "the channel's processing task ended unexpectedly".to_string(),
                ));
        });
        assert!(text.contains("ERROR"), "{text}");
        assert!(
            text.contains("fault on channel GPS: the channel's processing task ended unexpectedly"),
            "{text}"
        );
        assert!(text.contains(&cid.to_string()), "{text}");
    }

    #[tokio::test]
    async fn completed_after_a_stop_is_not_a_fault() {
        // A transport that reports `Completed` rather than `Cancelled` once its
        // token fires (or whose pipeline finishes first) is still a normal stop.
        struct CompletesOnCancel;
        impl DataTransportRunner for CompletesOnCancel {
            fn run(
                self,
                _out: Sender<ReceivedData>,
                cancel: CancellationToken,
            ) -> TransportJoinHandle {
                TransportJoinHandle::Task(tokio::spawn(async move {
                    cancel.cancelled().await;
                    TransportOutcome::Completed
                }))
            }
        }

        let cid = ChannelId::new();
        let RunningChannel {
            tasks,
            mut events,
            faulted,
        } = start_data_channel(cid, CompletesOnCancel, PipelineCapacities::default(), None);
        // `stop` also awaits the monitor, so the verdict is final on return.
        let _ = tasks.stop().await;
        assert!(!faulted.load(Ordering::Relaxed));
        while let Ok(event) = events.try_recv() {
            assert_ne!(event, RuntimeEvent::ChannelFaulted(cid));
        }
    }

    #[tokio::test]
    async fn terminal_fault_waits_for_space_in_a_full_notice_queue() {
        // Advisory stall notices may drop on saturation because they are emitted
        // from the receive hot path. A terminal fault is different: reception has
        // already ended, so its cause must wait for capacity and remain observable.
        let cid = ChannelId::new();
        let (notice_tx, mut notice_rx) = mpsc::channel(1);
        notice_tx
            .try_send(TransportNotice::ReceptionStalled {
                channel_id: cid,
                stalled_for: Duration::from_secs(1),
            })
            .unwrap();

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let delivery = tokio::spawn(async move {
            let _ = started_tx.send(());
            report_transport_fault(&notice_tx, cid, "device error".to_string()).await;
        });
        started_rx.await.unwrap();
        tokio::task::yield_now().await;
        assert!(
            !delivery.is_finished(),
            "terminal delivery must wait rather than drop on a full queue"
        );

        assert!(matches!(
            notice_rx.recv().await,
            Some(TransportNotice::ReceptionStalled { .. })
        ));
        tokio::time::timeout(Duration::from_secs(1), delivery)
            .await
            .expect("terminal delivery stayed blocked after capacity opened")
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), notice_rx.recv())
                .await
                .expect("terminal fault was dropped")
                .unwrap(),
            TransportNotice::TransportFaulted {
                channel_id: cid,
                cause: "device error".to_string(),
            }
        );
    }
}
