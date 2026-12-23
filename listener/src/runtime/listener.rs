//! The runtime orchestrator (spec §10, §13, §97.1, §113).
//!
//! [`Listener`] owns the Channel registry and drives the [`ChannelState`]
//! lifecycle (§8/§9): it builds live transports from validated config (via
//! [`super::build`]), opens/binds them at Start (resource failures → `Faulted`,
//! §71/§8.2), wires the stream pipeline, and stops them on request. All channels
//! share one [`RuntimeEvent`] stream (§137).
//!
//! Commands are exposed as async methods (`start`/`stop`/`apply_pending`, …) —
//! this method API *is* the command surface (there is no separate command enum;
//! ADR-012). Raw and Display recording are wired for serial/UDP channels from the
//! independent `raw_recording`/`display_recording` configs (ADR-013); a
//! recording-enable failure records a diagnostic and emits `RecordingFaulted` without
//! faulting the Channel (§55) — reception continues.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::{mpsc, oneshot, watch};

use crate::config::schema::InterfaceConfig;
use crate::config::{check_channel, ChannelConfig, CheckedChannel, DefaultConfig};
use crate::core::{lock_recover, ChannelId, ChannelState, RuntimeEvent};
use crate::display::DisplayView;
use crate::transport::serial::{OpenSerialTransport, SerialTransport};
use crate::transport::udp::{BoundUdpTransport, UdpTransport};
use crate::transport::{
    DataTransportRunner, SerialControlCommand, SerialControlHooks, SerialControlLines,
    SerialStallState, TransportNotice,
};

use super::activity::ChannelActivity;
use super::build::{build_display_view, build_serial, build_udp, BuildError};
use super::channel::{
    spawn_monitored_channel, HandOffError, KernelDropTally, KernelDrops, MatchFiringTally,
    MatchSetup, MonitoredChannel, RecordingFaultTally, TRANSPORT_NOTICES,
};
use super::lifecycle::{
    new_instance, new_operation, ClaimWatch, Deadline, Holder, Lane, PendingClaim, RecordingMemory,
    Refusal, Resource, Run, WorkPool, SERIAL_RUN_UNITS, UDP_RUN_UNITS,
};
use super::pipeline::{
    DisplayExtra, DisplayPause, DisplayRecordingSettings, PipelineCapacities, RawExtra,
    RawRecordingSettings,
};
use super::run_summary::{ListenerRunSummary, RunEndReason, RunId};
use super::snapshot::{
    ChannelSnapshot, ChannelStats, DiagnosticsSnapshot, Provenance, ReconnectProgress, StreamDelta,
};
use super::telemetry::{ChunkShape, DurationHistogram, TransportHealth};

/// The telemetry a stopped Channel keeps from its last run, built once in
/// `land_stopped` from the run's final snapshot with the rolling rate zeroed. At rest
/// the throughput is 0 by definition, but the byte total is the number the user
/// cross-checks against the sender; the *next start* is what resets the readout
/// (talker semantics).
#[derive(Clone, Copy, Debug)]
struct RetainedTelemetry {
    /// These are the exact final figures of the Channel's latest run, or the
    /// Channel has not run. `false` when the latest run left no final
    /// snapshot, so the figures are an earlier run's, or none.
    latest_run_final: bool,
    activity: ChannelActivity,
    boundary_saves: u64,
    limit_hits: u64,
    ingest_delay: DurationHistogram,
    recent_ingest_delay: DurationHistogram,
    ingest_processing: DurationHistogram,
    recent_ingest_processing: DurationHistogram,
    chunk_shape: ChunkShape,
    transport_health: TransportHealth,
}

impl RetainedTelemetry {
    /// The retained form of a run's final snapshot.
    fn from_final(snap: &ChannelSnapshot) -> Self {
        Self {
            latest_run_final: true,
            activity: ChannelActivity {
                bytes_per_sec: 0.0,
                ..snap.activity
            },
            boundary_saves: snap.match_boundary_saves,
            limit_hits: snap.match_limit_hits,
            ingest_delay: snap.ingest_delay,
            recent_ingest_delay: snap.recent_ingest_delay,
            ingest_processing: snap.ingest_processing,
            recent_ingest_processing: snap.recent_ingest_processing,
            chunk_shape: snap.chunk_shape,
            transport_health: snap.transport_health,
        }
    }
}

impl RetainedTelemetry {
    /// The provenance of these figures served with no live pipeline.
    fn provenance(&self) -> Provenance {
        if self.latest_run_final {
            Provenance::Fresh
        } else {
            Provenance::Retained
        }
    }
}

impl Default for RetainedTelemetry {
    /// A Channel that has not yet run: no data, no total.
    fn default() -> Self {
        Self {
            latest_run_final: true,
            activity: ChannelActivity {
                last_data_at: None,
                bytes_per_sec: 0.0,
                total_bytes: 0,
            },
            boundary_saves: 0,
            limit_hits: 0,
            ingest_delay: DurationHistogram::default(),
            recent_ingest_delay: DurationHistogram::default(),
            ingest_processing: DurationHistogram::default(),
            recent_ingest_processing: DurationHistogram::default(),
            chunk_shape: ChunkShape::default(),
            transport_health: TransportHealth::default(),
        }
    }
}

/// Map a command hand-off to the `Result<bool, _>` contract of the live
/// recording commands: `true` when the pipeline's queue took it, `false` when
/// the pipeline had ended.
fn hand_off_result(
    id: ChannelId,
    handed: Result<(), HandOffError>,
) -> Result<bool, OrchestratorError> {
    match handed {
        Ok(()) => Ok(true),
        Err(HandOffError::Ended) => Ok(false),
        Err(HandOffError::TimedOut) => Err(OrchestratorError::NotTakenInTime(id)),
    }
}

/// The provenance of an answer measured at `measured` and served now.
fn cached_provenance(measured: tokio::time::Instant) -> Provenance {
    Provenance::Cached {
        age: measured.elapsed(),
    }
}

/// A minimal [`ChannelSnapshot`] for a stopped/faulted Channel (no live pipeline):
/// retained diagnostics plus the completed run's activity and timing summaries.
fn retained_snapshot(id: ChannelId, channel: &ManagedChannel) -> ChannelSnapshot {
    let kept = &channel.retained;
    ChannelSnapshot {
        channel_id: id,
        provenance: kept.provenance(),
        // Placeholders — the caller stamps the effective lifecycle state, exactly
        // as it does over a live pipeline's snapshot.
        state: ChannelState::Stopped,
        reconnect_pending: false,
        reconnect: None,
        last_run_summary: None,
        display_paused: None,
        diagnostics: Arc::clone(&channel.retained_diagnostics_snapshot),
        diagnostic_counts: channel.since_start,
        raw_recording: None,
        display_recording: None,
        // The last run's liveness facts, exact at rest (`finish_stop` zeroed
        // the rate). Without this a stopped channel's byte total read 0 on
        // the next poll — precisely when the user cross-checks it against
        // the sender's total.
        activity: kept.activity,
        matches: Vec::new(),
        match_boundary_saves: kept.boundary_saves,
        match_limit_hits: kept.limit_hits,
        ingest_delay: kept.ingest_delay,
        recent_ingest_delay: kept.recent_ingest_delay,
        ingest_processing: kept.ingest_processing,
        recent_ingest_processing: kept.recent_ingest_processing,
        chunk_shape: kept.chunk_shape,
        transport_health: kept.transport_health,
        stream_end_offset: 0,
        ingest_queue: crate::runtime::QueueDepth::default(),
        raw_recording_queue: None,
        incomplete_recording_evidence: channel
            .last_run_summary
            .as_ref()
            .is_some_and(|summary| summary.incomplete_recording_evidence),
        raw_recording_status: None,
        display_recording_status: None,
    }
}

/// The [`ChannelStats`] counterpart of [`retained_snapshot`]: cheap per-tab health
/// for a Channel with no live pipeline, so the polled stats lane keeps serving
/// (and self-correcting) the lifecycle state and the retained totals after a
/// stop or fault instead of going silent.
fn retained_stats(channel: &ManagedChannel) -> ChannelStats {
    let kept = &channel.retained;
    ChannelStats {
        provenance: kept.provenance(),
        // Placeholders — the caller stamps the effective lifecycle state.
        state: ChannelState::Stopped,
        reconnect_pending: false,
        reconnect: None,
        activity: kept.activity,
        event_count: channel.since_start.events,
        warning_count: channel.since_start.warnings,
        error_count: channel.since_start.errors,
        raw_recording: None,
        display_recording: None,
        display_paused: false,
        match_boundary_saves: kept.boundary_saves,
        match_limit_hits: kept.limit_hits,
        ingest_delay: kept.ingest_delay,
        recent_ingest_delay: kept.recent_ingest_delay,
        ingest_processing: kept.ingest_processing,
        recent_ingest_processing: kept.recent_ingest_processing,
        chunk_shape: kept.chunk_shape,
        transport_health: kept.transport_health,
        ingest_queue: crate::runtime::QueueDepth::default(),
        raw_recording_queue: None,
        incomplete_recording_evidence: channel
            .last_run_summary
            .as_ref()
            .is_some_and(|summary| summary.incomplete_recording_evidence),
        raw_recording_status: None,
        display_recording_status: None,
    }
}

/// Bounded inbox for live serial control-line commands (§161). Tiny: commands are
/// occasional operator actions.
const SERIAL_CONTROL_COMMANDS: usize = 8;

/// Live serial control-line handle held by the orchestrator (§161): the command
/// inbox to the running serial reader, and the shared cell the reader updates with
/// the current line state.
struct SerialControl {
    commands: mpsc::Sender<SerialControlCommand>,
    state: Arc<Mutex<SerialControlLines>>,
}

/// Resources assembled while opening a stream transport and consumed together
/// when its monitored pipeline is spawned.
struct DataSpawnContext {
    /// The Channel's capacities, already checked against the limits (ADR-048).
    caps: PipelineCapacities,
    faulted: Arc<AtomicBool>,
    serial_stall_state: Option<SerialStallState>,
    notices: (
        mpsc::Sender<TransportNotice>,
        mpsc::Receiver<TransportNotice>,
    ),
    /// What the Channel's open reserved.
    reservation: Run,
}

/// Auto-reconnect backoff state for one faulted Channel (§9.1, §162). Created when
/// `reconnect_tick` first sees the fault; cleared on a successful reconnect or a
/// manual stop.
#[derive(Clone)]
struct ReconnectState {
    /// Reconnect attempts made so far (each a Stop+Start cycle).
    attempts: u32,
    /// The current wait, doubling to its longest (`crate::retry`).
    backoff: Duration,
    /// When the next attempt is due.
    next_attempt_at: Instant,
}

/// How long a reconnected Channel must stay up before its attempt count and
/// backoff start over (§9.1). A device that connects and drops again within this
/// window is still misbehaving: restarting at attempt 1 and the shortest delay
/// would retry it at the fastest rate for ever. Only this much uptime counts as
/// recovery.
const RECONNECT_STABLE_AFTER: Duration = Duration::from_secs(60);

/// Where a reconnect sequence stood when an attempt succeeded, kept for
/// [`RECONNECT_STABLE_AFTER`] so a quick fault continues it.
#[derive(Clone, Copy)]
struct ReconnectCarry {
    /// Attempts made, the successful one included.
    attempts: u32,
    /// The backoff the next attempt would wait.
    backoff: Duration,
    /// When the successful start landed.
    reconnected_at: Instant,
}

/// Start anchors for one successfully opened run. Wall time is reportable;
/// monotonic time makes elapsed duration immune to wall-clock corrections.
struct ActiveRun {
    id: RunId,
    started_at: SystemTime,
    started_monotonic: Instant,
    /// The Channel's name and transport as admitted (§13), for its summary.
    label: String,
    transport: &'static str,
}

/// An interface built for a start but not yet opened or bound.
enum UnopenedInterface {
    Serial(SerialTransport),
    Udp(UdpTransport),
}

/// An opened or bound interface, ready to be wired into a pipeline.
enum OpenedInterface {
    Serial(OpenSerialTransport),
    Udp(BoundUdpTransport),
}

/// A Channel's start, admitted by [`Listener::begin_start`] (ADR-052). Its
/// open already runs as a task of its own, holding the run (units and claim)
/// it was admitted with; this ticket only waits for the result. Dropping it
/// changes who receives the result, not who owns the open: an open nobody
/// waits for lands at the coordinator's next call.
pub struct StartTicket {
    id: ChannelId,
    instance: u64,
    op: u64,
    config: ChannelConfig,
    landing: oneshot::Receiver<Landing>,
    orphans: Orphans,
}

/// Start results nobody landed, for the coordinator's next call.
type Orphans = Arc<Mutex<Vec<OpenedStart>>>;

/// A start's result on its way to whoever lands it. Dropped before it is
/// taken (a ticket dropped while the result waits in its channel, a waiter
/// cancelled, a driver gone), it puts the result on the orphan queue, so the
/// coordinator still lands it and no Channel waits in Starting for a caller
/// that has gone.
pub(crate) struct Landing {
    opened: Option<OpenedStart>,
    orphans: Orphans,
}

impl Landing {
    fn new(opened: OpenedStart, orphans: Orphans) -> Self {
        Self {
            opened: Some(opened),
            orphans,
        }
    }

    /// Take the result to land it. `None` only if it was already taken,
    /// which this type's consuming methods make impossible.
    pub(crate) fn take(mut self) -> Option<OpenedStart> {
        self.opened.take()
    }
}

impl Drop for Landing {
    fn drop(&mut self) {
        if let Some(opened) = self.opened.take() {
            lock_recover(&self.orphans).push(opened);
        }
    }
}

/// A start whose interface opened, or failed to, for
/// [`Listener::finish_start`]. Until it is landed or dropped it holds its
/// Channel's run, and with it the claim, so the same Channel or port is not
/// opened again while what this opened may still be open.
pub struct OpenedStart {
    id: ChannelId,
    instance: u64,
    op: u64,
    run: ActiveRun,
    /// The configuration the open was admitted with (§13). An edit landing
    /// meanwhile changes what the next start uses, never this one.
    config: ChannelConfig,
    opened: Result<(PipelineCapacities, OpenedInterface), OrchestratorError>,
    /// What the open reserved; a landed run hands it to the pipeline.
    reservation: Option<Run>,
}

impl StartTicket {
    pub fn id(&self) -> ChannelId {
        self.id
    }

    /// The start's operation id, never reused; its result carries the same.
    pub fn op(&self) -> u64 {
        self.op
    }

    /// Wait for the open (§8.2): the one part of a start that can take a
    /// while, such as a serial port whose device is slow to answer. The open
    /// runs whether or not this is awaited.
    pub async fn open(self) -> OpenedStart {
        let ended = OpenedStart::ended(self.id, self.instance, self.op, self.config.clone());
        self.landing().await.take().unwrap_or(ended)
    }

    /// Wait for the open, keeping the result in its [`Landing`] until it is
    /// landed, so a caller that may be dropped on the way loses nothing.
    pub(crate) async fn landing(self) -> Landing {
        let Self {
            id,
            instance,
            op,
            config,
            landing,
            orphans,
        } = self;
        match landing.await {
            Ok(landing) => landing,
            // The open's task ended without a result: it panicked (EH63,
            // EH65), or a Stop withdrew it and it closed what it opened.
            Err(_) => Landing::new(OpenedStart::ended(id, instance, op, config), orphans),
        }
    }
}

impl OpenedStart {
    /// A start whose open ended without a result.
    fn ended(id: ChannelId, instance: u64, op: u64, config: ChannelConfig) -> Self {
        Self {
            id,
            instance,
            op,
            run: ActiveRun::begin(),
            config,
            opened: Err(OrchestratorError::OpenEnded),
            reservation: None,
        }
    }
}

impl OpenedStart {
    pub fn id(&self) -> ChannelId {
        self.id
    }

    /// The operation id of the start this is the result of.
    pub fn op(&self) -> u64 {
        self.op
    }
}

/// When an open's run is admitted: a user's Start before it begins, an
/// automatic reconnect once its task has drained the faulted run.
enum Admission {
    Now(Run),
    AfterDrain {
        prior: Option<u64>,
        pending: PendingClaim,
    },
}

/// What a refused admission tells the operator.
fn refused(refusal: Refusal) -> OrchestratorError {
    match refusal {
        Refusal::Exhausted { outstanding } => OrchestratorError::BlockedWorkLimit { outstanding },
        Refusal::Claimed(what) => OrchestratorError::StillHeld(what),
    }
}

/// Open or bind a prepared interface (§8.2) as part of `run`. A serial open
/// runs on a blocking thread holding the run's thread lane, which runs on
/// even if this future is dropped; a UDP bind is async and ends with it.
async fn open_interface(
    prepared: Result<(PipelineCapacities, UnopenedInterface), OrchestratorError>,
    run: &Run,
    withdrawn: &Arc<AtomicBool>,
) -> Result<(PipelineCapacities, OpenedInterface), OrchestratorError> {
    let (caps, interface) = prepared?;
    let opened = match interface {
        UnopenedInterface::Serial(transport) => transport
            .open_on(run.lane(Lane::Thread).await, Arc::clone(withdrawn))
            .await
            .map(OpenedInterface::Serial)
            .map_err(OrchestratorError::SerialOpen),
        UnopenedInterface::Udp(transport) => {
            let address = transport.bind_address();
            transport
                .bind()
                .await
                .map(OpenedInterface::Udp)
                .map_err(|source| OrchestratorError::Bind { address, source })
        }
    };
    opened.map(|interface| (caps, interface))
}

/// What an admitted Stop's drain came to, owned by the coordinator (in the
/// Channel's Stopping phase) rather than by whoever waits for it, so a
/// caller that stops waiting or drops its ticket loses nothing.
struct StopOutcome {
    /// The drain's result, once it has one.
    drained: Mutex<Option<Drained>>,
    /// Flips to `true` when `drained` is filled.
    done: watch::Sender<bool>,
}

impl StopOutcome {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            drained: Mutex::new(None),
            done: watch::channel(false).0,
        })
    }

    fn finish(&self, drained: Drained) {
        *lock_recover(&self.drained) = Some(drained);
        self.done.send_replace(true);
    }

    fn is_done(&self) -> bool {
        *self.done.borrow()
    }

    async fn wait(&self) {
        let mut done = self.done.subscribe();
        while !*done.borrow_and_update() {
            if done.changed().await.is_err() {
                return;
            }
        }
    }
}

/// An admitted Stop, for a caller that wants to wait for it (ADR-052). The
/// drain itself started when the Stop was admitted and runs whether or not
/// this is awaited; the ticket only observes it.
pub struct StopTicket {
    id: ChannelId,
    op: u64,
    deadline: Deadline,
    outcome: Arc<StopOutcome>,
}

/// A Stop whose drain finished, or whose deadline passed, for
/// [`Listener::finish_stop`]. Dropping it loses nothing: the coordinator
/// lands the Stop at its next call.
pub struct DrainedStop {
    id: ChannelId,
    op: u64,
}

impl StopTicket {
    pub fn id(&self) -> ChannelId {
        self.id
    }

    /// A second observer of the same Stop: the same outcome, within the
    /// same deadline, for a waiter that must outlive a failed first one.
    pub(crate) fn observer(&self) -> Self {
        Self {
            id: self.id,
            op: self.op,
            deadline: self.deadline,
            outcome: Arc::clone(&self.outcome),
        }
    }

    /// Wait for the Stop's drain (§110) within what is left of its deadline.
    /// Work still running at the deadline goes on, counted against the work
    /// pool, until it actually ends.
    pub async fn drain(self) -> DrainedStop {
        let _ = tokio::time::timeout(self.deadline.remaining(), self.outcome.wait()).await;
        DrainedStop {
            id: self.id,
            op: self.op,
        }
    }
}

impl DrainedStop {
    pub fn id(&self) -> ChannelId {
        self.id
    }
}

pub struct ReconnectAttempt {
    id: ChannelId,
    attempt: u32,
    previous: ReconnectState,
}

impl ReconnectAttempt {
    pub fn id(&self) -> ChannelId {
        self.id
    }
}

impl ActiveRun {
    fn begin() -> Self {
        Self {
            id: RunId::mint(),
            started_at: SystemTime::now(),
            started_monotonic: Instant::now(),
            label: String::new(),
            transport: "",
        }
    }
}

fn transport_name(interface: &InterfaceConfig) -> &'static str {
    match interface {
        InterfaceConfig::Serial(_) => "serial",
        InterfaceConfig::Udp(_) => "udp",
    }
}

/// The most recent successful pipeline replies for the current run, each with
/// the monotonic moment the pipeline measured it, so a reply served later can
/// say how old it is.
#[derive(Default)]
struct LastGood {
    snapshot: Option<(ChannelSnapshot, tokio::time::Instant)>,
    stats: Option<(ChannelStats, tokio::time::Instant)>,
}

/// A faulted run a reconnect attempt drained before reopening, for
/// `apply_settlements`.
struct Settlement {
    id: ChannelId,
    instance: u64,
    run: Option<ActiveRun>,
    /// `None` when its drain did not finish within the stop grace.
    drained: Option<Drained>,
}

/// Where a Channel's lifecycle stands, with what that stage owns (core
/// redesign step 4). The public [`ChannelState`] is derived from it and never
/// stored apart from it.
enum Phase {
    Stopped,
    /// An open is out; only the result of operation `op` may land.
    /// `withdrawn` tells the open a Stop no longer wants it; `open` sees it
    /// let go of the Channel and its port.
    Opening {
        op: u64,
        withdrawn: Arc<AtomicBool>,
        open: ClaimWatch,
        /// Whether an automatic reconnect began it, so turning reconnect off
        /// withdraws it while leaving a manual Start alone.
        reconnect: bool,
    },
    Running {
        #[allow(dead_code)]
        op: u64,
    },
    /// A stop is out: its drain's outcome, its deadline, and whether the run
    /// being stopped had faulted.
    Stopping {
        op: u64,
        outcome: Arc<StopOutcome>,
        deadline: Deadline,
        faulted: bool,
    },
    /// Faulted. `lingering` sees a reconnect open that turning reconnect off
    /// withdrew let go; a Stop waits for it as for any withdrawn open.
    Faulted {
        lingering: Option<ClaimWatch>,
    },
}

impl Phase {
    fn projection(&self) -> ChannelState {
        match self {
            Self::Stopped => ChannelState::Stopped,
            Self::Opening { .. } => ChannelState::Starting,
            Self::Running { .. } => ChannelState::Running,
            Self::Stopping { .. } => ChannelState::Stopping,
            Self::Faulted { .. } => ChannelState::Faulted,
        }
    }
}

/// Registry entry: the configuration, any accepted-but-unapplied change (§13),
/// the lifecycle state, and the live handle — usually present while Running, though a
/// spontaneous fault can leave a handle attached (effective state Faulted) until a
/// stop/recovery consumes it.
struct ManagedChannel {
    config: ChannelConfig,
    pending: Option<ChannelConfig>,
    phase: Phase,
    /// Never reused, even by a Channel re-added from the same settings, so
    /// late work of an earlier instance cannot match this one.
    instance: u64,
    handle: Option<MonitoredChannel>,
    /// Pause handle for the running Channel's Display View (§11, §48); `None`
    /// while Stopped.
    display_pause: Option<DisplayPause>,
    /// Shared fault flag (ADR-006). The detached fault monitor flips it when the
    /// transport ends on a spontaneous fault; the orchestrator can't be mutated
    /// from that task, so it reads the flag to keep `state()` and command
    /// validation honest. A fresh flag is installed at each `start`.
    faulted: Arc<AtomicBool>,
    /// Recording faults and gaps over every run of this Channel (LC-2).
    recording_faults: RecordingFaultTally,
    /// Match Rule firings over every run of this Channel (ADR-108).
    match_firings: MatchFiringTally,
    /// Datagrams the operating system dropped over every run of this
    /// Channel (ADR-111).
    kernel_drops: KernelDropTally,
    /// The last status the running pipeline answered, served (restamped) when a
    /// later request times out, so a briefly slow pipeline does not make the
    /// counters jump back to the retained figures. Cleared when a new run
    /// starts, so a run never shows an earlier run's figures.
    last_good: Mutex<LastGood>,
    /// Live serial control-line handle (§161); `Some` only while a serial Channel
    /// is running.
    serial_control: Option<SerialControl>,
    /// Auto-reconnect backoff state (§9.1, §162); `Some` while a reconnect is
    /// pending for a faulted Channel with reconnect enabled.
    reconnect_state: Option<ReconnectState>,
    /// The last successful reconnect, until the Channel has stayed up
    /// [`RECONNECT_STABLE_AFTER`]. Any stop clears it.
    reconnect_carry: Option<ReconnectCarry>,
    /// Diagnostics retained across runs and faults for this Channel (§88, within
    /// session): the last run's pipeline diagnostics (folded in at stop) plus any
    /// start-time fault that never ran a pipeline (e.g. a bind conflict). Served by
    /// [`snapshot`](Listener::snapshot) when the Channel isn't running (so the GUI shows
    /// the log of a stopped/faulted Channel) and replayed into the next run's pipeline by
    /// [`prior_diagnostics`](Listener::prior_diagnostics). Bounded on use.
    retained_diagnostics: Vec<crate::diagnostics::Diagnostic>,
    /// The same retained log in the form [`snapshot`](Listener::snapshot) serves,
    /// rebuilt only when the retained entries change (§124). A stopped Channel is
    /// polled just as often as a running one, so regrouping per poll would keep
    /// paying for a log that by definition can no longer change on its own.
    retained_diagnostics_snapshot: Arc<DiagnosticsSnapshot>,
    /// Diagnostics recorded since a user last started the Channel (ADR-105):
    /// its settled runs' and every retained start fault, each repeat
    /// included. A running pipeline's own are added when served, and folded
    /// in when its run settles. A Start resets it; a reconnect does not.
    since_start: crate::diagnostics::DiagnosticCounts,
    /// The newest retained start fault and how often it has repeated, while it
    /// is still the newest retained entry. Cleared when a run's log replaces
    /// the retained list.
    repeated_start_fault: Option<RepeatedStartFault>,
    /// The start fault last written to the event log, until a start works.
    start_fault_log: Option<StartFaultLog>,
    /// The last run's telemetry, retained across Stop like the diagnostics — a
    /// stopped channel keeps reading its exact byte total at rest. Replaced by
    /// each run's final snapshot; the *next start* is what resets the readout.
    retained: RetainedTelemetry,
    /// The folders a Resume checked, by marker, for the next start to verify.
    resume_destinations: Vec<(std::path::PathBuf, uuid::Uuid)>,
    /// What the recordings have used since the user's Start. Each Start
    /// begins a new one; a reconnect keeps it (ADR-121).
    recordings: Arc<RecordingMemory>,
    /// Start anchors for the currently running Channel, if one opened successfully.
    active_run: Option<ActiveRun>,
    /// The identity of the run last landed, which an automatic reconnect
    /// takes over from (see `admit_open`).
    run_id: Option<u64>,
    /// Newest completed run, retained across ordinary restarts.
    last_run_summary: Option<ListenerRunSummary>,
}

/// A start fault as first reported, and how many times in a row it has occurred.
struct RepeatedStartFault {
    message: String,
    count: u64,
}

/// How often a start fault that keeps repeating is written to the event log
/// again (§118, ADR-072): the first failure at once, then at most one line per
/// interval, with how many failures it did not write. A reconnect retries every
/// 30 s for as long as the fault lasts, and the log is never pruned (talker
/// ADR-069), so a line per failure would grow it by thousands a day.
const REPEATED_START_FAULT_LOG_EVERY: Duration = Duration::from_secs(10 * 60);

/// The last start fault written to the event log, for
/// [`REPEATED_START_FAULT_LOG_EVERY`].
struct StartFaultLog {
    message: String,
    /// When a line about it was last written.
    logged_at: Instant,
    /// Failures since that line that were not written.
    unlogged: u64,
}

impl ManagedChannel {
    /// The state a caller should see: a tripped fault flag overrides the stored
    /// lifecycle state, so a spontaneous transport fault reads as `Faulted`
    /// without waiting for a command to reconcile it (ADR-006).
    /// The public state: the phase's, except that a Running Channel whose
    /// monitor saw a fault reads Faulted. Only Running: a Stop already under
    /// way owns the Channel until it lands, fault or not.
    fn effective_state(&self) -> ChannelState {
        match self.phase {
            Phase::Running { .. } if self.faulted.load(Ordering::Relaxed) => ChannelState::Faulted,
            _ => self.phase.projection(),
        }
    }

    /// Retain one diagnostic that never reached a pipeline log — a start-time
    /// fault such as a bind conflict (§88).
    ///
    /// A reconnect loop retries the same failing start for as long as the fault
    /// lasts, so a fault identical to the newest retained one updates that entry
    /// — its count and time — instead of adding another. Each severity keeps at
    /// most `limit` entries, oldest evicted first (§88, §89).
    ///
    /// Rebuilds the served snapshot in the same step, so the retained list and
    /// the form `snapshot` hands out cannot drift apart.
    fn retain_diagnostic(&mut self, diagnostic: crate::diagnostics::Diagnostic, limit: usize) {
        self.since_start.count(diagnostic.severity);
        let repeated = match (
            self.repeated_start_fault.as_mut(),
            self.retained_diagnostics.last_mut(),
        ) {
            (Some(repeat), Some(newest))
                if repeat.message == diagnostic.message
                    && newest.severity == diagnostic.severity =>
            {
                repeat.count += 1;
                newest.message = format!("{} (failed {} times)", repeat.message, repeat.count);
                newest.timestamp = diagnostic.timestamp;
                true
            }
            _ => false,
        };
        if !repeated {
            let severity = diagnostic.severity;
            self.repeated_start_fault = Some(RepeatedStartFault {
                message: diagnostic.message.clone(),
                count: 1,
            });
            self.retained_diagnostics.push(diagnostic);
            let same = |d: &crate::diagnostics::Diagnostic| d.severity == severity;
            let held = self.retained_diagnostics.iter().filter(|d| same(d)).count();
            // At least one, so the entry just pushed (the one a repeat updates)
            // is never the one evicted.
            let mut excess = held.saturating_sub(limit.max(1));
            self.retained_diagnostics.retain(|d| {
                let evict = excess > 0 && same(d);
                excess -= usize::from(evict);
                !evict
            });
        }
        self.retained_diagnostics_snapshot = Arc::new(DiagnosticsSnapshot::from_diagnostics(
            self.retained_diagnostics.iter().cloned(),
        ));
    }

    /// The event-log line for a start fault, when one is due (§118): a fault
    /// different from the last one written goes in at once; the same one again
    /// is counted, and written once per [`REPEATED_START_FAULT_LOG_EVERY`] with
    /// the count. The retained diagnostics count every failure regardless.
    fn start_fault_log_line(
        &mut self,
        diagnostic: &crate::diagnostics::Diagnostic,
        now: Instant,
    ) -> Option<crate::diagnostics::Diagnostic> {
        match self.start_fault_log.as_mut() {
            Some(log) if log.message == diagnostic.message => {
                log.unlogged += 1;
                if now.saturating_duration_since(log.logged_at) < REPEATED_START_FAULT_LOG_EVERY {
                    return None;
                }
                let line = crate::diagnostics::Diagnostic::new(
                    diagnostic.severity,
                    format!(
                        "{} (still failing: {} more times since the last line about it)",
                        diagnostic.message, log.unlogged
                    ),
                );
                log.logged_at = now;
                log.unlogged = 0;
                Some(line)
            }
            _ => {
                self.start_fault_log = Some(StartFaultLog {
                    message: diagnostic.message.clone(),
                    logged_at: now,
                    unlogged: 0,
                });
                Some(diagnostic.clone())
            }
        }
    }

    /// A start worked, so the next start fault is news and is written at once.
    fn start_worked(&mut self) {
        self.start_fault_log = None;
    }

    /// Whether an auto-reconnect is armed or in progress (§9.1) — the poll-lane
    /// counterpart of the `ChannelReconnecting` event, so a UI can distinguish
    /// "Faulted, retrying" from "Faulted, not retrying" without depending on the
    /// advisory event stream.
    fn reconnect_pending(&self) -> bool {
        self.reconnect_state.is_some()
    }

    /// Where an automatic reconnect stands at `now`, for status (§9.1).
    fn reconnect_progress(&self, now: Instant) -> Option<ReconnectProgress> {
        let state = self.reconnect_state.as_ref()?;
        Some(ReconnectProgress::Retrying {
            attempt: state.attempts + 1,
            next_try_in: state.next_attempt_at.saturating_duration_since(now),
        })
    }
}

/// The words a refused UDP bind starts with, so a window can tell that
/// failure from the others and say what may hold the port.
pub(crate) const BIND_FAILURE: &str = "failed to bind interface";

/// Errors from orchestrating a Channel.
#[derive(Debug, thiserror::Error)]
pub enum OrchestratorError {
    // The id is kept in the variant (callers may want it) but left out of the user-
    // facing message: it's a raw UUID, and the GUI already attaches the error to the
    // right channel (by name) — see `Driver::push_channel_error`.
    #[error("recording destination changed before automatic start: {0}")]
    DestinationChanged(String),
    #[error("unknown channel")]
    UnknownChannel(ChannelId),
    #[error("the channel has no running display to pause or resume")]
    NoRunningDisplay(ChannelId),
    #[error("illegal channel state transition from {from:?} to {to:?}")]
    IllegalTransition {
        from: ChannelState,
        to: ChannelState,
    },
    #[error(transparent)]
    Build(#[from] BuildError),
    /// The transport's error names the port and the open already.
    #[error(transparent)]
    SerialOpen(serialport::Error),
    /// Names the address, which the system's words do not (the hint below
    /// the error says "this port").
    #[error("{prefix} {address}: {source}", prefix = BIND_FAILURE)]
    Bind {
        address: std::net::SocketAddr,
        #[source]
        source: std::io::Error,
    },
    #[error("serial control is not available (not a running serial channel)")]
    SerialControlUnavailable(ChannelId),
    #[error("RTS is controlled by RTS/CTS flow control")]
    RtsByFlow,
    #[error("A command for this line is still pending. Wait for confirmation and retry.")]
    LinePending,
    /// A command's bounded queue stayed full (see `COMMAND_HANDOFF_WAIT`), so the
    /// Channel's task is not reading it.
    #[error("The channel did not take the command in time. The command was not sent, and it can be tried again.")]
    NotTakenInTime(ChannelId),
    /// A setting outside its limit (ADR-048): the Channel is not built.
    #[error(transparent)]
    Limit(#[from] crate::config::LimitError),
    /// A change that would leave the Channel's config failing its check
    /// (§71); nothing was changed.
    #[error("{}", crate::config::describe_channel_errors(.0))]
    Invalid(Vec<crate::config::ChannelConfigError>),
    /// This Channel's previous run, or another Channel's run on the same
    /// port or address, still holds it. Says which.
    #[error("{0}")]
    StillHeld(Holder),
    /// A name change for a Channel that is not Stopped (§6); nothing was
    /// changed.
    #[error(
        "a channel can be renamed only while it is stopped, because a run's \
         recordings, their lock and its log lines carry the name it started under"
    )]
    RenameUntilStopped(ChannelId),
    /// The runs whose work has not all ended hold `outstanding` units, too
    /// many for this one to fit (`lifecycle::BLOCKED_WORK_LIMIT`).
    #[error("Could not start: Listener was already running as many channels as it can at once. Stop a channel, then start this one again.")]
    BlockedWorkLimit { outstanding: usize },
    /// The open's task ended without a result: it panicked, or a Stop
    /// withdrew it.
    #[error("the open ended without a result")]
    OpenEnded,
    /// A start or stop runs as a task; no async runtime was running, so
    /// nothing was changed.
    #[error("no async runtime is running to start or stop the channel on; nothing was changed")]
    NoRuntime,
}

/// The runtime orchestrator (§97.1). Owns channels; drives their lifecycle.
pub struct Listener {
    channels: HashMap<ChannelId, ManagedChannel>,
    events_tx: mpsc::Sender<RuntimeEvent>,
    events_rx: Option<mpsc::Receiver<RuntimeEvent>>,
    caps: PipelineCapacities,
    /// The reconnect pace (§9.1). Always `crate::retry`'s, but tests shorten it.
    reconnect_backoff: crate::retry::Backoff,
    /// The bound on potentially blocked work, and what it still holds. It
    /// outlives the Channels, so removing one drops nothing its work holds.
    pool: WorkPool,
    /// Opens that finished after their waiter was gone, for `reconcile`.
    orphans: Orphans,
    /// Faulted runs that reconnect attempts finished draining.
    settlements: Arc<Mutex<Vec<Settlement>>>,
    /// Channels whose stop was incomplete earlier in the session, by name,
    /// for the shutdown outcome: the end of those recordings may be missing
    /// even though the channel stopped long before.
    incomplete_stops: Vec<String>,
    /// Tests stand in for an interface that is slow to open, such as a
    /// Bluetooth serial port whose device is off.
    #[cfg(test)]
    open_delay: Option<Duration>,
    /// Tests hold every open until a permit is added here.
    #[cfg(test)]
    open_hold: Option<Arc<tokio::sync::Semaphore>>,
    #[cfg(test)]
    dispatches: Arc<std::sync::atomic::AtomicUsize>,
}

impl Listener {
    pub fn new(caps: PipelineCapacities) -> Self {
        wiredata_timing::keep_timer_resolution_when_minimized();
        let (events_tx, events_rx) = mpsc::channel(caps.events);
        Self {
            channels: HashMap::new(),
            events_tx,
            events_rx: Some(events_rx),
            caps,
            reconnect_backoff: crate::retry::Backoff::default(),
            // Tests each get their own pool, so one test's counts are not
            // another's; the process pool is otherwise the same type.
            #[cfg(not(test))]
            pool: WorkPool::process(),
            #[cfg(test)]
            pool: WorkPool::with_limit(super::lifecycle::BLOCKED_WORK_LIMIT),
            orphans: Arc::new(Mutex::new(Vec::new())),
            settlements: Arc::new(Mutex::new(Vec::new())),
            incomplete_stops: Vec::new(),
            #[cfg(test)]
            open_delay: None,
            #[cfg(test)]
            open_hold: None,
            #[cfg(test)]
            dispatches: Arc::default(),
        }
    }

    /// Make every interface open take `delay` first (tests only).
    #[cfg(test)]
    pub(crate) fn delay_opens_for_test(&mut self, delay: Duration) {
        self.open_delay = Some(delay);
    }

    /// Hold every open, as an OS call that does not return would, until a
    /// permit is added to the returned semaphore (tests only).
    #[cfg(test)]
    pub(crate) fn hold_opens_for_test(&mut self) -> Arc<tokio::sync::Semaphore> {
        let hold = Arc::new(tokio::sync::Semaphore::new(0));
        self.open_hold = Some(Arc::clone(&hold));
        hold
    }

    /// Bound blocked work at `limit` instead of the default (tests only).
    #[cfg(test)]
    pub(crate) fn limit_blocked_work_for_test(&mut self, limit: usize) {
        self.pool = WorkPool::with_limit(limit);
    }

    /// The units runs hold now (tests only).
    #[cfg(test)]
    pub(crate) fn units_taken_for_test(&self) -> usize {
        self.pool.units_taken()
    }

    /// Reconnect at `backoff`'s pace instead of `crate::retry`'s (tests only).
    #[cfg(test)]
    pub(crate) fn set_reconnect_backoff_for_test(&mut self, backoff: crate::retry::Backoff) {
        self.reconnect_backoff = backoff;
    }

    pub fn with_default_capacities() -> Self {
        Self::new(PipelineCapacities::default())
    }

    /// Take the shared runtime→UI event stream (§137). Available once.
    pub fn take_events(&mut self) -> Option<mpsc::Receiver<RuntimeEvent>> {
        self.events_rx.take()
    }

    /// Register a configured Channel (Stopped). The runtime mints its
    /// `ChannelId` (§97.1); the persisted `StableConfigId` in the config is a
    /// separate identity.
    pub fn add_channel(&mut self, config: CheckedChannel) -> ChannelId {
        let id = ChannelId::new();
        self.channels.insert(
            id,
            ManagedChannel {
                config: config.into_inner(),
                pending: None,
                phase: Phase::Stopped,
                instance: new_instance(),
                handle: None,
                display_pause: None,
                faulted: Arc::new(AtomicBool::new(false)),
                recording_faults: RecordingFaultTally::default(),
                match_firings: MatchFiringTally::default(),
                kernel_drops: KernelDropTally::default(),
                last_good: Mutex::new(LastGood::default()),
                serial_control: None,
                reconnect_state: None,
                reconnect_carry: None,
                retained_diagnostics: Vec::new(),
                retained_diagnostics_snapshot: Arc::new(DiagnosticsSnapshot::default()),
                since_start: crate::diagnostics::DiagnosticCounts::default(),
                repeated_start_fault: None,
                start_fault_log: None,
                retained: RetainedTelemetry::default(),
                resume_destinations: Vec::new(),
                recordings: Arc::default(),
                active_run: None,
                run_id: None,
                last_run_summary: None,
            },
        );
        id
    }

    pub fn state(&self, id: ChannelId) -> Option<ChannelState> {
        self.channels.get(&id).map(|c| c.effective_state())
    }

    /// Update a Channel's reconnect policy in place, without a restart (§9.1,
    /// ADR-045): only [`reconnect_tick`](Self::reconnect_tick) reads it.
    /// Turning it off ends a retry in progress, so the Channel reads Faulted
    /// rather than Reconnecting. Unknown id is ignored.
    pub fn set_reconnect_policy(&mut self, id: ChannelId, policy: crate::config::ReconnectPolicy) {
        if let Some(channel) = self.channels.get_mut(&id) {
            if !policy.enabled {
                channel.reconnect_state = None;
                channel.reconnect_carry = None;
                // A reconnect open already out is withdrawn for good: turning
                // reconnect back on later cannot let it land.
                if let Phase::Opening {
                    withdrawn,
                    open,
                    reconnect: true,
                    ..
                } = &channel.phase
                {
                    withdrawn.store(true, Ordering::Release);
                    channel.phase = Phase::Faulted {
                        lingering: Some(open.clone()),
                    };
                }
            }
            channel.config.reconnect = policy;
        }
    }

    pub fn config(&self, id: ChannelId) -> Option<&ChannelConfig> {
        self.channels.get(&id).map(|c| &c.config)
    }

    /// Update a Channel's stored per-channel **view** config in place, without a
    /// restart (§78, §87): the display config and the scroll-buffer `retention`. The
    /// viewer's presentation (mode, font, colors) is rendered GUI-side and the GUI caps
    /// its own scrollback live, so neither affects the live transport/pipeline — this
    /// only keeps the stored config current so a profile save captures the settings and
    /// the runtime's retention adopts the new limit on the Channel's next start. Unknown
    /// id is ignored.
    pub fn set_view_config(
        &mut self,
        id: ChannelId,
        display: crate::config::DisplayConfig,
        retention: crate::config::RetentionConfig,
    ) -> Result<(), OrchestratorError> {
        self.publish_checked(id, |config| {
            config.display = display;
            config.retention = retention;
        })
    }

    /// Change a copy of a Channel's stored config with `edit`, check the whole
    /// result (§71), and store it only if it passes, so two valid edits can
    /// never combine into an invalid channel. Unknown id is an error.
    fn publish_checked(
        &mut self,
        id: ChannelId,
        edit: impl FnOnce(&mut ChannelConfig),
    ) -> Result<(), OrchestratorError> {
        let channel = self
            .channels
            .get_mut(&id)
            .ok_or(OrchestratorError::UnknownChannel(id))?;
        let mut candidate = channel.config.clone();
        edit(&mut candidate);
        // The stored config already carries its defaults, so none apply here.
        let checked = check_channel(candidate, &DefaultConfig::default())
            .map_err(OrchestratorError::Invalid)?;
        channel.config = checked.into_inner();
        Ok(())
    }

    /// Update a Channel's stored **Raw recording** config in place, without a restart
    /// (ADR-012/-013). Raw recording is a live field — the running recorder is (re)armed
    /// separately by [`set_recording`](Self::set_recording); this only keeps the stored
    /// config current so a profile save captures the destination/rotation/"record on
    /// start" settings. Unknown id is ignored.
    pub fn set_raw_recording_config(
        &mut self,
        id: ChannelId,
        raw: crate::config::RawRecordingConfig,
    ) -> Result<(), OrchestratorError> {
        self.publish_checked(id, |config| config.raw_recording = raw)
    }

    /// Update a Channel's stored **Display recording** config in place, without a
    /// restart — the Raw sibling (ADR-012/-013). The live recorder is (re)armed
    /// separately by [`set_display_recording`](Self::set_display_recording); this
    /// keeps the stored config current so a profile save captures the settings and
    /// "record on start" applies on the next start. Unknown id is ignored.
    pub fn set_display_recording_config(
        &mut self,
        id: ChannelId,
        display: crate::config::DisplayRecordingConfig,
    ) -> Result<(), OrchestratorError> {
        self.publish_checked(id, |config| config.display_recording = display)
    }

    /// The recording faults and gaps Channel `id` has had over all its runs,
    /// Raw then Display: what the CLI's summary reports. Counted where they
    /// happen, so none is lost with an event the queue dropped (LC-2).
    /// Whether the completed run lost recorder continuity notices.
    pub fn incomplete_recording_evidence(&self, id: ChannelId) -> bool {
        self.channels
            .get(&id)
            .and_then(|channel| channel.last_run_summary.as_ref())
            .is_some_and(|summary| summary.incomplete_recording_evidence)
    }

    pub fn recording_faults(&self, id: ChannelId) -> [u64; 2] {
        self.channels
            .get(&id)
            .map(|channel| channel.recording_faults.counts())
            .unwrap_or_default()
    }

    /// Whether each of Channel `id`'s recordings, Raw then Display, was not
    /// recording when its latest run stopped: in a gap, faulted while
    /// stopping, or never begun (ADR-107).
    pub fn recording_down_at_stop(&self, id: ChannelId) -> [bool; 2] {
        self.channels
            .get(&id)
            .map(|channel| channel.recording_faults.down_at_stop())
            .unwrap_or_default()
    }

    /// How many times each of Channel `id`'s Match Rules has fired over all
    /// its runs, with the rule's name, in the order the rules are listed
    /// (ADR-108). Empty for an unknown id.
    pub fn match_firings(&self, id: ChannelId) -> Vec<(String, u64)> {
        let Some(channel) = self.channels.get(&id) else {
            return Vec::new();
        };
        let counts = channel.match_firings.counts();
        channel
            .config
            .match_rules
            .iter()
            .enumerate()
            .map(|(rank, rule)| (rule.name.clone(), counts.get(rank).copied().unwrap_or(0)))
            .collect()
    }

    /// Datagrams the operating system dropped on Channel `id` over all its
    /// runs, and whether a run could not count them (ADR-111). Nothing for
    /// an unknown id.
    pub fn kernel_drops(&self, id: ChannelId) -> KernelDrops {
        self.channels
            .get(&id)
            .map(|channel| channel.kernel_drops.get())
            .unwrap_or_default()
    }

    /// Request an on-demand snapshot of a Channel's *small* observable state (§137,
    /// ADR-006): diagnostics, recent match firings, per-view pause state, recording
    /// state, liveness, and the stream end offset. The scrollback bytes come
    /// separately via [`stream_delta`](Self::stream_delta).
    ///
    /// Always serves for a known Channel — a live pipeline answers when running;
    /// otherwise a minimal snapshot carries the retained history (the last run's
    /// diagnostics and its final liveness facts, so a stopped channel's byte total
    /// reads exact at rest). Every reply is stamped with the **effective lifecycle
    /// state**, which is what lets a polling consumer self-correct a lifecycle
    /// event that dropped (ADR-006: events are advisory; the poll is the truth).
    /// Each reply's `provenance` says whether it was measured for this request,
    /// is the last answer of this run served because the pipeline did not
    /// answer in time (with its age), or is retained from an earlier run.
    /// `None` only for an unknown id.
    pub async fn snapshot(&self, id: ChannelId) -> Option<ChannelSnapshot> {
        let channel = self.channels.get(&id)?;
        let live = match channel.handle.as_ref() {
            Some(tasks) => match tasks.snapshot().await {
                Some(fresh) => {
                    lock_recover(&channel.last_good).snapshot =
                        Some((fresh.clone(), tokio::time::Instant::now()));
                    Some(fresh)
                }
                // No reply in time: this run's last answer, not the retained
                // figures of an earlier run.
                None => {
                    let cached = lock_recover(&channel.last_good).snapshot.clone();
                    cached.map(|(mut old, measured)| {
                        old.provenance = cached_provenance(measured);
                        old
                    })
                }
            },
            None => None,
        };
        let unanswered = channel.handle.is_some() && live.is_none();
        let mut snap = match live {
            Some(mut snap) => {
                snap.diagnostic_counts = channel.since_start + snap.diagnostic_counts;
                snap
            }
            None => retained_snapshot(id, channel),
        };
        if unanswered {
            snap.provenance = Provenance::Retained;
        }
        snap.state = channel.effective_state();
        snap.reconnect_pending = channel.reconnect_pending();
        snap.reconnect = channel.reconnect_progress(Instant::now());
        snap.last_run_summary = channel.last_run_summary.clone();
        Some(snap)
    }

    /// Cheap O(1) liveness stats for a data Channel (§91.1, ADR-006) — the counters
    /// a multi-channel overview shows per tab, without cloning the scrollback.
    /// Like [`snapshot`](Self::snapshot), always serves for a known Channel (live
    /// counters when running, retained totals otherwise) and stamps the effective
    /// lifecycle state — the overview polls this for *every* tab, so this lane is
    /// what self-corrects a dropped lifecycle event on non-selected channels.
    /// `None` only for an unknown id.
    pub async fn channel_stats(&self, id: ChannelId) -> Option<ChannelStats> {
        let channel = self.channels.get(&id)?;
        let live = match channel.handle.as_ref() {
            Some(tasks) => match tasks.stats().await {
                Some(fresh) => {
                    lock_recover(&channel.last_good).stats =
                        Some((fresh.clone(), tokio::time::Instant::now()));
                    Some(fresh)
                }
                None => {
                    let cached = lock_recover(&channel.last_good).stats.clone();
                    cached.map(|(mut old, measured)| {
                        old.provenance = cached_provenance(measured);
                        old
                    })
                }
            },
            None => None,
        };
        let unanswered = channel.handle.is_some() && live.is_none();
        let mut stats = match live {
            Some(mut stats) => {
                stats.event_count += channel.since_start.events;
                stats.warning_count += channel.since_start.warnings;
                stats.error_count += channel.since_start.errors;
                stats
            }
            None => retained_stats(channel),
        };
        if unanswered {
            stats.provenance = Provenance::Retained;
        }
        stats.state = channel.effective_state();
        stats.reconnect_pending = channel.reconnect_pending();
        stats.reconnect = channel.reconnect_progress(Instant::now());
        Some(stats)
    }

    /// Incremental stream bytes since the consumer's cursor (§87, ADR-009): only
    /// what is new, so a live viewer never re-ships the whole retained scrollback
    /// (up to the 256 KB cap) each poll. `None` when unknown or not running, and
    /// when the pipeline does not answer in time: unlike a snapshot there is no
    /// last good value to serve, since repeating an old delta would break the
    /// cursor contract.
    pub async fn stream_delta(&self, id: ChannelId, since: u64) -> Option<StreamDelta> {
        self.channels
            .get(&id)?
            .handle
            .as_ref()?
            .stream_delta(since)
            .await
    }

    pub fn channel_ids(&self) -> Vec<ChannelId> {
        self.channels.keys().copied().collect()
    }

    /// Begin or stop Raw recording on a running data Channel live, without a restart
    /// (§50.2, ADR-012) — the manual counterpart of the match-rule `Record` action,
    /// sharing the pipeline's lazy begin / clean finalize path. `enabled = true`
    /// begins (a no-op if already recording); `false` stops and finalizes. Returns
    /// `Ok(false)` when the Channel is unknown or not running, and
    /// [`OrchestratorError::NotTakenInTime`] when its command queue stayed full
    /// for `COMMAND_HANDOFF_WAIT`, so the caller is never held behind a stuck
    /// pipeline. The outcome
    /// is observed via the snapshot's recording state; a begin failure — including no
    /// destination configured, or the destination in use (§121) — records a diagnostic
    /// and raises a `RecordingFaulted` event (§55), leaving the Channel Running.
    pub async fn set_recording(
        &self,
        id: ChannelId,
        enabled: bool,
        raw: crate::config::RawRecordingConfig,
    ) -> Result<bool, OrchestratorError> {
        // Use the settings the caller read at click time (the editor's current
        // values), not committed config — so Record records to exactly what's on
        // screen, with no Apply/restart (ADR-012). The channel name comes from the
        // committed config (it's a live rename, not part of the recording settings).
        let Some(channel) = self.channels.get(&id) else {
            return Ok(false);
        };
        let settings = self.settings_from(&raw, channel.config.name.as_str());
        match channel.handle.as_ref() {
            Some(tasks) => hand_off_result(id, tasks.set_recording(enabled, settings).await),
            None => Ok(false),
        }
    }

    /// Begin or stop **Display** recording on a running data Channel live, without
    /// a restart (§54, ADR-012) — the Raw toggle's sibling, same return and fault
    /// contract as [`set_recording`](Self::set_recording). Settings come from the
    /// caller's click-time config; the renderer comes from the channel's stored
    /// display view (kept current by `set_view_config`), so the `.disp`
    /// records what the view shows.
    pub async fn set_display_recording(
        &self,
        id: ChannelId,
        enabled: bool,
        display: crate::config::DisplayRecordingConfig,
    ) -> Result<bool, OrchestratorError> {
        let Some(channel) = self.channels.get(&id) else {
            return Ok(false);
        };
        let settings = self.display_settings_from(
            &display,
            channel.config.name.as_str(),
            display_renderer(&channel.config),
        );
        match channel.handle.as_ref() {
            Some(tasks) => {
                hand_off_result(id, tasks.set_display_recording(enabled, settings).await)
            }
            None => Ok(false),
        }
    }

    /// Build [`DisplayRecordingSettings`] from a Display recording config + channel
    /// name + renderer — [`settings_from`](Self::settings_from)'s Display sibling,
    /// with the same rotation Refuse→Append coercion (§59). `None` when no
    /// destination is set (the pipeline faults the begin with a clear message).
    fn display_settings_from(
        &self,
        display: &crate::config::DisplayRecordingConfig,
        channel_name: &str,
        renderer: DisplayView,
    ) -> Option<DisplayRecordingSettings> {
        display
            .destination
            .clone()
            .map(|destination| DisplayRecordingSettings {
                destination,
                channel_name: channel_name.to_string(),
                overwrite: crate::record::effective_overwrite(
                    display.overwrite_policy,
                    display.file_rotation,
                ),
                file_rotation: display.file_rotation,
                queue_budget: self.caps.recording_queue_budget,
                size_cap: display.size_cap(),
                extra: DisplayExtra {
                    renderer,
                    mark_gaps: display.mark_gaps,
                },
            })
    }

    /// Drive the RTS output line of a running serial Channel (§161).
    pub async fn set_rts(&self, id: ChannelId, on: bool) -> Result<(), OrchestratorError> {
        self.serial_command(id, SerialControlCommand::SetRts(on))
            .await
    }

    /// Drive the DTR output line of a running serial Channel (§161).
    pub async fn set_dtr(&self, id: ChannelId, on: bool) -> Result<(), OrchestratorError> {
        self.serial_command(id, SerialControlCommand::SetDtr(on))
            .await
    }

    async fn serial_command(
        &self,
        id: ChannelId,
        command: SerialControlCommand,
    ) -> Result<(), OrchestratorError> {
        let control = self
            .channels
            .get(&id)
            .and_then(|c| c.serial_control.as_ref())
            .ok_or(OrchestratorError::SerialControlUnavailable(id))?;
        if matches!(command, SerialControlCommand::SetRts(_))
            && matches!(&self.channels[&id].config.interface,InterfaceConfig::Serial(s) if s.flow_control==crate::config::FlowControl::RtsCts)
        {
            return Err(OrchestratorError::RtsByFlow);
        }
        let permit = tokio::time::timeout(
            super::channel::COMMAND_HANDOFF_WAIT,
            control.commands.reserve(),
        )
        .await
        .map_err(|_| OrchestratorError::NotTakenInTime(id))?
        .map_err(|_| OrchestratorError::SerialControlUnavailable(id))?;
        if !lock_recover(&control.state).admit(command) {
            return Err(OrchestratorError::LinePending);
        }
        permit.send(command);
        Ok(())
    }

    /// The current serial control-line state of a running serial Channel (§161, the
    /// pull side of `ControlLinesChanged`); `None` if it is not a running serial
    /// Channel.
    ///
    /// `None` means exactly that — not a running serial Channel. A faulted
    /// Channel keeps its control cell until it is stopped, but the reader that
    /// kept the cell current has ended, so its last levels are not served. A
    /// poisoned cell recovers its last value (`core::sync`) rather than
    /// reporting `None`, which the GUI would read as "no serial panel here" and
    /// hide the lines entirely.
    pub fn serial_control_lines(&self, id: ChannelId) -> Option<SerialControlLines> {
        let channel = self.channels.get(&id)?;
        if channel.effective_state() != ChannelState::Running {
            return None;
        }
        let control = channel.serial_control.as_ref()?;
        let mut snapshot = *lock_recover(&control.state);
        if control.commands.is_closed() {
            snapshot.disconnected();
        }
        Some(snapshot)
    }

    pub fn has_pending(&self, id: ChannelId) -> bool {
        self.channels.get(&id).is_some_and(|c| c.pending.is_some())
    }

    /// The accepted-but-unapplied configuration for a Channel (§13), if any.
    pub fn pending(&self, id: ChannelId) -> Option<&ChannelConfig> {
        self.channels.get(&id).and_then(|c| c.pending.as_ref())
    }

    /// Pause a Channel's Display View (§11, §50): reception, recording and
    /// numbering are unaffected. Errors while the Channel is not running.
    pub fn pause_display(&self, channel: ChannelId) -> Result<(), OrchestratorError> {
        self.display_pause(channel)?.pause();
        Ok(())
    }

    /// Resume a paused Display View (§11).
    pub fn resume_display(&self, channel: ChannelId) -> Result<(), OrchestratorError> {
        self.display_pause(channel)?.resume();
        Ok(())
    }

    fn display_pause(&self, channel: ChannelId) -> Result<&DisplayPause, OrchestratorError> {
        self.channels
            .get(&channel)
            .ok_or(OrchestratorError::UnknownChannel(channel))?
            .display_pause
            .as_ref()
            .ok_or(OrchestratorError::NoRunningDisplay(channel))
    }

    /// Keep the checked Resume destinations through device open and reconnect.
    pub(crate) fn pin_resume_destinations(
        &mut self,
        id: ChannelId,
        pins: Vec<(std::path::PathBuf, uuid::Uuid)>,
    ) {
        if let Some(channel) = self.channels.get_mut(&id) {
            channel.resume_destinations = pins;
        }
    }

    /// Start a Channel (§10.1): Stopped → Starting → Running, opening the
    /// interface. A resource failure takes Starting → Faulted (§8.2, §71).
    /// The three phases run back to back; a caller that must keep serving
    /// others while an interface opens runs them itself (ADR-052).
    pub async fn start(&mut self, id: ChannelId) -> Result<(), OrchestratorError> {
        let ticket = self.begin_start(id)?;
        let opened = ticket.open().await;
        self.finish_start(opened)
    }

    /// Admit a start (ADR-052): check the transition and the Channel's claim,
    /// count the open against the work pool, mark the Channel Starting and
    /// set its open running as a task of its own. Refused before any of that
    /// when the Channel or its port is still held by an earlier open, or the
    /// pool is full. [`StartTicket::open`] waits for the result, and
    /// [`finish_start`](Self::finish_start) lands it. A Channel that cannot be
    /// built still gets a ticket, whose open fails, so every start fault lands
    /// the same way.
    pub fn begin_start(&mut self, id: ChannelId) -> Result<StartTicket, OrchestratorError> {
        self.reconcile();
        let (config, instance) = {
            let channel = self
                .channels
                .get(&id)
                .ok_or(OrchestratorError::UnknownChannel(id))?;
            let from = channel.effective_state();
            // A Faulted Channel goes back to Stopped first (§8.5); only an
            // automatic reconnect opens straight from Faulted.
            if from != ChannelState::Stopped {
                return Err(OrchestratorError::IllegalTransition {
                    from,
                    to: ChannelState::Starting,
                });
            }
            (channel.config.clone(), channel.instance)
        };
        let ticket = self.admit_open(id, instance, config, false)?;
        // The rows count from a user's Start (ADR-105); a reconnect keeps
        // counting into the same figures.
        if let Some(channel) = self.channels.get_mut(&id) {
            channel.since_start = crate::diagnostics::DiagnosticCounts::default();
        }
        Ok(ticket)
    }

    /// Begin an automatic reconnect attempt's open (§9.1): straight from
    /// Faulted to Starting, with no Stopped between. The attempt's task first
    /// drains the faulted run, so its port is released before the reopen, and
    /// hands its facts to be settled before the new run can land; a Stop that
    /// withdraws the attempt still has them settled.
    pub fn begin_reconnect(&mut self, id: ChannelId) -> Result<StartTicket, OrchestratorError> {
        self.reconcile();
        let channel = self
            .channels
            .get(&id)
            .ok_or(OrchestratorError::UnknownChannel(id))?;
        let from = channel.effective_state();
        if from != ChannelState::Faulted {
            return Err(OrchestratorError::IllegalTransition {
                from,
                to: ChannelState::Starting,
            });
        }
        let (config, instance) = (channel.config.clone(), channel.instance);
        self.admit_open(id, instance, config, true)
    }

    /// The part of a start shared with an automatic reconnect: admission,
    /// Starting, and the open's task. `reopen` takes the faulted run along,
    /// for the task to drain first.
    fn admit_open(
        &mut self,
        id: ChannelId,
        instance: u64,
        config: ChannelConfig,
        reopen: bool,
    ) -> Result<StartTicket, OrchestratorError> {
        // The open runs as a task, so check it can before changing anything.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return Err(OrchestratorError::NoRuntime);
        };
        let (resource, units) = match &config.interface {
            InterfaceConfig::Serial(serial) => {
                (Some(Resource::serial(&serial.port)), SERIAL_RUN_UNITS)
            }
            InterfaceConfig::Udp(udp) => (
                Resource::udp(&udp.bind_address, udp.port, udp.shared_port),
                UDP_RUN_UNITS,
            ),
        };
        // A user's Start is admitted here, so a refusal is its answer. A
        // reconnect is admitted by its task once it has drained the faulted
        // run, so that run's units are back unless its work is stuck: a run
        // that fills the pool can still be replaced. It does not count the
        // faulted run's claim against itself.
        let admission = if reopen {
            Admission::AfterDrain {
                prior: self.channels.get(&id).and_then(|c| c.run_id),
                pending: PendingClaim::new(),
            }
        } else {
            Admission::Now(
                self.pool
                    .admit_run(instance, resource.clone(), units)
                    .map_err(refused)?,
            )
        };
        let open_watch = match &admission {
            Admission::Now(run) => run.claim_watch(),
            Admission::AfterDrain { pending, .. } => pending.watch(),
        };
        let pool = self.pool.clone();
        let mut recordings = Arc::default();
        if let Some(channel) = self.channels.get_mut(&id) {
            if !reopen {
                channel.recordings = Arc::default();
            }
            recordings = Arc::clone(&channel.recordings);
        }

        // Note: a recording-destination collision (§121, ADR-014) is **not** checked
        // here — it must not fault the *channel* (reception is fine; only recording can't
        // start). It is enforced by the advisory file lock when the recorder opens its
        // file, which surfaces a recording fault that leaves the channel Running. (An
        // earlier version faulted the whole channel here, which wrongly stopped reception
        // and showed the bind/port recourse.)

        let op = new_operation();
        let withdrawn = Arc::new(AtomicBool::new(false));
        let prior = if reopen {
            self.channels
                .get_mut(&id)
                .map(|c| (c.handle.take(), c.active_run.take()))
        } else {
            None
        };
        // Install a fresh fault flag for this run (ADR-006); the monitor flips it
        // on a spontaneous fault and `state()`/validation read it back.
        if let Some(channel) = self.channels.get_mut(&id) {
            channel.faulted = Arc::new(AtomicBool::new(false));
            channel.phase = Phase::Opening {
                op,
                withdrawn: Arc::clone(&withdrawn),
                open: open_watch,
                reconnect: reopen,
            };
            // `retained_diagnostics` is left in place: `spawn_data` reads it to seed the
            // new pipeline (§88). While Running, the live pipeline snapshot is served
            // instead (the handle exists), so this stale copy is never shown; the next
            // stop replaces it with the new run's log.
        }
        let prepared = self
            .channel_caps(&config)
            .and_then(|caps| Ok((caps, Self::build_interface(id, &config.interface)?)));
        let (deliver, landing) = oneshot::channel();
        let orphans = Arc::clone(&self.orphans);
        let settlements = Arc::clone(&self.settlements);
        #[cfg(test)]
        let dispatches = self.dispatches.clone();
        #[cfg(test)]
        let (delay, hold) = (self.open_delay, self.open_hold.clone());
        let pins = self
            .channels
            .get(&id)
            .map(|c| c.resume_destinations.clone())
            .unwrap_or_default();
        let accepted = config.clone();
        #[expect(
            clippy::disallowed_methods,
            reason = "its result travels in a Landing; a panic ends the landing, and the ticket reports OpenEnded"
        )]
        runtime.spawn(async move {
            // The reservation holds the run's units and claim until the last
            // of its work ends, however its waiter fared: a serial open's
            // worker holds the thread lane, and the landed run hands it on.
            if let Some((handle, run)) = prior {
                // The faulted run's tasks have ended, so this is quick; a
                // finalize stuck on a drive is bounded like any stop's.
                let drained = tokio::time::timeout(Listener::STOP_GRACE, drain_handle(handle))
                    .await
                    .ok();
                lock_recover(&settlements).push(Settlement {
                    id,
                    instance,
                    run,
                    drained,
                });
            }
            // Settle the old run even if Stop withdrew its replacement.
            if reopen && withdrawn.load(Ordering::Acquire) {
                return;
            }
            let reservation = match admission {
                Admission::Now(run) => Ok(run),
                Admission::AfterDrain { prior, pending } => pool
                    .admit_run_after(prior, pending, instance, resource, units)
                    .map_err(refused),
            };
            #[cfg(test)]
            {
                if let Some(hold) = hold {
                    if let Ok(permit) = hold.acquire().await {
                        permit.forget();
                    }
                }
                if let Some(delay) = delay {
                    tokio::time::sleep(delay).await;
                }
            }
            let (opened, reservation) = match reservation {
                Ok(run) => {
                    if withdrawn.load(Ordering::Acquire) {
                        return;
                    }
                    let run = run.with_recordings(recordings);
                    let mut prepared = prepared;
                    if !pins.is_empty() {
                        use crate::record::{physical, segments::read_marker};
                        let keep = physical::Keep::for_run(&run, Lane::Raw, None);
                        let check = physical::run(&keep, move |keep| {
                            for (folder, expected) in pins {
                                if read_marker(&folder)? != expected
                                    || !keep.run().pin_destination(&folder, expected)
                                {
                                    return Err(std::io::Error::other(
                                        folder.display().to_string(),
                                    )
                                    .into());
                                }
                            }
                            Ok(())
                        })
                        .await;
                        if let Err(e) = check {
                            prepared = Err(OrchestratorError::DestinationChanged(e.to_string()));
                        }
                    }
                    if withdrawn.load(Ordering::Acquire) {
                        return;
                    }
                    #[cfg(test)]
                    dispatches.fetch_add(1, Ordering::Relaxed);
                    (open_interface(prepared, &run, &withdrawn).await, Some(run))
                }
                Err(refusal) => (Err(refusal), None),
            };
            let opened = OpenedStart {
                id,
                instance,
                op,
                run: ActiveRun::begin(),
                config: accepted,
                opened,
                reservation,
            };
            if withdrawn.load(Ordering::Acquire) {
                // A Stop withdrew this open: close what it opened here.
                return;
            }
            // Delivered or not, the landing owns the result: if nobody
            // takes it, its drop queues it for the coordinator.
            let _ = deliver.send(Landing::new(opened, Arc::clone(&orphans)));
        });
        Ok(StartTicket {
            id,
            instance,
            op,
            config,
            landing,
            orphans: Arc::clone(&self.orphans),
        })
    }

    /// Land a start (ADR-052): wire the opened interface into its pipeline and
    /// take the Channel to Running, or take it to Faulted with the reason
    /// retained (§8.2, §71). Only the open the Channel is waiting for may
    /// land: a result for another operation, an earlier instance of the
    /// Channel, or an open a Stop withdrew is dropped, closing what it opened.
    pub fn finish_start(&mut self, opened: OpenedStart) -> Result<(), OrchestratorError> {
        let OpenedStart {
            id,
            instance,
            op,
            run,
            config,
            opened,
            reservation,
        } = opened;
        self.apply_settlements();
        let channel = self
            .channels
            .get(&id)
            .ok_or(OrchestratorError::UnknownChannel(id))?;
        let current = channel.instance == instance
            && matches!(channel.phase, Phase::Opening { op: o, .. } if o == op);
        if !current {
            return Err(OrchestratorError::IllegalTransition {
                from: channel.effective_state(),
                to: ChannelState::Running,
            });
        }
        let faulted = channel.faulted.clone();
        match opened.and_then(|opened| {
            reservation
                .map(|run| (opened, run))
                .ok_or(OrchestratorError::OpenEnded)
        }) {
            Ok(((caps, interface), reservation)) => {
                let run_id = reservation.id();
                let (handle, serial_control) =
                    self.wire(id, &config, interface, caps, faulted, reservation);
                let display_pause = Some(handle.display_pause().clone());
                if let Some(channel) = self.channels.get_mut(&id) {
                    channel.start_worked();
                    channel.handle = Some(handle);
                    *lock_recover(&channel.last_good) = LastGood::default();
                    channel.display_pause = display_pause;
                    channel.serial_control = serial_control;
                    channel.phase = Phase::Running { op };
                    channel.run_id = Some(run_id);
                    channel.active_run = Some(ActiveRun {
                        label: config.name.as_str().to_owned(),
                        transport: transport_name(&config.interface),
                        ..run
                    });
                }
                let _ = self.events_tx.try_send(RuntimeEvent::ChannelStarted(id));
                Ok(())
            }
            Err(err) => {
                if let Some(channel) = self.channels.get_mut(&id) {
                    channel.phase = Phase::Faulted { lingering: None };
                }
                // Retain the start fault as an ERROR diagnostic (a bind conflict never
                // ran a pipeline, so it isn't in any pipeline log) — so it shows in the
                // diagnostics list and survives the next restart like the INFO entries.
                // Named for the channel, matching how the GUI labels it. Bounded by the
                // same error limit a running pipeline applies.
                let limit = self.error_retention(&config);
                if let Some(channel) = self.channels.get_mut(&id) {
                    let name = channel.config.name.as_str().to_owned();
                    let diagnostic =
                        crate::diagnostics::Diagnostic::error(format!("{name}: {err}"));
                    // The event log gets a new fault at once and the same one
                    // again at most once per interval, with a count (§118); the
                    // retained list merges repeats into one counted entry.
                    if let Some(line) = channel.start_fault_log_line(&diagnostic, Instant::now()) {
                        crate::diagnostics::emit_to_event_log(&name, id, &line);
                    }
                    channel.retain_diagnostic(diagnostic, limit);
                }
                let _ = self.events_tx.try_send(RuntimeEvent::ChannelFaulted(id));
                Err(err)
            }
        }
    }

    /// Settle what callers left behind: an open whose ticket was dropped
    /// lands here, and a stop whose ticket and result were both dropped lands
    /// as incomplete. So no Channel waits in Starting or Stopping for a
    /// caller that has gone.
    fn reconcile(&mut self) {
        self.apply_settlements();
        let orphans = std::mem::take(&mut *lock_recover(&self.orphans));
        for opened in orphans {
            let _ = self.finish_start(opened);
        }
        let due: Vec<ChannelId> = self
            .channels
            .iter()
            .filter(|(_, c)| {
                matches!(&c.phase, Phase::Stopping { outcome, deadline, .. }
                    if outcome.is_done() || deadline.passed())
            })
            .map(|(id, _)| *id)
            .collect();
        for id in due {
            self.land_stop(id);
        }
    }

    /// Settle what callers left behind (see `reconcile`), for a caller with
    /// no other reason to call in.
    pub fn settle(&mut self) {
        self.reconcile();
    }

    /// The units of potentially blocked work that runs hold now, including
    /// runs whose Channel has stopped or gone but whose work has not ended.
    pub fn blocked_work(&self) -> usize {
        self.pool.units_taken()
    }

    /// Stop a Channel (§10.2). A Running Channel is stopped gracefully (§110); a
    /// Starting Channel's open is withdrawn, and whatever it opens is closed
    /// rather than run; a Faulted Channel is returned to Stopped (§8.5). Other
    /// states are illegal.
    ///
    /// Split into three phases so a caller can bound only the *await* without
    /// abandoning the bookkeeping: `begin_stop` marks Stopping and takes out
    /// what must be waited for (cheap, synchronous), [`StopTicket::drain`]
    /// waits for it, and `finish_stop` lands the Channel in Stopped.
    ///
    /// Bounded by one deadline, [`STOP_GRACE`](Self::STOP_GRACE) from the
    /// Stop: work still running then (a drive that stopped answering, an open
    /// stuck in the OS) is abandoned and logged as "finalization incomplete",
    /// and the Channel still lands in Stopped, so no caller, the GUI's driver
    /// included, waits on it indefinitely. The abandoned work stays counted,
    /// and keeps the Channel and its port from opening again, until it ends.
    pub async fn stop(&mut self, id: ChannelId) -> Result<(), OrchestratorError> {
        let ticket = self.begin_stop(id)?;
        let drained = ticket.drain().await;
        self.finish_stop(drained);
        Ok(())
    }

    /// Admit a stop (ADR-052): mark the Channel Stopping, take out its tasks
    /// or withdraw its open, and start the Stop's deadline. Illegal from
    /// Stopped and Stopping.
    pub fn begin_stop(&mut self, id: ChannelId) -> Result<StopTicket, OrchestratorError> {
        self.reconcile();
        self.begin_stop_by(id, Deadline::after(Self::STOP_GRACE))
    }

    fn begin_stop_by(
        &mut self,
        id: ChannelId,
        deadline: Deadline,
    ) -> Result<StopTicket, OrchestratorError> {
        let channel = self
            .channels
            .get_mut(&id)
            .ok_or(OrchestratorError::UnknownChannel(id))?;
        // The drain starts here, so check it can before changing anything.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return Err(OrchestratorError::NoRuntime);
        };
        let state = channel.effective_state();
        let (handle, open) = match &channel.phase {
            // Running → graceful drain; Faulted → §8.5 recovery. Both consume the
            // handle (a spontaneous fault leaves one whose tasks have already ended; a
            // start-time fault leaves none).
            Phase::Faulted { lingering } => (channel.handle.take(), lingering.clone()),
            _ if state == ChannelState::Faulted => (channel.handle.take(), None),
            Phase::Running { .. } => (channel.handle.take(), None),
            // Withdraw the open: it may no longer land, and closes what it opens.
            Phase::Opening {
                withdrawn, open, ..
            } => {
                withdrawn.store(true, Ordering::Release);
                (None, Some(open.clone()))
            }
            Phase::Stopped | Phase::Stopping { .. } => {
                return Err(OrchestratorError::IllegalTransition {
                    from: state,
                    to: ChannelState::Stopped,
                })
            }
        };
        let op = new_operation();
        let outcome = StopOutcome::new();
        channel.phase = Phase::Stopping {
            op,
            outcome: Arc::clone(&outcome),
            deadline,
            faulted: state == ChannelState::Faulted,
        };
        // Drain the Channel's tasks, and wait for a withdrawn open to let go.
        // The drain only waits, so it takes no units: the run's own work
        // holds them until it ends.
        let finished = Arc::clone(&outcome);
        #[expect(
            clippy::disallowed_methods,
            reason = "the Stop's outcome: a panic leaves it unfinished, and the Stop lands incomplete at its deadline"
        )]
        runtime.spawn(async move {
            #[expect(
                clippy::disallowed_methods,
                reason = "awaited below; a panic is Drained::pipeline_panicked"
            )]
            let drain = tokio::spawn(drain_handle(handle));
            let drained = drain.await.unwrap_or_else(|_| Drained::pipeline_panicked());
            if let Some(open) = open {
                open.released().await;
            }
            finished.finish(drained);
        });
        Ok(StopTicket {
            id,
            op,
            deadline,
            outcome,
        })
    }

    /// Land a stop in Stopped (ADR-052). Returns the Channel's name when its
    /// finalization is incomplete: the deadline passed with work still
    /// running, the pipeline's own close gave up, or the pipeline panicked.
    /// A result for a stop the Channel is no longer in changes nothing.
    pub fn finish_stop(&mut self, drained: DrainedStop) -> Option<String> {
        let current = self
            .channels
            .get(&drained.id)
            .is_some_and(|c| matches!(c.phase, Phase::Stopping { op, .. } if op == drained.op));
        if !current {
            return None;
        }
        self.land_stop(drained.id)
    }

    /// Land a stopping Channel from its Stop's outcome: what the drain came
    /// to, or incomplete if it has not finished.
    fn land_stop(&mut self, id: ChannelId) -> Option<String> {
        let drained = match self.channels.get(&id).map(|c| &c.phase) {
            Some(Phase::Stopping { outcome, .. }) => lock_recover(&outcome.drained).take(),
            _ => return None,
        };
        self.finish_drained(id, drained)
    }

    /// Land a stopping Channel in Stopped; `None` marks a stop whose deadline
    /// passed, which is logged as "finalization incomplete". Returns the
    /// Channel's name when its finalization is incomplete: abandoned, given up
    /// by the pipeline, or a pipeline that panicked (logged here, as it logged
    /// nothing itself).
    fn finish_drained(&mut self, id: ChannelId, drained: Option<Drained>) -> Option<String> {
        let incomplete = self.land_drained(id, drained);
        if let Some(name) = &incomplete {
            self.record_incomplete_stop(name.clone());
        }
        incomplete
    }

    /// Keep `name` for the shutdown outcome, once.
    fn record_incomplete_stop(&mut self, name: String) {
        if !self.incomplete_stops.contains(&name) {
            self.incomplete_stops.push(name);
        }
    }

    fn land_drained(&mut self, id: ChannelId, drained: Option<Drained>) -> Option<String> {
        self.apply_settlements();
        let Some(drained) = drained else {
            // A timed-out drain has no final snapshot, and nothing has said so.
            self.land_stopped(id, None, false);
            return Some(self.note_finalization_incomplete(id));
        };
        self.land_stopped(id, drained.snapshot, drained.finalized);
        if drained.finalized {
            return None;
        }
        // A pipeline that gave up closing on its own, at a fault or within this
        // stop, already carries the diagnostic in its snapshot; one that
        // panicked logged nothing.
        if drained.diagnosed {
            Some(self.channel_name(id))
        } else {
            let name = self.channel_name(id);
            let diagnostic = super::pipeline::finalization_failed(&name);
            Some(self.note_finalization(id, diagnostic))
        }
    }

    /// Admit a stop and hand back only the running Channel's handle, for a
    /// test that drains and lands it by hand (tests only).
    #[cfg(test)]
    fn take_for_stop(
        &mut self,
        id: ChannelId,
    ) -> Result<Option<MonitoredChannel>, OrchestratorError> {
        let channel = self
            .channels
            .get_mut(&id)
            .ok_or(OrchestratorError::UnknownChannel(id))?;
        let state = channel.effective_state();
        if !matches!(state, ChannelState::Running | ChannelState::Faulted) {
            return Err(OrchestratorError::IllegalTransition {
                from: state,
                to: ChannelState::Stopped,
            });
        }
        // Stopping with an outcome nothing fills: the test lands it by hand.
        channel.phase = Phase::Stopping {
            op: new_operation(),
            outcome: StopOutcome::new(),
            deadline: Deadline::after(Self::STOP_GRACE),
            faulted: state == ChannelState::Faulted,
        };
        Ok(channel.handle.take())
    }

    /// A Channel's name for output, or its id when it is not known.
    fn channel_name(&self, id: ChannelId) -> String {
        self.channels
            .get(&id)
            .map_or_else(|| id.to_string(), |c| c.config.name.as_str().to_owned())
    }

    /// Land a Channel in Stopped: clear its Display Views, reset the fault flag
    /// (so a previously-faulted Channel reads Stopped, not Faulted), and announce
    /// the stop (§110). `finalization_complete` is false when the pipeline's
    /// close or the whole drain was abandoned; the run summary records it
    /// apart from whether a final snapshot exists.
    fn land_stopped(
        &mut self,
        id: ChannelId,
        final_snapshot: Option<ChannelSnapshot>,
        finalization_complete: bool,
    ) {
        let Some(channel) = self.channels.get_mut(&id) else {
            return;
        };
        let ended_by_fault = channel.faulted.load(Ordering::Relaxed)
            || matches!(channel.phase, Phase::Stopping { faulted: true, .. });
        let run = channel.active_run.take();
        self.settle_run(
            id,
            run,
            final_snapshot,
            finalization_complete,
            ended_by_fault,
        );
        if let Some(channel) = self.channels.get_mut(&id) {
            channel.reconnect_state = None;
            channel.reconnect_carry = None;
            channel.phase = Phase::Stopped;
            channel.faulted.store(false, Ordering::Relaxed);
        }
        let _ = self.events_tx.try_send(RuntimeEvent::ChannelStopped(id));
    }

    /// Settle a run that has ended, once (§110): its summary, and the final
    /// snapshot's diagnostics and telemetry retained for the stopped Channel
    /// and the next run. Shared by a Stop and by an automatic reconnect, which
    /// settles the faulted run without announcing a stop.
    fn settle_run(
        &mut self,
        id: ChannelId,
        run: Option<ActiveRun>,
        final_snapshot: Option<ChannelSnapshot>,
        finalization_complete: bool,
        ended_by_fault: bool,
    ) {
        if let Some(channel) = self.channels.get_mut(&id) {
            let ran = run.is_some();
            if let Some(run) = run {
                let finished_at = SystemTime::now();
                channel.last_run_summary = Some(ListenerRunSummary::completed(
                    run.id,
                    id,
                    run.label.clone(),
                    run.transport.to_owned(),
                    run.started_at,
                    finished_at,
                    run.started_monotonic.elapsed(),
                    if ended_by_fault {
                        RunEndReason::TransportFault
                    } else {
                        RunEndReason::StopRequested
                    },
                    final_snapshot.as_ref(),
                    finalization_complete,
                ));
            }
            channel.display_pause = None;
            channel.serial_control = None;
            // Retain the final pipeline's diagnostics (its full log, including the
            // stop-time "Channel stopped"/"Raw recording stopped") so the GUI shows the
            // stopped channel's log and the next start carries it forward. The pipeline's
            // log already includes the prior run's retained entries (seeded at start), so
            // this *replaces* rather than appends — no growth across many cycles.
            // The final liveness facts are retained alongside, with the rolling rate
            // zeroed — at rest the throughput is 0 by definition, but the byte total is
            // the number the user cross-checks against the sender.
            if let Some(snap) = final_snapshot {
                channel.since_start = channel.since_start + snap.diagnostic_counts;
                channel.retained = RetainedTelemetry::from_final(&snap);
                channel.retained_diagnostics = snap.diagnostics.to_sorted_vec();
                channel.repeated_start_fault = None;
                // The stopped channel is polled at the same cadence as a live one,
                // so keep the served form ready rather than regrouping per poll.
                channel.retained_diagnostics_snapshot = Arc::clone(&snap.diagnostics);
            } else if ran {
                // The run ended without a final snapshot: the figures kept are
                // an earlier run's, or none.
                channel.retained.latest_run_final = false;
            }
        }
    }

    /// Settle the faulted runs reconnect attempts have finished draining
    /// (see `admit_open`). Applied before any open lands or any stop lands, so
    /// a run is settled before the next one can be published.
    fn apply_settlements(&mut self) {
        let settled = std::mem::take(&mut *lock_recover(&self.settlements));
        for Settlement {
            id,
            instance,
            run,
            drained,
        } in settled
        {
            if self
                .channels
                .get(&id)
                .is_none_or(|c| c.instance != instance)
            {
                continue;
            }
            // An incomplete drain counts for the shutdown outcome as a timed-out
            // Stop does; a pipeline whose close gave up has logged it already.
            let incomplete = match drained {
                Some(drained) => {
                    self.settle_run(id, run, drained.snapshot, drained.finalized, true);
                    (!drained.finalized).then(|| self.channel_name(id))
                }
                None => {
                    self.settle_run(id, run, None, false, true);
                    Some(self.note_finalization_incomplete(id))
                }
            };
            if let Some(name) = incomplete {
                self.record_incomplete_stop(name);
            }
        }
    }

    /// Accept a configuration change into pending state without applying it
    /// (§13). The active interface keeps its current settings until applied.
    pub fn set_pending_config(
        &mut self,
        id: ChannelId,
        config: CheckedChannel,
    ) -> Result<(), OrchestratorError> {
        let channel = self
            .channels
            .get_mut(&id)
            .ok_or(OrchestratorError::UnknownChannel(id))?;
        channel.pending = Some(config.into_inner());
        Ok(())
    }

    /// Apply a pending configuration via one coordinated restart (§13): stop,
    /// swap in the pending config, then start (only if it was Running).
    pub async fn apply_pending(&mut self, id: ChannelId) -> Result<(), OrchestratorError> {
        if !self.channels.contains_key(&id) {
            return Err(OrchestratorError::UnknownChannel(id));
        }
        if !self.has_pending(id) {
            return Ok(());
        }
        let was_running = self.state(id) == Some(ChannelState::Running);
        if was_running {
            self.stop(id).await?;
        }
        if let Some(channel) = self.channels.get_mut(&id) {
            if let Some(pending) = channel.pending.take() {
                channel.config = pending;
            }
        }
        if was_running {
            self.start(id).await?;
        }
        Ok(())
    }

    /// Stop a Channel only if it is in a state `stop` accepts (Running or Faulted),
    /// returning whether a stop actually happened. A no-op (returns `false`) for any
    /// other state — chiefly Stopped — so callers that just want "make sure it's down"
    /// don't have to special-case the already-Stopped `IllegalTransition`. (Stopping is
    /// transient inside a single `stop` call and never observed across an await, so it
    /// isn't a reachable input here.) Unknown id still errors.
    pub async fn stop_if_live(&mut self, id: ChannelId) -> Result<bool, OrchestratorError> {
        let state = self
            .state(id)
            .ok_or(OrchestratorError::UnknownChannel(id))?;
        if matches!(
            state,
            ChannelState::Running | ChannelState::Faulted | ChannelState::Starting
        ) {
            self.stop(id).await?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// The one lifecycle primitive the command layer drives (§10, §13): optionally
    /// commit a new config, optionally (re)start, in one coordinated, server-side
    /// sequence — so single-channel and bulk flows share exactly one path and the
    /// Faulted→Stopped recovery lives here, not in the GUI.
    ///
    /// - `config: Some(c)` swaps `c` in as the active config (a live channel is
    ///   stopped first so it restarts onto `c`; a stopped one just adopts it).
    /// - `start = true` brings the channel up afterward. A Faulted channel is
    ///   normalized to Stopped first (§8.5), so the direct `Stopped → Starting`
    ///   transition is always legal — the illegal `Faulted → Starting` can't occur.
    ///
    /// With `config = None, start = true` this is a plain start/retry; with
    /// `config = Some, start = true` it is "Apply & Restart"/"Start with this config".
    /// With `config = Some, start = false` it commits the config and leaves the channel
    /// Stopped — note a *live* channel is stopped to adopt it (it does not stay up on
    /// the old config); use `start = true` to bring it back.
    pub async fn commit_and_start(
        &mut self,
        id: ChannelId,
        config: Option<CheckedChannel>,
        start: bool,
    ) -> Result<(), OrchestratorError> {
        if !self.channels.contains_key(&id) {
            return Err(OrchestratorError::UnknownChannel(id));
        }
        if let Some(config) = config {
            // Stop a live channel so it comes back up on the new config; then swap it in.
            self.stop_if_live(id).await?;
            self.commit_config(id, config)?;
        }
        if start {
            // Normalize Faulted/Reconnecting → Stopped so Start is a legal
            // Stopped→Starting transition (§8.5); a Running channel is already up.
            if self.state(id) != Some(ChannelState::Running) {
                self.stop_if_live(id).await?;
                self.start(id).await?;
            }
        }
        Ok(())
    }

    /// Make `config` the Channel's configuration (§13), superseding any
    /// pending one. Meant for a Channel that is not live: stop a live one
    /// first, so it restarts onto `config`.
    pub fn commit_config(
        &mut self,
        id: ChannelId,
        config: CheckedChannel,
    ) -> Result<(), OrchestratorError> {
        if !self.channels.contains_key(&id) {
            return Err(OrchestratorError::UnknownChannel(id));
        }
        self.refuse_rename_unless_stopped(id, config.get().name.as_str())?;
        self.refuse_taken_name(id, config.get().name.as_str())?;
        let channel = self
            .channels
            .get_mut(&id)
            .ok_or(OrchestratorError::UnknownChannel(id))?;
        channel.pending = None;
        channel.config = config.into_inner();
        Ok(())
    }

    /// Rename a Channel (§6). A queued pending config is renamed too, so
    /// applying it later does not revert the name.
    ///
    /// Refused unless the Channel is Stopped, and when another Channel has the
    /// name (§6, LL-3).
    pub fn rename(
        &mut self,
        id: ChannelId,
        name: crate::core::ChannelName,
    ) -> Result<(), OrchestratorError> {
        self.refuse_rename_unless_stopped(id, name.as_str())?;
        self.refuse_taken_name(id, name.as_str())?;
        self.publish_checked(id, |config| config.name = name.clone())?;
        let channel = self
            .channels
            .get_mut(&id)
            .ok_or(OrchestratorError::UnknownChannel(id))?;
        if let Some(pending) = &mut channel.pending {
            pending.name = name;
        }
        Ok(())
    }

    /// Refuse a change of Channel `id`'s name unless it is Stopped (§6). A
    /// run's recording files, their lock and its log lines carry the name it
    /// started under, and a Faulted Channel keeps its run until it is stopped,
    /// so a Channel's name is always its run's. A change of capitals only is a
    /// change: the files carry the exact name. A commit of whole settings
    /// lands after the Stop that Apply & Restart makes first.
    fn refuse_rename_unless_stopped(
        &self,
        id: ChannelId,
        name: &str,
    ) -> Result<(), OrchestratorError> {
        let channel = self
            .channels
            .get(&id)
            .ok_or(OrchestratorError::UnknownChannel(id))?;
        if channel.config.name.as_str() != name
            && channel.effective_state() != ChannelState::Stopped
        {
            return Err(OrchestratorError::RenameUntilStopped(id));
        }
        Ok(())
    }

    /// Refuse `name` for Channel `id` when another Channel has it (LL-3).
    /// Every path that sets a name goes through this: a rename, and a commit
    /// of whole settings, which a Start, Apply & Restart or Start all carries;
    /// a commit once set a name a rename had just refused.
    pub fn refuse_taken_name(&self, id: ChannelId, name: &str) -> Result<(), OrchestratorError> {
        let wanted = crate::config::name_key(name);
        let taken = self.channels.iter().any(|(other, channel)| {
            *other != id && crate::config::name_key(channel.config.name.as_str()) == wanted
        });
        if taken {
            return Err(OrchestratorError::Invalid(vec![
                crate::config::ChannelConfigError::DuplicateChannelName,
            ]));
        }
        Ok(())
    }

    /// Remove a Channel from the registry entirely (e.g. a GUI "remove", or
    /// discarding a misconfigured channel). If it is Running or Faulted it is first
    /// stopped (best-effort) so its tasks and socket are released, then it is
    /// dropped. Unknown id is an error. After this, `state(id)` is `None`.
    pub async fn remove_channel(&mut self, id: ChannelId) -> Result<(), OrchestratorError> {
        let state = self
            .state(id)
            .ok_or(OrchestratorError::UnknownChannel(id))?;
        if matches!(
            state,
            ChannelState::Running | ChannelState::Faulted | ChannelState::Starting
        ) {
            // Release the interface/tasks, or withdraw the open; ignore a stop
            // error — we're discarding it. Work still running after the Stop's
            // deadline stays counted in the pool, which outlives the Channel.
            let _ = self.stop(id).await;
        }
        self.channels.remove(&id);
        Ok(())
    }

    /// The grace period for every stop, application exit included (§110,
    /// §113): generous, since a normal graceful stop drains the small bounded
    /// ingest queue and finalizes files in milliseconds — this only guards
    /// against a stuck finalize, such as a write to a drive that stopped
    /// answering, holding up the caller.
    pub const STOP_GRACE: Duration = Duration::from_secs(3);

    /// Stop every live Channel (§113, application exit), each independently and
    /// all at once, under one deadline [`STOP_GRACE`](Self::STOP_GRACE) away.
    /// Includes spontaneously faulted channels, so their tasks and Display
    /// Views are cleaned up too, and Starting ones, whose opens are withdrawn.
    ///
    /// A blocked operation cannot be cancelled, so a Channel whose stop has
    /// not finished at the deadline is abandoned: it is logged as
    /// "finalization incomplete" (§118) and named in the outcome.
    pub async fn shutdown(&mut self) -> ShutdownOutcome {
        self.shutdown_by(Deadline::after(Self::STOP_GRACE)).await
    }

    /// [`shutdown`](Self::shutdown) under a `deadline` the caller started
    /// earlier, so waits it made first share it rather than add to it.
    pub async fn shutdown_by(&mut self, deadline: Deadline) -> ShutdownOutcome {
        self.reconcile();
        let live: Vec<ChannelId> = self
            .channels
            .iter()
            .filter(|(_, c)| {
                matches!(
                    c.effective_state(),
                    ChannelState::Running | ChannelState::Faulted | ChannelState::Starting
                )
            })
            .map(|(id, _)| *id)
            .collect();
        // Graceful stop (§110) preserves the accepted backlog — it drains the
        // bounded ingest queue into recordings before finalizing — so we prefer
        // it over a forced abort. It is bounded by the one deadline: a stuck
        // drain is abandoned, still counted, and its Channel lands in Stopped.
        let mut drains = tokio::task::JoinSet::new();
        // A Stop already under way is waited for too, within whichever
        // deadline comes first, so its outcome is in this one.
        for (id, channel) in &self.channels {
            if let Phase::Stopping {
                op,
                outcome,
                deadline: its,
                ..
            } = &channel.phase
            {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "joined below; a panicked drain's Stop is landed by reconcile"
                )]
                drains.spawn(
                    StopTicket {
                        id: *id,
                        op: *op,
                        deadline: its.earlier(deadline),
                        outcome: Arc::clone(outcome),
                    }
                    .drain(),
                );
            }
        }
        for id in live {
            if let Ok(ticket) = self.begin_stop_by(id, deadline) {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "joined below; a panicked drain's Stop is landed by reconcile"
                )]
                drains.spawn(ticket.drain());
            }
        }
        while let Some(joined) = drains.join_next().await {
            // A drain that panicked dropped its ticket: `reconcile` lands it.
            if let Ok(drained) = joined {
                self.finish_stop(drained);
            }
        }
        self.reconcile();
        // Every stop of the session that was incomplete, this one's included.
        ShutdownOutcome {
            incomplete: std::mem::take(&mut self.incomplete_stops),
        }
    }

    /// Log that `id`'s stop did not finish within the grace period (§113,
    /// §118), and return its name.
    fn note_finalization_incomplete(&mut self, id: ChannelId) -> String {
        let name = self.channel_name(id);
        let diagnostic = super::pipeline::finalization_incomplete(&name, Self::STOP_GRACE);
        self.note_finalization(id, diagnostic)
    }

    /// Log a finalization `diagnostic` for `id` to the event log and the
    /// Channel's retained errors, and return the Channel's name.
    fn note_finalization(
        &mut self,
        id: ChannelId,
        diagnostic: crate::diagnostics::Diagnostic,
    ) -> String {
        let name = self.channel_name(id);
        let Some(channel) = self.channels.get(&id) else {
            return name;
        };
        let limit = self.error_retention(&channel.config);
        crate::diagnostics::emit_to_event_log(&name, id, &diagnostic);
        if let Some(channel) = self.channels.get_mut(&id) {
            channel.retain_diagnostic(diagnostic, limit);
        }
        name
    }

    /// Drive auto-reconnect (§9.1, §162), waiting for each attempt's open. The
    /// orchestrator has no background loop (ADR-006). The CLI and the GUI's
    /// driver run the phases themselves instead, through
    /// [`reconnects_due`](Self::reconnects_due), so that a slow open does not
    /// hold them up (ADR-052); this serves a caller that can wait.
    ///
    /// For each Channel that is effectively Faulted with reconnect enabled, the
    /// first call arms a backoff timer; once the backoff elapses, this reopens
    /// it straight from Faulted (§9.1: Faulted → Starting → Running), backing
    /// off on failure at the pace in `crate::retry` until it works. The events
    /// are `ChannelReconnecting`, then `ChannelStarted` and
    /// `ChannelReconnected` on success, with no `ChannelStopped` between.
    pub async fn reconnect_tick(&mut self) {
        for attempt in self.reconnects_due(Instant::now(), |_| false) {
            let started = match self.begin_reconnect(attempt.id) {
                Ok(ticket) => {
                    let opened = ticket.open().await;
                    self.finish_start(opened).is_ok()
                }
                Err(_) => false,
            };
            self.finish_reconnect(attempt, started, Instant::now());
        }
    }

    /// The reconnect bookkeeping of [`reconnect_tick`](Self::reconnect_tick)
    /// without the stop and start, for a caller that runs those off its loop
    /// (ADR-052). Arms backoff on a newly faulted Channel and returns the
    /// attempts now due, each announced with `ChannelReconnecting`. A Channel
    /// `busy` says is mid-operation is left for a later tick.
    pub fn reconnects_due(
        &mut self,
        now: Instant,
        busy: impl Fn(ChannelId) -> bool,
    ) -> Vec<ReconnectAttempt> {
        // Called every tick by the CLI and the GUI, so what callers left
        // behind is settled within one tick.
        self.reconcile();
        let candidates: Vec<ChannelId> = self
            .channels
            .iter()
            .filter(|(id, c)| {
                c.effective_state() == ChannelState::Faulted
                    && c.config.reconnect.enabled
                    && !busy(**id)
            })
            .map(|(id, _)| *id)
            .collect();
        let mut due = Vec::new();

        for id in candidates {
            let state = self
                .channels
                .get(&id)
                .and_then(|c| c.reconnect_state.clone());
            match state {
                // First observation of the fault: arm the backoff timer.
                None => {
                    // A fault soon after a successful reconnect continues that
                    // sequence; one after `RECONNECT_STABLE_AFTER` up starts over.
                    let carry = self
                        .channels
                        .get_mut(&id)
                        .and_then(|c| c.reconnect_carry.take())
                        .filter(|c| {
                            now.saturating_duration_since(c.reconnected_at) < RECONNECT_STABLE_AFTER
                        });
                    let (attempts, backoff) = match carry {
                        Some(c) => (c.attempts, c.backoff),
                        None => (0, self.reconnect_backoff.first),
                    };
                    self.set_reconnect_state(
                        id,
                        ReconnectState {
                            attempts,
                            backoff,
                            next_attempt_at: now + backoff,
                        },
                    );
                }
                // Not due yet.
                Some(s) if now < s.next_attempt_at => {}
                Some(s) => {
                    let attempt = s.attempts + 1;
                    let _ = self
                        .events_tx
                        .try_send(RuntimeEvent::ChannelReconnecting(id, attempt));
                    due.push(ReconnectAttempt {
                        id,
                        attempt,
                        previous: s,
                    });
                }
            }
        }
        due
    }

    /// Record how a reconnect attempt's stop and start went (§9.1): announce
    /// the reconnect, or back off for the next attempt. Stopping cleared the
    /// reconnect state, so a failure re-establishes it. `now` is the caller's
    /// clock reading as the start landed: a Channel is stable from then, not
    /// from when the attempt was issued.
    ///
    /// Reconnect may have been turned off while the attempt was out (the GUI
    /// runs it off its loop, ADR-052). Then nothing is kept for a next attempt,
    /// since none would be made.
    pub fn finish_reconnect(&mut self, attempt: ReconnectAttempt, started: bool, now: Instant) {
        let ReconnectAttempt {
            id,
            attempt,
            previous,
        } = attempt;
        let Some(enabled) = self.channels.get(&id).map(|c| c.config.reconnect.enabled) else {
            return;
        };
        let backoff = self.reconnect_backoff.after(previous.backoff);
        if let Some(channel) = self.channels.get_mut(&id) {
            channel.reconnect_state = None;
        }
        if started {
            let _ = self
                .events_tx
                .try_send(RuntimeEvent::ChannelReconnected(id));
            // Not yet proven stable: a fault within `RECONNECT_STABLE_AFTER`
            // carries on from the next attempt and the next backoff step.
            if let Some(channel) = self.channels.get_mut(&id).filter(|_| enabled) {
                channel.reconnect_carry = Some(ReconnectCarry {
                    attempts: attempt,
                    backoff,
                    reconnected_at: now,
                });
            }
            return;
        }
        // Only a Channel still Faulted retries: a Stop may have withdrawn the
        // attempt, and a stopped Channel is not waiting to reconnect.
        if !enabled || self.state(id) != Some(ChannelState::Faulted) {
            return;
        }
        self.set_reconnect_state(
            id,
            ReconnectState {
                attempts: attempt,
                backoff,
                next_attempt_at: Instant::now() + backoff,
            },
        );
    }

    fn set_reconnect_state(&mut self, id: ChannelId, state: ReconnectState) {
        if let Some(channel) = self.channels.get_mut(&id) {
            channel.reconnect_state = Some(state);
        }
    }

    /// Per-channel pipeline capacities, applying this channel's retention limits
    /// (§80, §88) on top of the base capacities. A channel that sets no explicit
    /// diagnostic limit gets the base default (bounded), not the raw backstop —
    /// so an unconfigured channel can't grow its log unbounded for weeks (§124).
    fn channel_caps(
        &self,
        config: &ChannelConfig,
    ) -> Result<PipelineCapacities, OrchestratorError> {
        Ok(self.caps.with_retention(&config.retention)?)
    }

    /// The error-diagnostic limit for a Channel's retained start faults: its
    /// own, or the runtime's when its own is outside the limits.
    fn error_retention(&self, config: &ChannelConfig) -> usize {
        self.channel_caps(config)
            .map_or(self.caps.error_retention, |caps| caps.error_retention)
    }

    /// Refuse to build a Channel whose settings break a limit the runtime
    /// cannot otherwise hold to (ADR-048, §71): match rules. Capacities are
    /// checked as they are made.
    /// Build a Channel's interface for a start (§8.2), without opening it.
    fn build_interface(
        id: ChannelId,
        interface: &InterfaceConfig,
    ) -> Result<UnopenedInterface, OrchestratorError> {
        Ok(match interface {
            InterfaceConfig::Serial(serial) => UnopenedInterface::Serial(build_serial(id, serial)?),
            InterfaceConfig::Udp(udp) => UnopenedInterface::Udp(build_udp(id, udp)?),
        })
    }

    /// Wire an opened interface into a Channel's runtime tasks (§8.2). `faulted`
    /// is the run's shared fault flag (ADR-006), handed to the data-channel
    /// monitor.
    fn wire(
        &self,
        id: ChannelId,
        config: &ChannelConfig,
        interface: OpenedInterface,
        caps: PipelineCapacities,
        faulted: Arc<AtomicBool>,
        reservation: Run,
    ) -> (MonitoredChannel, Option<SerialControl>) {
        match interface {
            OpenedInterface::Serial(opened) => {
                // Serial is the one transport whose reader can stall (§97.1); give
                // it a notice sender so a sustained stall becomes a retained
                // diagnostic + warning in the pipeline (§101, ADR-007).
                let (notice_tx, notice_rx) = mpsc::channel(TRANSPORT_NOTICES);
                // Live control lines (§161): a command inbox to the reader and a
                // shared cell it updates; ControlLinesChanged flows on the events.
                let (cmd_tx, cmd_rx) = mpsc::channel(SERIAL_CONTROL_COMMANDS);
                let state = Arc::new(Mutex::new(SerialControlLines::default()));
                let hooks = SerialControlHooks {
                    commands: cmd_rx,
                    state: state.clone(),
                    events: self.events_tx.clone(),
                };
                let opened = opened
                    .with_notice_sender(notice_tx.clone())
                    .with_control(hooks);
                let serial_stall_state = opened.stall_state();
                let handle = self.spawn_data(
                    id,
                    opened,
                    config,
                    DataSpawnContext {
                        caps,
                        faulted,
                        serial_stall_state: Some(serial_stall_state),
                        notices: (notice_tx, notice_rx),
                        reservation,
                    },
                );
                (
                    handle,
                    Some(SerialControl {
                        commands: cmd_tx,
                        state,
                    }),
                )
            }
            OpenedInterface::Udp(bound) => {
                let (notice_tx, notice_rx) = mpsc::channel(TRANSPORT_NOTICES);
                let bound = bound.with_notice_sender(notice_tx.clone());
                // UDP is async and never stalls the reader. On Linux the transport
                // also publishes its cumulative SO_RXQ_OVFL socket-drop counter;
                // other platforms explicitly report that counter unsupported.
                let handle = self.spawn_data(
                    id,
                    bound,
                    config,
                    DataSpawnContext {
                        caps,
                        faulted,
                        serial_stall_state: None,
                        notices: (notice_tx, notice_rx),
                        reservation,
                    },
                );
                (handle, None)
            }
        }
    }

    fn spawn_data<R: DataTransportRunner>(
        &self,
        id: ChannelId,
        runner: R,
        config: &ChannelConfig,
        context: DataSpawnContext,
    ) -> MonitoredChannel {
        let DataSpawnContext {
            caps,
            faulted,
            serial_stall_state,
            notices,
            reservation,
        } = context;
        spawn_monitored_channel(
            id,
            runner,
            // No pre-built recorders: both taps begin in the pipeline (auto-begin
            // or the live toggle), so a failure surfaces as a recording fault
            // (§55) rather than a start fault.
            None,
            None,
            // Match Rules (§50.2, §165) plus the Raw recording settings a match-
            // triggered `Record` needs (lazy-create from the destination — nothing
            // until a match fires).
            MatchSetup {
                rules: config.match_rules.clone(),
                recording_faults: self
                    .channels
                    .get(&id)
                    .map(|channel| channel.recording_faults.clone())
                    .unwrap_or_default(),
                match_firings: self
                    .channels
                    .get(&id)
                    .map(|channel| channel.match_firings.clone())
                    .unwrap_or_default(),
                kernel_drops: self
                    .channels
                    .get(&id)
                    .map(|channel| channel.kernel_drops.clone())
                    .unwrap_or_default(),
                recording_settings: self.recording_settings(config),
                // ... and the Display settings a `Record { Display | Both }` needs
                // (§54): same lazy-create-from-destination contract as Raw.
                display_recording_settings: self.display_settings_from(
                    &config.display_recording,
                    config.name.as_str(),
                    display_renderer(config),
                ),
                // "Record on start": begin in the pipeline so a start failure surfaces
                // like the live toggle (diagnostic + RecordingFaulted), not silently —
                // including the no-destination case, which `begin_recording` faults.
                auto_begin_recording: config.raw_recording.enabled,
                auto_begin_display_recording: config.display_recording.enabled,
                // Carry the previous run's diagnostics forward so a restart keeps its
                // log (§88, within session).
                prior_diagnostics: self.prior_diagnostics(id),
                channel_name: Some(config.name.as_str().to_owned()),
            },
            caps,
            reservation,
            self.events_tx.clone(),
            faulted,
            serial_stall_state,
            notices,
        )
    }

    /// The Raw recording settings for a `Record` action (§50.2): present whenever a
    /// Raw destination is configured — **independent of `raw_recording.enabled`**, so
    /// a match-triggered `Record` works even when auto-start recording is off. The
    /// auto-start, live-toggle and match-triggered begins all use these settings, so
    /// the three produce the same recording.
    fn recording_settings(&self, config: &ChannelConfig) -> Option<RawRecordingSettings> {
        self.settings_from(&config.raw_recording, config.name.as_str())
    }

    /// The previous run's retained diagnostics for Channel `id`, so a restart carries its
    /// log forward (§88, within session). Empty for a first start — the per-severity caps
    /// bound it on replay into the new pipeline.
    fn prior_diagnostics(&self, id: ChannelId) -> Vec<crate::diagnostics::Diagnostic> {
        self.channels
            .get(&id)
            .map(|c| c.retained_diagnostics.clone())
            .unwrap_or_default()
    }

    /// Build [`RawRecordingSettings`] from a Raw recording config + channel name — used
    /// by both the build-time path (`recording_settings`) and the live `set_recording`
    /// path, which passes the settings read from the editor at click time (ADR-012).
    /// `None` when no destination is set.
    fn settings_from(
        &self,
        raw: &crate::config::RawRecordingConfig,
        channel_name: &str,
    ) -> Option<RawRecordingSettings> {
        raw.destination
            .clone()
            .map(|destination| RawRecordingSettings {
                destination,
                channel_name: channel_name.to_string(),
                // `Refuse` is meaningless with rotation: each period is a *new* file, and
                // re-opening the current period's file on a restart must append, not fail.
                // Coerce it here — the single funnel for both the live and auto-begin
                // paths — so a UI that left the policy at Refuse can't cause a
                // spurious "file already exists" fault (§59, `effective_overwrite`).
                overwrite: crate::record::effective_overwrite(
                    raw.overwrite_policy,
                    raw.file_rotation,
                ),
                file_rotation: raw.file_rotation,
                queue_budget: self.caps.recording_queue_budget,
                size_cap: raw.size_cap(),
                extra: RawExtra {
                    timestamps: raw.timestamp_enabled,
                },
            })
    }
}

/// What application exit could not finish (§113).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ShutdownOutcome {
    /// The Channels, by name, whose stop did not finish within the grace
    /// period: the end of their recordings may be missing.
    pub incomplete: Vec<String>,
}

impl ShutdownOutcome {
    /// Whether every Channel finished stopping.
    pub fn is_complete(&self) -> bool {
        self.incomplete.is_empty()
    }
}

/// How long dropping an async runtime may wait for its tasks (§113). A file
/// operation stuck in the blocking pool cannot be cancelled, so after
/// [`Listener::shutdown`] the runtime is shut down with this limit rather than
/// left to wait for it, which would keep the process alive.
pub const RUNTIME_SHUTDOWN_LIMIT: Duration = Duration::from_secs(2);

/// What a drain that finished hands back.
#[derive(Debug)]
struct Drained {
    /// The final snapshot; `None` when there was no pipeline to take one
    /// from (a start-time fault, or a pipeline task that panicked).
    snapshot: Option<ChannelSnapshot>,
    /// The pipeline confirmed its close. `false` when its own close gave up at
    /// the stop grace ([`ChannelPipeline::finalization_abandoned`]) or when a
    /// pipeline existed and its task panicked, so no close was confirmed.
    /// `true` when there was no pipeline: nothing was ever recorded.
    finalized: bool,
    /// The incomplete finalization is already in `snapshot`'s diagnostics, so
    /// landing the drain does not log it again. `false` for a panic, which
    /// logged nothing.
    diagnosed: bool,
}

impl Default for Drained {
    /// A Channel with no pipeline to close, as after a start-time fault.
    fn default() -> Self {
        Self {
            snapshot: None,
            finalized: true,
            diagnosed: true,
        }
    }
}

impl Drained {
    /// A pipeline existed and its task, or the drain around it, panicked
    /// before confirming a close.
    fn pipeline_panicked() -> Self {
        Self {
            snapshot: None,
            finalized: false,
            diagnosed: false,
        }
    }
}

/// The renderer a Channel's `.disp` records with (§54): its stored display
/// view (kept current by `set_view_config`).
fn display_renderer(config: &ChannelConfig) -> DisplayView {
    build_display_view(&config.display.view)
}

/// Phase 2 of [`Listener::stop`]: drain a Channel's handle to a stop and return
/// one **final snapshot** taken from the returned pipeline *after* it finalized
/// (so its last diagnostics — "Channel stopped", "Raw recording stopped" — are
/// included). Owns the handle (no `&mut Listener`), so a caller can wrap *this*
/// in a timeout and, if it fires, still run `Listener::finish_stop` — the
/// cleanup never depends on the drain completing. No snapshot for a
/// start-time fault (no pipeline), or when the pipeline task panicked.
async fn drain_handle(handle: Option<MonitoredChannel>) -> Drained {
    let Some(handle) = handle else {
        return Drained::default();
    };
    match handle.stop().await {
        Some(mut pipeline) => Drained {
            snapshot: Some(pipeline.snapshot()),
            finalized: !pipeline.finalization_abandoned(),
            diagnosed: true,
        },
        None => Drained::pipeline_panicked(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A valid address no local interface holds (TEST-NET-1, RFC 5737): the
    /// channel passes its check, and binding it fails at start.
    const UNBINDABLE: &str = "192.0.2.1";

    /// A test config that passes the channel check, as the runtime requires.
    fn checked(config: ChannelConfig) -> CheckedChannel {
        check_channel(config, &DefaultConfig::default()).expect("test config passes the check")
    }
    use crate::config::{schema::InterfaceConfig, templates};
    use crate::record::FileRotationPolicy;
    use crate::runtime::CapacityRequest;

    fn udp_channel() -> ChannelConfig {
        // Template binds 0.0.0.0:0 (ephemeral) — binds cleanly in tests.
        templates::udp_template()
    }

    /// Add a Channel that receives one chunk, which its Raw recorder never
    /// finishes writing, then faults: its pipeline enters `finish` with a
    /// close stuck as on a drive that stopped answering.
    async fn fault_with_a_stuck_close(listener: &mut Listener) -> ChannelId {
        use crate::core::ChunkTime;
        use crate::record::{start_raw_recording, RawRecorder, DEFAULT_QUEUE_BUDGET};
        use crate::transport::{ReceivedData, TransportJoinHandle, TransportOutcome};

        struct StuckRecorder;
        #[async_trait::async_trait]
        impl RawRecorder for StuckRecorder {
            async fn write_chunk(
                &mut self,
                _chunk: &ReceivedData,
            ) -> Result<(), crate::core::RecordError> {
                std::future::pending().await
            }
            async fn flush(&mut self) -> Result<(), crate::core::RecordError> {
                Ok(())
            }
            async fn finalize(&mut self) -> Result<(), crate::core::RecordError> {
                std::future::pending().await
            }
        }

        // Sends one chunk (which the recorder never finishes writing), then faults.
        struct FaultAfterOne(ChannelId);
        impl DataTransportRunner for FaultAfterOne {
            fn run(
                self,
                out: mpsc::Sender<ReceivedData>,
                _cancel: tokio_util::sync::CancellationToken,
            ) -> TransportJoinHandle {
                TransportJoinHandle::Task(tokio::spawn(async move {
                    let _ = out
                        .send(ReceivedData {
                            channel_id: self.0,
                            payload: b"x".to_vec(),
                            received_at: ChunkTime::now(),
                        })
                        .await;
                    TransportOutcome::Faulted("drive unplugged".to_string())
                }))
            }
        }

        let id = listener.add_channel(checked(udp_channel()));
        let faulted = listener.channels[&id].faulted.clone();
        let (notice_tx, notice_rx) = mpsc::channel(TRANSPORT_NOTICES);
        let handle = spawn_monitored_channel(
            id,
            FaultAfterOne(id),
            Some(start_raw_recording(StuckRecorder, DEFAULT_QUEUE_BUDGET)),
            None,
            MatchSetup::none(),
            PipelineCapacities::default(),
            crate::record::physical::test_run(),
            listener.events_tx.clone(),
            faulted.clone(),
            None,
            (notice_tx, notice_rx),
        );
        {
            // Running, as a real start leaves it, until the monitor sees the fault.
            let channel = listener.channels.get_mut(&id).unwrap();
            channel.handle = Some(handle);
            channel.phase = Phase::Running { op: 0 };
        }
        while !faulted.load(Ordering::Relaxed) {
            tokio::task::yield_now().await;
        }
        // Let the pipeline leave its loop and enter `finish`.
        tokio::time::sleep(Duration::from_millis(100)).await;
        id
    }

    /// §94, ADR-006: a Channel whose transport faults by itself (a serial
    /// port unplugged) keeps telling why until it is stopped. Its pipeline
    /// records the cause and finalizes, then still answers status, so a
    /// snapshot taken after it ended — what Linemon and the Channel view
    /// read — carries the cause, and Stop still ends it at once.
    #[tokio::test]
    async fn a_faulted_channel_still_says_why_after_its_pipeline_has_finished() {
        use crate::core::ChunkTime;
        use crate::transport::{ReceivedData, TransportJoinHandle, TransportOutcome};

        struct FaultAfterOne(ChannelId);
        impl DataTransportRunner for FaultAfterOne {
            fn run(
                self,
                out: mpsc::Sender<ReceivedData>,
                _cancel: tokio_util::sync::CancellationToken,
            ) -> TransportJoinHandle {
                TransportJoinHandle::Task(tokio::spawn(async move {
                    let _ = out
                        .send(ReceivedData {
                            channel_id: self.0,
                            payload: b"x".to_vec(),
                            received_at: ChunkTime::now(),
                        })
                        .await;
                    TransportOutcome::Faulted("the device was removed".to_string())
                }))
            }
        }

        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        let faulted = listener.channels[&id].faulted.clone();
        let (notice_tx, notice_rx) = mpsc::channel(TRANSPORT_NOTICES);
        let handle = spawn_monitored_channel(
            id,
            FaultAfterOne(id),
            None,
            None,
            MatchSetup::none(),
            PipelineCapacities::default(),
            crate::record::physical::test_run(),
            listener.events_tx.clone(),
            faulted.clone(),
            None,
            (notice_tx, notice_rx),
        );
        {
            // Running, as a real start leaves it, until the monitor sees the fault.
            let channel = listener.channels.get_mut(&id).unwrap();
            channel.handle = Some(handle);
            channel.phase = Phase::Running { op: 0 };
        }
        while !faulted.load(Ordering::Relaxed) {
            tokio::task::yield_now().await;
        }
        // Long enough for the pipeline to record the cause, finalize and
        // leave its loop.
        tokio::time::sleep(Duration::from_millis(200)).await;

        let snap = listener.snapshot(id).await.expect("a known channel");
        assert_eq!(snap.state, ChannelState::Faulted);
        assert!(
            snap.diagnostics
                .errors
                .iter()
                .any(|d| d.message.contains("the device was removed")),
            "the fault's cause is in the snapshot: {:?}",
            snap.diagnostics.errors
        );

        tokio::time::timeout(Duration::from_secs(2), listener.stop(id))
            .await
            .expect("Stop ends a faulted channel's pipeline at once")
            .expect("a faulted channel can be stopped");
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));
    }

    #[tokio::test]
    async fn status_does_not_wait_on_a_faulted_channel_whose_close_is_stuck() {
        // A faulted Channel keeps its handle until the user stops it. Its
        // pipeline then sits in `finish`, closing a recording on a drive that
        // stopped answering; status must still serve (retained) and the
        // pipeline task must still end within the stop grace.
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = fault_with_a_stuck_close(&mut listener).await;

        for _ in 0..2 {
            let snap = tokio::time::timeout(Duration::from_secs(2), listener.snapshot(id))
                .await
                .expect("snapshot waited on the stuck pipeline")
                .expect("a known channel always has a snapshot");
            assert_eq!(snap.state, ChannelState::Faulted);
        }
        tokio::time::timeout(Duration::from_secs(2), listener.channel_stats(id))
            .await
            .expect("stats waited on the stuck pipeline");
        tokio::time::timeout(Duration::from_secs(2), listener.stream_delta(id, 0))
            .await
            .expect("stream_delta waited on the stuck pipeline");

        // `finish` gives up at the stop grace and says so, as a user Stop does.
        let handle = listener
            .channels
            .get_mut(&id)
            .unwrap()
            .handle
            .take()
            .unwrap();
        let mut pipeline =
            tokio::time::timeout(Listener::STOP_GRACE + Duration::from_secs(2), handle.stop())
                .await
                .expect("the stuck close kept the pipeline task alive")
                .expect("pipeline returns");
        assert!(
            pipeline
                .snapshot()
                .diagnostics
                .errors
                .iter()
                .any(|d| d.message.contains("finalization incomplete")),
            "the abandoned close is reported"
        );
    }

    #[tokio::test]
    async fn a_faulted_channel_whose_own_close_gave_up_makes_shutdown_incomplete() {
        // The pipeline gives up closing at the stop grace and its task ends,
        // so the shutdown drain itself finishes at once. The recording's end
        // is still missing, and the CLI's exit code 4 depends on this outcome.
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = fault_with_a_stuck_close(&mut listener).await;
        let name = listener.channels[&id].config.name.as_str().to_owned();
        tokio::time::sleep(Listener::STOP_GRACE + Duration::from_millis(500)).await;

        let outcome = tokio::time::timeout(Duration::from_secs(1), listener.shutdown())
            .await
            .expect("the pipeline task had already ended");
        assert_eq!(outcome.incomplete, vec![name]);
        assert_eq!(
            listener.channels[&id].phase.projection(),
            ChannelState::Stopped
        );
        let reported = listener.channels[&id]
            .retained_diagnostics
            .iter()
            .filter(|d| d.message.contains("finalization incomplete"))
            .count();
        assert_eq!(
            reported, 1,
            "said once, by the pipeline, not again at shutdown"
        );
    }

    /// A faulted Channel being stopped reads Stopping, and a second Stop is
    /// refused: it would replace the first Stop's outcome with a drain of
    /// nothing and land clean while the first close is still stuck.
    #[tokio::test]
    async fn a_faulted_channel_being_stopped_reads_stopping_and_refuses_a_second_stop() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = fault_with_a_stuck_close(&mut listener).await;
        assert_eq!(listener.state(id), Some(ChannelState::Faulted));
        let first = listener.begin_stop(id).unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Stopping));
        assert!(matches!(
            listener.begin_stop(id),
            Err(OrchestratorError::IllegalTransition { .. })
        ));
        let drained = first.drain().await;
        assert!(
            listener.finish_stop(drained).is_some(),
            "the first Stop's stuck close is reported"
        );
    }

    /// Shutdown waits, within its deadline, for a Stop already under way when
    /// it began, and reports how that Stop ended: here, incomplete.
    #[tokio::test]
    async fn shutdown_waits_for_a_stop_already_under_way() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = fault_with_a_stuck_close(&mut listener).await;
        let name = listener.channels[&id].config.name.as_str().to_owned();
        let ticket = listener.begin_stop(id).unwrap();

        let outcome = listener.shutdown().await;
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));
        assert_eq!(outcome.incomplete, vec![name]);
        drop(ticket);
    }

    /// A Stop whose recording close gave up is reported incomplete, and the
    /// Channel can still be started again: the recorder's own destination
    /// lock, not a lifecycle lockout, keeps a new run off a file an old
    /// writer may still hold.
    #[tokio::test]
    async fn an_incomplete_stop_does_not_lock_the_channel_out() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = fault_with_a_stuck_close(&mut listener).await;
        tokio::time::sleep(Listener::STOP_GRACE + Duration::from_millis(500)).await;
        assert!(listener.stop(id).await.is_ok());
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));

        listener.commit_config(id, checked(udp_channel())).unwrap();
        listener.start(id).await.unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Running));
        listener.stop(id).await.unwrap();
    }

    /// A reconnect that could not finish draining the faulted run counts as
    /// an incomplete stop at shutdown, as a user Stop that timed out does:
    /// that recording's end may be missing however well the reconnect went.
    #[tokio::test]
    async fn an_incomplete_reconnect_drain_reaches_the_shutdown_outcome() {
        let mut listener = Listener::with_default_capacities();
        let id = listener.add_channel(checked(udp_channel()));
        let name = listener.channels[&id].config.name.as_str().to_owned();
        let instance = listener.channels[&id].instance;
        lock_recover(&listener.settlements).push(Settlement {
            id,
            instance,
            run: Some(ActiveRun::begin()),
            drained: None,
        });
        listener.settle();

        let outcome = listener.shutdown().await;
        assert_eq!(outcome.incomplete, vec![name]);
    }

    /// A Start with no async runtime to run its open on is refused before it
    /// changes anything: no state, no claim, no counted work.
    #[test]
    fn a_start_without_a_runtime_changes_nothing() {
        let mut listener = Listener::with_default_capacities();
        let id = listener.add_channel(checked(udp_channel()));
        assert!(matches!(
            listener.begin_start(id),
            Err(OrchestratorError::NoRuntime)
        ));
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));
        assert_eq!(listener.blocked_work(), 0);
    }

    /// Put a Channel in Faulted with no run, as a start fault leaves it.
    fn faulted_without_a_run(listener: &mut Listener, id: ChannelId) {
        listener.channels.get_mut(&id).unwrap().phase = Phase::Faulted { lingering: None };
    }

    #[tokio::test]
    async fn p1b_withdrawal_prevents_physical_dispatch() {
        for stop in [false, true] {
            let mut listener = Listener::with_default_capacities();
            let hold = listener.hold_opens_for_test();
            let id = listener.add_channel(checked(udp_channel()));
            listener.set_reconnect_policy(id, crate::config::ReconnectPolicy { enabled: true });
            faulted_without_a_run(&mut listener, id);
            let ticket = listener.begin_reconnect(id).unwrap();
            tokio::task::yield_now().await;
            let stopping = if stop {
                Some(listener.begin_stop(id).unwrap())
            } else {
                listener
                    .set_reconnect_policy(id, crate::config::ReconnectPolicy { enabled: false });
                listener.set_reconnect_policy(id, crate::config::ReconnectPolicy { enabled: true });
                None
            };
            hold.add_permits(1);
            assert!(listener.finish_start(ticket.open().await).is_err());
            if let Some(s) = stopping {
                assert_eq!(listener.finish_stop(s.drain().await), None);
            } else {
                listener.stop(id).await.unwrap();
            }
            assert_eq!(listener.dispatches.load(Ordering::Relaxed), 0);
            hold.add_permits(1);
            listener.start(id).await.unwrap();
            assert_eq!(listener.dispatches.load(Ordering::Relaxed), 1);
            listener.stop(id).await.unwrap();
        }
    }

    /// Turning reconnect off withdraws a reconnect open for good: turning it
    /// back on cannot let that open land. (Ported from A.)
    #[tokio::test]
    async fn disabling_reconnect_withdraws_an_admitted_open() {
        use crate::config::ReconnectPolicy;
        let mut listener = Listener::with_default_capacities();
        let mut events = listener.take_events().unwrap();
        let id = listener.add_channel(checked(udp_channel()));
        listener.set_reconnect_policy(id, ReconnectPolicy { enabled: true });
        faulted_without_a_run(&mut listener, id);
        let opened = listener.begin_reconnect(id).unwrap().open().await;
        listener.set_reconnect_policy(id, ReconnectPolicy { enabled: false });
        listener.set_reconnect_policy(id, ReconnectPolicy { enabled: true });
        assert!(listener.finish_start(opened).is_err());
        assert_eq!(listener.state(id), Some(ChannelState::Faulted));
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event, RuntimeEvent::ChannelStarted(_)));
        }
        listener.stop(id).await.unwrap();
        listener.start(id).await.unwrap();
        listener.stop(id).await.unwrap();
    }

    /// A revoked reconnect's output that is still held keeps the Channel and
    /// its port, and a Stop meanwhile is incomplete. (Ported from A.)
    #[tokio::test(start_paused = true)]
    async fn revoked_reconnect_output_remains_a_stop_obligation() {
        use crate::config::ReconnectPolicy;
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        faulted_without_a_run(&mut listener, id);
        let opened = listener.begin_reconnect(id).unwrap().open().await;
        listener.set_reconnect_policy(id, ReconnectPolicy { enabled: false });
        listener.stop(id).await.unwrap();
        assert!(!listener.shutdown().await.is_complete());
        assert!(listener.begin_start(id).is_err());
        drop(opened);
        listener.start(id).await.unwrap();
        listener.stop(id).await.unwrap();
    }

    /// Reconnect policy never withdraws a manual Start. (Ported from A.)
    #[tokio::test]
    async fn reconnect_policy_does_not_withdraw_a_manual_start() {
        use crate::config::ReconnectPolicy;
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        let opened = listener.begin_start(id).unwrap().open().await;
        listener.set_reconnect_policy(id, ReconnectPolicy { enabled: false });
        listener.finish_start(opened).unwrap();
        listener.stop(id).await.unwrap();
    }

    /// A Stop's deadline is fixed when it is admitted: a caller that comes
    /// to wait late gets only what is left of it. (Ported from A.)
    #[tokio::test(start_paused = true)]
    async fn a_late_waiter_gets_only_what_is_left_of_the_stop_deadline() {
        let mut listener = Listener::with_default_capacities();
        let gate = listener.hold_opens_for_test();
        let id = listener.add_channel(checked(udp_channel()));
        let opening = listener.begin_start(id).unwrap();
        let ticket = listener.begin_stop(id).unwrap();
        tokio::time::advance(Duration::from_secs(2)).await;

        let resumed = tokio::time::Instant::now();
        let drained = ticket.drain().await;
        assert!(resumed.elapsed() <= Duration::from_secs(1));
        assert!(listener.finish_stop(drained).is_some());
        gate.add_permits(1);
        drop(opening);
    }

    /// A Running Channel that answers once (three bytes), then faults into a
    /// stuck recording close, so its pipeline no longer reads requests.
    async fn stalled_after_one_answer() -> (Listener, ChannelId) {
        use crate::core::ChunkTime;
        use crate::record::{start_raw_recording, RawRecorder, DEFAULT_QUEUE_BUDGET};
        use crate::transport::{ReceivedData, TransportJoinHandle, TransportOutcome};

        struct StuckRecorder;
        #[async_trait::async_trait]
        impl RawRecorder for StuckRecorder {
            async fn write_chunk(
                &mut self,
                _chunk: &ReceivedData,
            ) -> Result<(), crate::core::RecordError> {
                std::future::pending().await
            }
            async fn flush(&mut self) -> Result<(), crate::core::RecordError> {
                Ok(())
            }
            async fn finalize(&mut self) -> Result<(), crate::core::RecordError> {
                std::future::pending().await
            }
        }

        // Sends one chunk, then faults when told to (which sends the pipeline
        // into its stuck `finish`).
        struct FaultOnCue(ChannelId, tokio::sync::oneshot::Receiver<()>);
        impl DataTransportRunner for FaultOnCue {
            fn run(
                self,
                out: mpsc::Sender<ReceivedData>,
                _cancel: tokio_util::sync::CancellationToken,
            ) -> TransportJoinHandle {
                TransportJoinHandle::Task(tokio::spawn(async move {
                    let _ = out
                        .send(ReceivedData {
                            channel_id: self.0,
                            payload: b"abc".to_vec(),
                            received_at: ChunkTime::now(),
                        })
                        .await;
                    let _ = self.1.await;
                    TransportOutcome::Faulted("drive unplugged".to_string())
                }))
            }
        }

        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        let faulted = listener.channels[&id].faulted.clone();
        let (cue, cue_rx) = tokio::sync::oneshot::channel();
        let (notice_tx, notice_rx) = mpsc::channel(TRANSPORT_NOTICES);
        let handle = spawn_monitored_channel(
            id,
            FaultOnCue(id, cue_rx),
            Some(start_raw_recording(StuckRecorder, DEFAULT_QUEUE_BUDGET)),
            None,
            MatchSetup::none(),
            PipelineCapacities::default(),
            crate::record::physical::test_run(),
            listener.events_tx.clone(),
            faulted.clone(),
            None,
            (notice_tx, notice_rx),
        );
        {
            let channel = listener.channels.get_mut(&id).unwrap();
            channel.handle = Some(handle);
            channel.phase = Phase::Running { op: 0 };
        }

        let answered = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snap = listener.snapshot(id).await.unwrap();
                if snap.activity.total_bytes == 3 {
                    return snap;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the chunk never arrived");
        assert_eq!(answered.state, ChannelState::Running);
        assert_eq!(answered.provenance, Provenance::Fresh);
        let stats = listener.channel_stats(id).await.unwrap();
        assert_eq!(stats.activity.total_bytes, 3);
        assert_eq!(stats.provenance, Provenance::Fresh);

        let _ = cue.send(());
        while !faulted.load(Ordering::Relaxed) {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await; // now inside `finish`

        (listener, id)
    }

    #[tokio::test]
    async fn a_stalled_pipeline_serves_its_last_good_status_not_the_retained_one() {
        // The next status is that run's last answer (its byte total), not the
        // retained figures of an earlier run (zero here).
        let (listener, id) = stalled_after_one_answer().await;
        let stalled = listener.snapshot(id).await.unwrap();
        assert_eq!(stalled.state, ChannelState::Faulted, "state is restamped");
        assert_eq!(stalled.activity.total_bytes, 3, "last good, not retained");
        let stalled = listener.channel_stats(id).await.unwrap();
        assert_eq!(stalled.state, ChannelState::Faulted);
        assert_eq!(stalled.activity.total_bytes, 3);
        assert!(listener.stream_delta(id, 0).await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_recording_command_for_a_full_queue_gives_up_within_the_limit() {
        let (mut listener, id) = stalled_after_one_answer().await;
        listener
            .channels
            .get_mut(&id)
            .and_then(|channel| channel.handle.as_mut())
            .expect("the Channel has a handle")
            .fill_requests_for_test();

        let asked = tokio::time::Instant::now();
        let raw = crate::config::RawRecordingConfig::default();
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            listener.set_recording(id, true, raw),
        )
        .await
        .expect("the command waited on a queue nobody reads");
        assert!(
            matches!(outcome, Err(OrchestratorError::NotTakenInTime(_))),
            "{outcome:?}"
        );
        assert!(asked.elapsed() <= super::super::channel::COMMAND_HANDOFF_WAIT);

        let display = crate::config::DisplayRecordingConfig::default();
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            listener.set_display_recording(id, true, display),
        )
        .await
        .expect("the command waited on a queue nobody reads");
        assert!(matches!(outcome, Err(OrchestratorError::NotTakenInTime(_))));

        // The orchestrator is free afterwards: a status request is still answered.
        let snapshot = listener.snapshot(id).await.unwrap();
        assert!(matches!(snapshot.provenance, Provenance::Cached { .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn a_line_command_for_a_serial_reader_with_a_full_inbox_gives_up_within_the_limit() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        // An inbox of one that nothing reads, already holding a command.
        let (commands, _unread) = mpsc::channel(1);
        commands
            .try_send(SerialControlCommand::SetDtr(true))
            .unwrap();
        listener.channels.get_mut(&id).unwrap().serial_control = Some(SerialControl {
            commands,
            state: Arc::new(Mutex::new(Default::default())),
        });

        let asked = tokio::time::Instant::now();
        let outcome = tokio::time::timeout(Duration::from_secs(5), listener.set_rts(id, true))
            .await
            .expect("the command waited on an inbox nobody reads");
        assert!(matches!(outcome, Err(OrchestratorError::NotTakenInTime(_))));
        assert!(asked.elapsed() <= super::super::channel::COMMAND_HANDOFF_WAIT);
        // The orchestrator is free afterwards.
        assert!(listener.snapshot(id).await.is_some());
    }

    #[tokio::test]
    async fn lc12_flow_control_owns_rts_and_disconnect_retires_pending_dtr() {
        let mut listener = Listener::with_default_capacities();
        let id = listener.add_channel(checked(udp_channel()));
        listener.start(id).await.unwrap();
        let mut serial = templates::serial_template();
        let InterfaceConfig::Serial(cfg) = &mut serial.interface else {
            unreachable!()
        };
        cfg.flow_control = crate::config::schema::FlowControl::RtsCts;
        let (commands, mut inbox) = mpsc::channel(2);
        let channel = listener.channels.get_mut(&id).unwrap();
        channel.config.interface = serial.interface;
        let old = Arc::new(Mutex::new(SerialControlLines::default()));
        channel.serial_control = Some(SerialControl {
            commands,
            state: old.clone(),
        });
        assert!(listener.set_rts(id, true).await.is_err());
        assert!(inbox.try_recv().is_err());
        listener.set_dtr(id, true).await.unwrap();
        let pending = listener.serial_control_lines(id).unwrap();
        assert!(!pending.dtr, "queued is not confirmed");
        assert_ne!(pending, SerialControlLines::default());
        drop(inbox);
        let cancelled = listener.serial_control_lines(id).unwrap();
        assert_ne!(cancelled, pending);
        assert!(!cancelled.dtr);
        let (commands, _new_inbox) = mpsc::channel(2);
        listener.channels.get_mut(&id).unwrap().serial_control = Some(SerialControl {
            commands,
            state: Arc::new(Mutex::new(Default::default())),
        });
        old.lock().unwrap().dtr = true;
        assert_eq!(
            listener.serial_control_lines(id),
            Some(SerialControlLines::default())
        );
        listener.stop(id).await.unwrap();
    }

    #[tokio::test]
    async fn a_faulted_channel_serves_no_control_lines() {
        // The reader that kept the lines current has ended, so its last
        // levels are no longer true. A display shown them would read them as
        // live; it must read the port as not open instead.
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        listener.start(id).await.unwrap();
        let (commands, _unread) = mpsc::channel(1);
        listener.channels.get_mut(&id).unwrap().serial_control = Some(SerialControl {
            commands,
            state: Arc::new(Mutex::new(SerialControlLines {
                cts: true,
                ..Default::default()
            })),
        });
        assert!(listener.serial_control_lines(id).is_some(), "running");

        listener
            .channels
            .get(&id)
            .unwrap()
            .faulted
            .store(true, Ordering::Relaxed);
        assert_eq!(listener.state(id), Some(ChannelState::Faulted));
        assert_eq!(listener.serial_control_lines(id), None, "faulted");
        let _ = listener.stop(id).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_pipeline_that_never_answered_this_run_serves_retained_figures() {
        let (listener, id) = stalled_after_one_answer().await;
        *lock_recover(&listener.channels[&id].last_good) = LastGood::default();

        let snapshot = listener.snapshot(id).await.unwrap();
        assert_eq!(snapshot.provenance, Provenance::Retained);
        assert_eq!(snapshot.activity.total_bytes, 0, "an earlier run's figures");
        let stats = listener.channel_stats(id).await.unwrap();
        assert_eq!(stats.provenance, Provenance::Retained);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cached_status_says_so_and_its_age_grows_with_time() {
        let (mut listener, id) = stalled_after_one_answer().await;
        // The stuck close is given up at the stop grace, after which the
        // pipeline answers again with its final status. A request queue that
        // nothing reads keeps it silent for the whole test.
        listener
            .channels
            .get_mut(&id)
            .and_then(|channel| channel.handle.as_mut())
            .expect("the Channel has a handle")
            .fill_requests_for_test();

        let first = listener.snapshot(id).await.unwrap();
        let Provenance::Cached { age: first_age } = first.provenance else {
            panic!("expected cached, got {:?}", first.provenance);
        };
        assert!(first_age > Duration::ZERO, "the answer is not new");

        tokio::time::sleep(Duration::from_secs(12)).await;
        let later = listener.snapshot(id).await.unwrap();
        let Provenance::Cached { age: later_age } = later.provenance else {
            panic!("expected cached, got {:?}", later.provenance);
        };
        assert!(later_age >= first_age + Duration::from_secs(12));
        assert_eq!(later.activity.total_bytes, 3, "the figures are kept");

        let stats = listener.channel_stats(id).await.unwrap();
        let Provenance::Cached { age } = stats.provenance else {
            panic!("expected cached, got {:?}", stats.provenance);
        };
        assert!(age >= Duration::from_secs(12));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_drains_every_channel_at_once_and_abandons_a_stuck_one() {
        // §113: each Channel shuts down independently, under one deadline,
        // and work that cannot finish is abandoned instead of holding up exit.
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let quick = listener.add_channel(checked(udp_channel()));
        listener.start(quick).await.unwrap();
        let _hold = listener.hold_opens_for_test();
        let stuck = listener.add_channel(checked(udp_channel()));
        let _ticket = listener.begin_start(stuck).unwrap();

        let started = tokio::time::Instant::now();
        let outcome = listener.shutdown().await;
        assert_eq!(outcome.incomplete, vec![listener.channel_name(stuck)]);
        assert_eq!(
            started.elapsed(),
            Listener::STOP_GRACE,
            "one deadline for all"
        );
        assert_eq!(listener.state(quick), Some(ChannelState::Stopped));
        assert_eq!(listener.state(stuck), Some(ChannelState::Stopped));
    }

    #[tokio::test]
    async fn the_counts_served_are_the_entries_since_the_channel_last_started() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        listener.start(id).await.unwrap();
        listener.stop(id).await.unwrap();
        let first = listener.channel_stats(id).await.unwrap();
        assert!(
            first.event_count > 0,
            "a run writes at least its start and stop"
        );
        let snap = listener.snapshot(id).await.unwrap();
        assert_eq!(snap.diagnostic_counts.events, first.event_count);

        // A start-time note that never reached a pipeline counts too.
        listener.note_finalization_incomplete(id);
        let noted = listener.channel_stats(id).await.unwrap();
        assert_eq!(
            noted.warning_count + noted.error_count,
            first.warning_count + first.error_count + 1
        );

        // The next start keeps the log but counts from zero again.
        listener.start(id).await.unwrap();
        listener.stop(id).await.unwrap();
        let second = listener.channel_stats(id).await.unwrap();
        let kept = listener
            .snapshot(id)
            .await
            .unwrap()
            .diagnostics
            .events
            .len();
        assert_eq!(second.event_count, first.event_count);
        assert!(kept > second.event_count, "the log still holds both runs");
    }

    #[test]
    fn an_incomplete_finalization_is_logged_naming_the_channel() {
        let mut listener = Listener::with_default_capacities();
        let mut config = udp_channel();
        config.name = crate::core::ChannelName::new("GPS");
        let id = listener.add_channel(checked(config));
        assert_eq!(listener.note_finalization_incomplete(id), "GPS");
        let retained = &listener.channels[&id].retained_diagnostics;
        assert!(
            retained.iter().any(|d| d.message.starts_with(
                "finalization incomplete on channel GPS: its stop did not finish within 3 s"
            )),
            "{retained:?}"
        );
    }

    #[test]
    fn rotation_coerces_a_refuse_policy_to_append_in_the_recording_settings() {
        // Refuse is meaningless with rotation (each period is a fresh file; a restart
        // re-opens the current period and must append). `settings_from` coerces it so a
        // UI leaving the default Refuse can't cause a spurious "file exists" fault (§59).
        use crate::config::schema::RawRecordingConfig;
        use crate::record::OverwritePolicy;
        let listener = Listener::with_default_capacities();
        let raw = RawRecordingConfig {
            enabled: true,
            destination: Some(std::path::PathBuf::from("C:/tmp/rec")),
            timestamp_enabled: false,
            overwrite_policy: OverwritePolicy::Refuse,
            file_rotation: FileRotationPolicy::Hourly,
            size_cap: None,
        };
        let settings = listener.settings_from(&raw, "GPS").unwrap();
        assert_eq!(settings.overwrite, OverwritePolicy::AppendIfExists);

        // Without rotation, Refuse is preserved (it is a meaningful single-file policy).
        let no_rot = RawRecordingConfig {
            file_rotation: FileRotationPolicy::None,
            ..raw
        };
        assert_eq!(
            listener.settings_from(&no_rot, "GPS").unwrap().overwrite,
            OverwritePolicy::Refuse
        );
    }

    /// The timestamp sidecar reaches the recorder from config (§57). The writer
    /// was always there; until the GUI grew a control, nothing ever set the flag,
    /// so this pins the path the control drives.
    #[test]
    fn the_timestamp_sidecar_flag_reaches_the_recording_settings() {
        use crate::config::schema::RawRecordingConfig;
        use crate::record::OverwritePolicy;
        let listener = Listener::with_default_capacities();
        let off = RawRecordingConfig {
            enabled: true,
            destination: Some(std::path::PathBuf::from("C:/tmp/rec.raw")),
            timestamp_enabled: false,
            overwrite_policy: OverwritePolicy::Overwrite,
            file_rotation: FileRotationPolicy::None,
            size_cap: None,
        };
        assert!(
            !listener
                .settings_from(&off, "GPS")
                .unwrap()
                .extra
                .timestamps
        );

        let on = RawRecordingConfig {
            timestamp_enabled: true,
            ..off
        };
        assert!(listener.settings_from(&on, "GPS").unwrap().extra.timestamps);
    }

    #[test]
    fn unset_diagnostic_limits_fall_back_to_the_bounded_default() {
        // §88/§124: a channel config with no explicit event/warning/error limits
        // (the template default) still gets bounded diagnostic retention — the
        // base-caps default, not the ~1 M backstop. An explicit limit wins.
        let listener = Listener::with_default_capacities();
        let caps = listener.channel_caps(&udp_channel()).unwrap();
        let defaults = PipelineCapacities::default();
        assert_eq!(caps.event_retention, defaults.event_retention);
        assert_eq!(caps.warning_retention, defaults.warning_retention);
        assert_eq!(caps.error_retention, defaults.error_retention);

        let mut config = udp_channel();
        config.retention.warning_limit = Some(7);
        assert_eq!(listener.channel_caps(&config).unwrap().warning_retention, 7);
    }

    /// ADR-048: the runtime refuses what validation refuses, so a Channel
    /// built without a profile cannot run past a limit either.
    #[tokio::test]
    async fn a_channel_past_a_limit_never_reaches_the_runtime() {
        let mut config = udp_channel();
        config.retention.byte_limit = Some(crate::config::limits::MAX_SCROLLBACK_BYTES + 1);
        let errors = check_channel(config, &DefaultConfig::default()).unwrap_err();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                crate::config::ChannelConfigError::Limit(
                    crate::config::LimitError::Scrollback { .. }
                )
            )),
            "{errors:?}"
        );
    }

    #[tokio::test]
    async fn a_live_edit_that_fails_the_check_changes_nothing() {
        let mut listener = Listener::with_default_capacities();
        let id = listener.add_channel(checked(udp_channel()));
        let before = listener.config(id).unwrap().clone();
        let mut retention = before.retention.clone();
        retention.byte_limit = Some(crate::config::limits::MAX_SCROLLBACK_BYTES + 1);
        let err = listener
            .set_view_config(id, before.display.clone(), retention)
            .unwrap_err();
        assert!(matches!(err, OrchestratorError::Invalid(_)), "{err}");
        assert_eq!(listener.config(id), Some(&before));
    }

    #[test]
    fn capacities_are_held_to_their_limits() {
        assert_eq!(
            PipelineCapacities::new(CapacityRequest::default()),
            Ok(PipelineCapacities::default()),
            "the defaults are within the limits"
        );
        for request in [
            CapacityRequest {
                ingest: 0,
                ..CapacityRequest::default()
            },
            CapacityRequest {
                ingest: crate::config::limits::MAX_INGEST_CHUNKS + 1,
                ..CapacityRequest::default()
            },
            CapacityRequest {
                recording_queue_budget: crate::config::limits::MAX_RECORDING_QUEUE_BYTES + 1,
                ..CapacityRequest::default()
            },
            CapacityRequest {
                events: 0,
                ..CapacityRequest::default()
            },
            CapacityRequest {
                error_retention: crate::config::limits::MAX_DIAGNOSTICS_PER_SEVERITY + 1,
                ..CapacityRequest::default()
            },
        ] {
            assert!(PipelineCapacities::new(request).is_err(), "{request:?}");
        }
    }

    #[tokio::test]
    async fn remove_channel_drops_it_from_the_registry() {
        let mut listener = Listener::with_default_capacities();
        let id = listener.add_channel(checked(udp_channel()));
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));

        listener.remove_channel(id).await.unwrap();
        assert_eq!(listener.state(id), None, "the channel is gone");
        // Removing it again is an error (it's unknown now).
        assert!(listener.remove_channel(id).await.is_err());
    }

    #[tokio::test]
    async fn diagnostics_are_retained_across_a_stop_start_cycle() {
        // §88 (within session): a restarted channel keeps the previous run's diagnostics
        // log instead of starting blank. After start→stop→start, the new pipeline's
        // snapshot carries the prior run's "Channel stopped" alongside a fresh
        // "Channel started".
        let mut listener = Listener::with_default_capacities();
        let id = listener.add_channel(checked(udp_channel()));

        listener.start(id).await.unwrap();
        listener.stop(id).await.unwrap();
        listener.start(id).await.unwrap();

        let snap = listener
            .snapshot(id)
            .await
            .expect("a running channel snapshots");
        let events: Vec<&str> = snap
            .diagnostics
            .events
            .iter()
            .map(|d| d.message.as_str())
            .collect();
        assert!(
            events.contains(&"Channel stopped"),
            "the prior run's diagnostics are retained: {events:?}"
        );
        assert!(
            events.contains(&"Channel started"),
            "the new run records its own start: {events:?}"
        );

        listener.stop(id).await.unwrap();
    }

    #[tokio::test]
    async fn display_recording_setup_failure_records_a_diagnostic_not_a_silent_warning() {
        // A Display recording enabled with no destination can't start. Like raw recording,
        // it must record a concrete ERROR diagnostic (not a reason-less WarningRaised) and
        // not fault the channel — reception continues.
        use crate::config::schema::DisplayRecordingConfig;
        let mut config = udp_channel();
        config.display_recording = DisplayRecordingConfig {
            enabled: true,
            destination: None, // no destination → setup fails
            ..Default::default()
        };

        let mut listener = Listener::with_default_capacities();
        let id = listener.add_channel(checked(config));
        listener.start(id).await.unwrap();
        assert_eq!(
            listener.state(id),
            Some(ChannelState::Running),
            "a display-recording setup failure does not fault the channel (§55)"
        );

        let snap = listener
            .snapshot(id)
            .await
            .expect("running channel snapshots");
        assert!(
            snap.diagnostics
                .errors
                .iter()
                .any(|e| e.message.contains("Display recording")),
            "the display-recording failure is a concrete diagnostic: {:?}",
            snap.diagnostics.errors
        );

        listener.stop(id).await.unwrap();
    }

    #[tokio::test]
    async fn a_start_fault_is_retained_as_an_error_diagnostic() {
        // A bind/start fault never runs a pipeline, so it isn't in any pipeline log; it's
        // retained as an ERROR diagnostic so it shows in the diagnostics list (served via
        // a minimal snapshot for the faulted channel) and survives the next restart.
        let mut listener = Listener::with_default_capacities();
        let mut config = udp_channel();
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.bind_address = UNBINDABLE.to_string();
        }
        let id = listener.add_channel(checked(config));

        assert!(listener.start(id).await.is_err());
        assert_eq!(listener.state(id), Some(ChannelState::Faulted));

        // The faulted channel serves a snapshot carrying the fault as an ERROR.
        let snap = listener
            .snapshot(id)
            .await
            .expect("a faulted channel serves its retained diagnostics");
        assert!(
            snap.diagnostics
                .errors
                .iter()
                .any(|e| e.message.starts_with("UDP_Channel:")),
            "the start fault is retained as a channel-named ERROR: {:?}",
            snap.diagnostics.errors
        );
    }

    #[tokio::test]
    async fn remove_running_channel_stops_then_drops_it() {
        let mut listener = Listener::with_default_capacities();
        let id = listener.add_channel(checked(udp_channel()));
        listener.start(id).await.unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Running));

        listener.remove_channel(id).await.unwrap();
        assert_eq!(listener.state(id), None);
    }

    #[tokio::test]
    async fn start_then_stop_drives_state_and_emits_events() {
        let mut listener = Listener::with_default_capacities();
        let mut events = listener.take_events().unwrap();
        let id = listener.add_channel(checked(udp_channel()));
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));

        listener.start(id).await.unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Running));
        assert_eq!(
            events.recv().await.unwrap(),
            RuntimeEvent::ChannelStarted(id)
        );

        listener.stop(id).await.unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));
        assert_eq!(
            events.recv().await.unwrap(),
            RuntimeEvent::ChannelStopped(id)
        );
    }

    #[tokio::test]
    async fn illegal_transitions_are_rejected() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));

        // Stop from Stopped is illegal.
        assert!(matches!(
            listener.stop(id).await,
            Err(OrchestratorError::IllegalTransition { .. })
        ));

        listener.start(id).await.unwrap();
        // Start from Running is illegal.
        assert!(matches!(
            listener.start(id).await,
            Err(OrchestratorError::IllegalTransition { .. })
        ));
        listener.stop(id).await.unwrap();
    }

    #[tokio::test]
    async fn bad_config_faults_then_can_be_reset() {
        let mut listener = Listener::with_default_capacities();
        let mut events = listener.take_events().unwrap();
        let mut config = udp_channel();
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.bind_address = UNBINDABLE.to_string();
        }
        let id = listener.add_channel(checked(config));

        assert!(listener.start(id).await.is_err());
        assert_eq!(listener.state(id), Some(ChannelState::Faulted));
        assert_eq!(
            events.recv().await.unwrap(),
            RuntimeEvent::ChannelFaulted(id)
        );

        // Start from Faulted is illegal — it must be reset first (§9).
        assert!(matches!(
            listener.start(id).await,
            Err(OrchestratorError::IllegalTransition { .. })
        ));
        // Stop returns a Faulted channel to Stopped (§8.5).
        listener.stop(id).await.unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));
    }

    #[tokio::test]
    async fn commit_and_start_recovers_a_faulted_channel_without_an_explicit_stop() {
        // A Faulted channel, fixed by committing a good config and starting in one
        // call — commit_and_start owns the Faulted→Stopped→Starting recovery, so the
        // caller never issues the intermediate Stop (the bug the GUI worked around).
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let mut bad = udp_channel();
        if let InterfaceConfig::Udp(udp) = &mut bad.interface {
            udp.bind_address = UNBINDABLE.to_string();
        }
        let id = listener.add_channel(checked(bad));
        assert!(listener.start(id).await.is_err());
        assert_eq!(listener.state(id), Some(ChannelState::Faulted));

        // A plain start from Faulted is still illegal directly...
        assert!(listener.start(id).await.is_err());
        // ...but commit_and_start with a good config recovers and comes up Running.
        listener
            .commit_and_start(id, Some(checked(udp_channel())), true)
            .await
            .unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Running));
    }

    #[tokio::test]
    async fn commit_and_start_restarts_a_running_channel_onto_the_new_config() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        listener.start(id).await.unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Running));

        // Commit a fresh (still-valid) config and restart in one call.
        listener
            .commit_and_start(id, Some(checked(udp_channel())), true)
            .await
            .unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Running));
    }

    #[tokio::test]
    async fn stop_if_live_is_a_noop_on_a_stopped_channel() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));

        // Stopped → no stop happened, and no IllegalTransition error to swallow.
        assert!(!listener.stop_if_live(id).await.unwrap());
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));

        listener.start(id).await.unwrap();
        // Running → it stops.
        assert!(listener.stop_if_live(id).await.unwrap());
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));
    }

    #[tokio::test]
    async fn shutdown_lands_channels_in_stopped_and_emits_the_stop() {
        // shutdown times out only the drain, never the cleanup: every live channel
        // ends Stopped with a ChannelStopped emitted (see the cancel-vs-drain split).
        let mut listener = Listener::with_default_capacities();
        let mut events = listener.take_events().unwrap();
        let id = listener.add_channel(checked(udp_channel()));
        listener.start(id).await.unwrap();
        assert_eq!(
            events.recv().await.unwrap(),
            RuntimeEvent::ChannelStarted(id)
        );

        listener.shutdown().await;
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));
        assert_eq!(
            events.recv().await.unwrap(),
            RuntimeEvent::ChannelStopped(id)
        );
    }

    #[tokio::test]
    async fn apply_pending_restarts_with_the_new_config() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        listener.start(id).await.unwrap();

        // Accept a renamed config; the running channel is unaffected until applied.
        let mut updated = udp_channel();
        updated.name = crate::core::ChannelName::new("renamed");
        listener.set_pending_config(id, checked(updated)).unwrap();
        assert!(listener.has_pending(id));
        assert_eq!(listener.config(id).unwrap().name.as_str(), "UDP_Channel");

        listener.apply_pending(id).await.unwrap();
        assert!(!listener.has_pending(id));
        assert_eq!(listener.config(id).unwrap().name.as_str(), "renamed");
        // Coordinated restart left it Running.
        assert_eq!(listener.state(id), Some(ChannelState::Running));

        listener.shutdown().await;
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));
    }

    /// A name change waits for a Stop, by rename or by a commit of whole
    /// settings, and a change of capitals only counts; the same name is not a
    /// change, so a commit of other settings still lands.
    #[tokio::test]
    async fn a_channel_is_renamed_only_while_stopped() {
        let name = |text: &str| crate::core::ChannelName::new(text);
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let mut gps = udp_channel();
        gps.name = name("GPS");
        let id = listener.add_channel(checked(gps));
        listener.start(id).await.unwrap();

        for wanted in ["Bridge", "gps"] {
            assert!(matches!(
                listener.rename(id, name(wanted)),
                Err(OrchestratorError::RenameUntilStopped(_))
            ));
            let mut renamed = listener.config(id).unwrap().clone();
            renamed.name = name(wanted);
            assert!(matches!(
                listener.commit_config(id, checked(renamed)),
                Err(OrchestratorError::RenameUntilStopped(_))
            ));
        }
        assert_eq!(listener.config(id).unwrap().name.as_str(), "GPS");
        assert_eq!(listener.state(id), Some(ChannelState::Running));
        let same = listener.config(id).unwrap().clone();
        listener.commit_config(id, checked(same)).unwrap();

        listener.stop(id).await.unwrap();
        listener.rename(id, name("Bridge")).unwrap();
        assert_eq!(listener.config(id).unwrap().name.as_str(), "Bridge");
        listener.shutdown().await;
    }

    /// LL-3: a name another Channel has is refused, capitals aside, by a
    /// rename and by a commit of whole settings, as a Start's commit once did
    /// not.
    #[tokio::test]
    async fn a_name_another_channel_has_is_refused() {
        let name = |text: &str| crate::core::ChannelName::new(text);
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let mut gps = udp_channel();
        gps.name = name("GPS");
        let gps = listener.add_channel(checked(gps));
        let mut other = udp_channel();
        other.name = name("Other");
        let other = listener.add_channel(checked(other));
        listener.start(gps).await.unwrap();

        assert!(matches!(
            listener.rename(other, name("gps")),
            Err(OrchestratorError::Invalid(_))
        ));
        assert_eq!(listener.config(other).unwrap().name.as_str(), "Other");

        let mut taking = listener.config(other).unwrap().clone();
        taking.name = name("gps");
        assert!(matches!(
            listener.commit_config(other, checked(taking)),
            Err(OrchestratorError::Invalid(_))
        ));
        assert_eq!(listener.config(other).unwrap().name.as_str(), "Other");
        // A channel's own name is never taken from itself.
        let own = listener.config(gps).unwrap().clone();
        listener.commit_config(gps, checked(own)).unwrap();

        listener.stop(gps).await.unwrap();
        listener.rename(gps, name("Bridge")).unwrap();
        listener.rename(other, name("GPS")).unwrap();
        listener.shutdown().await;
    }

    #[test]
    fn rename_also_updates_a_queued_pending_config() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));

        // A pending edit is queued (e.g. a port change the user has not applied).
        let mut pending = udp_channel();
        if let InterfaceConfig::Udp(udp) = &mut pending.interface {
            udp.port = 9100;
        }
        listener.set_pending_config(id, checked(pending)).unwrap();

        // Renaming updates the live config and the pending one, so applying the
        // pending edit later does not revert the new name.
        listener
            .rename(id, crate::core::ChannelName::new("Renamed"))
            .unwrap();
        assert_eq!(listener.config(id).unwrap().name.as_str(), "Renamed");
        assert_eq!(listener.pending(id).unwrap().name.as_str(), "Renamed");
    }

    #[tokio::test]
    async fn the_display_can_be_paused_only_while_running() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        // Stopped: there is no display to pause.
        assert!(matches!(
            listener.pause_display(id),
            Err(OrchestratorError::NoRunningDisplay(_))
        ));

        listener.start(id).await.unwrap();
        assert!(listener.pause_display(id).is_ok());
        assert_eq!(
            listener.snapshot(id).await.unwrap().display_paused,
            Some(true)
        );
        assert!(listener.resume_display(id).is_ok());
        assert_eq!(
            listener.snapshot(id).await.unwrap().display_paused,
            Some(false)
        );
        assert!(matches!(
            listener.pause_display(ChannelId::new()),
            Err(OrchestratorError::UnknownChannel(_))
        ));

        listener.stop(id).await.unwrap();
        // The pause handle is cleared on stop.
        assert!(matches!(
            listener.pause_display(id),
            Err(OrchestratorError::NoRunningDisplay(_))
        ));
    }

    #[tokio::test]
    async fn spontaneous_fault_reconciles_state_then_clears_on_stop() {
        // ADR-006: the detached fault monitor can't mutate the orchestrator, so it
        // trips the shared flag. We trip it directly here (the exact signal the
        // monitor leaves) and assert the orchestrator reconciles without a command.
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        listener.start(id).await.unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Running));

        listener.channels[&id]
            .faulted
            .store(true, Ordering::Relaxed);

        // state() reads Faulted even though the stored lifecycle state is Running.
        assert_eq!(listener.state(id), Some(ChannelState::Faulted));
        // Command validation uses the reconciled state: Start is now illegal (§9).
        assert!(matches!(
            listener.start(id).await,
            Err(OrchestratorError::IllegalTransition { .. })
        ));

        // Stop recovers Faulted → Stopped (§8.5) and clears the flag.
        listener.stop(id).await.unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));
    }

    #[tokio::test]
    async fn auto_reconnect_restarts_a_faulted_channel() {
        // §162: with reconnect enabled, a faulted channel is re-Started after the
        // backoff when reconnect_tick is driven.
        use crate::config::ReconnectPolicy;
        let mut listener = Listener::with_default_capacities();
        let mut events = listener.take_events().unwrap();
        listener.reconnect_backoff = crate::retry::Backoff {
            first: Duration::from_millis(1),
            max: Duration::from_millis(10),
        };
        let mut config = udp_channel();
        config.reconnect = ReconnectPolicy { enabled: true };
        let id = listener.add_channel(checked(config));
        listener.start(id).await.unwrap();

        // Simulate a spontaneous fault (trip the flag, ADR-006).
        listener.channels[&id]
            .faulted
            .store(true, Ordering::Relaxed);
        assert_eq!(listener.state(id), Some(ChannelState::Faulted));

        // First tick only arms the backoff timer; the channel is still faulted.
        listener.reconnect_tick().await;
        assert_eq!(listener.state(id), Some(ChannelState::Faulted));

        // After the backoff elapses, a tick reconnects it.
        tokio::time::sleep(Duration::from_millis(5)).await;
        listener.reconnect_tick().await;
        assert_eq!(listener.state(id), Some(ChannelState::Running));

        let mut reconnected = false;
        while let Ok(ev) = events.try_recv() {
            if matches!(ev, RuntimeEvent::ChannelReconnected(_)) {
                reconnected = true;
            }
        }
        assert!(reconnected, "expected a ChannelReconnected event");

        listener.stop(id).await.unwrap();
    }

    /// Report a reconnect's outcome as of the clock reading `landed`.
    fn landed(listener: &mut Listener, due: ReconnectAttempt, started: bool, at: Instant) {
        listener.finish_reconnect(due, started, at);
    }

    /// A Running UDP Channel with reconnect on, and a driver step that
    /// reconnects it at `at`: fault it, arm, wait out the backoff, stop, start.
    /// Returns the attempt number made. Time is supplied, so nothing waits.
    async fn drop_and_reconnect(
        listener: &mut Listener,
        id: ChannelId,
        fault_seen: Instant,
        due_at: Instant,
    ) -> u32 {
        listener
            .channels
            .get(&id)
            .unwrap()
            .faulted
            .store(true, Ordering::Relaxed);
        assert!(
            listener.reconnects_due(fault_seen, |_| false).is_empty(),
            "the first look only arms the backoff"
        );
        let due = listener
            .reconnects_due(due_at, |_| false)
            .pop()
            .expect("an attempt is due");
        let attempt = due.attempt;
        let _ = listener.stop(id).await;
        let started = listener.start(id).await.is_ok();
        listener.finish_reconnect(due, started, due_at);
        assert!(started);
        attempt
    }

    /// Reconnect on, at the pace in `crate::retry`: 1 s, doubling.
    fn reconnect_on() -> crate::config::ReconnectPolicy {
        crate::config::ReconnectPolicy { enabled: true }
    }

    #[tokio::test]
    async fn a_fault_soon_after_a_reconnect_continues_the_count_and_backoff() {
        // §9.1: a Channel that comes back and drops within 60 s is still
        // misbehaving; the next attempt is number 2 after a wait of the
        // next backoff step, not attempt 1 after the initial delay.
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let mut config = udp_channel();
        config.reconnect = reconnect_on();
        let id = listener.add_channel(checked(config));
        listener.start(id).await.unwrap();
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);

        assert_eq!(
            drop_and_reconnect(&mut listener, id, at(0), at(10)).await,
            1
        );
        // Back up at 10 s, down again at 40 s (30 s up): continue.
        listener
            .channels
            .get(&id)
            .unwrap()
            .faulted
            .store(true, Ordering::Relaxed);
        assert!(listener.reconnects_due(at(40), |_| false).is_empty());
        assert!(
            listener.reconnects_due(at(41), |_| false).is_empty(),
            "the initial 1 s delay must not apply: the next step is 2 s"
        );
        let due = listener.reconnects_due(at(42), |_| false).pop().unwrap();
        assert_eq!(due.attempt, 2);
        let _ = listener.stop(id).await;
    }

    #[tokio::test]
    async fn a_slow_reopen_followed_by_a_fault_continues_the_sequence() {
        // The stability window runs from the moment the start lands, not from
        // when the attempt was issued: a device that takes longer than the
        // window to reopen and then drops at once has not been stable.
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let mut config = udp_channel();
        config.reconnect = reconnect_on();
        let id = listener.add_channel(checked(config));
        listener.start(id).await.unwrap();
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);

        listener
            .channels
            .get(&id)
            .unwrap()
            .faulted
            .store(true, Ordering::Relaxed);
        assert!(listener.reconnects_due(at(0), |_| false).is_empty());
        let due = listener.reconnects_due(at(10), |_| false).pop().unwrap();
        let _ = listener.stop(id).await;
        let started = listener.start(id).await.is_ok();
        assert!(started);
        // The open took 90 s: the start landed at 100 s.
        landed(&mut listener, due, started, at(100));
        // It faults at once, 1 s after landing and 91 s after the attempt.
        listener
            .channels
            .get(&id)
            .unwrap()
            .faulted
            .store(true, Ordering::Relaxed);
        assert!(listener.reconnects_due(at(101), |_| false).is_empty());
        assert!(
            listener.reconnects_due(at(102), |_| false).is_empty(),
            "the initial 1 s delay must not apply: the next step is 2 s"
        );
        let due = listener.reconnects_due(at(103), |_| false).pop().unwrap();
        assert_eq!(due.attempt, 2, "the sequence continues");
        let _ = listener.stop(id).await;
    }

    #[tokio::test]
    async fn a_fault_after_a_minute_up_starts_the_sequence_over() {
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let mut config = udp_channel();
        config.reconnect = reconnect_on();
        let id = listener.add_channel(checked(config));
        listener.start(id).await.unwrap();
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);

        assert_eq!(
            drop_and_reconnect(&mut listener, id, at(0), at(10)).await,
            1
        );
        // Reconnected at 10 s; a fault at 70 s is exactly 60 s later.
        listener
            .channels
            .get(&id)
            .unwrap()
            .faulted
            .store(true, Ordering::Relaxed);
        assert!(listener.reconnects_due(at(70), |_| false).is_empty());
        let due = listener.reconnects_due(at(71), |_| false).pop().unwrap();
        assert_eq!(due.attempt, 1, "fresh: attempt 1 after the initial 1 s");
        let _ = listener.stop(id).await;
    }

    #[tokio::test]
    async fn a_device_that_keeps_dropping_quickly_is_retried_at_a_growing_wait() {
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let mut config = udp_channel();
        config.reconnect = reconnect_on();
        let id = listener.add_channel(checked(config));
        listener.start(id).await.unwrap();
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);

        assert_eq!(
            drop_and_reconnect(&mut listener, id, at(0), at(10)).await,
            1
        );
        assert_eq!(
            drop_and_reconnect(&mut listener, id, at(20), at(30)).await,
            2
        );
        // The third drop, 10 s after the second reconnect: attempt 3, after a
        // wait of 4 s. Nothing gives up.
        listener
            .channels
            .get(&id)
            .unwrap()
            .faulted
            .store(true, Ordering::Relaxed);
        assert!(listener.reconnects_due(at(40), |_| false).is_empty());
        assert!(listener.reconnects_due(at(43), |_| false).is_empty());
        let due = listener.reconnects_due(at(44), |_| false).pop().unwrap();
        assert_eq!(due.attempt, 3);
        let _ = listener.stop(id).await;
    }

    #[tokio::test]
    async fn a_manual_stop_forgets_the_reconnect_sequence() {
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let mut config = udp_channel();
        config.reconnect = reconnect_on();
        let id = listener.add_channel(checked(config));
        listener.start(id).await.unwrap();
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);

        assert_eq!(
            drop_and_reconnect(&mut listener, id, at(0), at(10)).await,
            1
        );
        listener.stop(id).await.unwrap();
        listener.start(id).await.unwrap();
        assert_eq!(
            drop_and_reconnect(&mut listener, id, at(20), at(30)).await,
            1,
            "an operator's stop and start begins a new sequence"
        );
        listener.stop(id).await.unwrap();
    }

    #[tokio::test]
    async fn reconnect_progress_is_served_and_the_policy_changes_live() {
        // §9.1, ADR-045: status says which attempt is next and when, and the
        // reconnect choice applies without a restart.
        use crate::config::ReconnectPolicy;
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let mut config = udp_channel();
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.bind_address = UNBINDABLE.to_string(); // start always fails
        }
        listener.reconnect_backoff = crate::retry::Backoff {
            first: Duration::from_secs(60),
            max: Duration::from_secs(60),
        };
        config.reconnect = ReconnectPolicy { enabled: true };
        let id = listener.add_channel(checked(config));
        assert!(listener.start(id).await.is_err());
        listener.reconnect_tick().await; // arms the first retry
        match listener.channel_stats(id).await.unwrap().reconnect {
            Some(ReconnectProgress::Retrying {
                attempt,
                next_try_in,
            }) => {
                assert_eq!(attempt, 1);
                assert!(next_try_in > Duration::from_secs(50), "{next_try_in:?}");
            }
            other => panic!("expected a retry, got {other:?}"),
        }

        listener.set_reconnect_policy(id, ReconnectPolicy { enabled: false });
        let stats = listener.channel_stats(id).await.unwrap();
        assert_eq!(stats.reconnect, None, "turning it off ends the retry");
        assert!(!stats.reconnect_pending);
        assert!(!listener.config(id).unwrap().reconnect.enabled);
    }

    #[tokio::test]
    async fn a_repeating_start_fault_is_written_to_the_event_log_once_per_interval() {
        // A reconnect retries every 30 s for as long as the fault lasts. The
        // event log gets the first failure at once, then one line per interval
        // with how many failures it did not write; a different fault is
        // written at once, and a start that works begins afresh.
        use crate::diagnostics::Diagnostic;
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let busy = Diagnostic::error("GPS: the port is in use");
        let gone = Diagnostic::error("GPS: the device is gone");
        let channel = listener.channels.get_mut(&id).unwrap();

        let first = channel.start_fault_log_line(&busy, at(0)).unwrap();
        assert_eq!(first.message, "GPS: the port is in use");
        for secs in (30..REPEATED_START_FAULT_LOG_EVERY.as_secs()).step_by(30) {
            assert!(
                channel.start_fault_log_line(&busy, at(secs)).is_none(),
                "{secs}"
            );
        }
        let every = REPEATED_START_FAULT_LOG_EVERY.as_secs();
        let again = channel.start_fault_log_line(&busy, at(every)).unwrap();
        assert_eq!(
            again.message,
            format!(
                "GPS: the port is in use (still failing: {} more times since the last \
                 line about it)",
                every / 30
            )
        );
        assert!(channel
            .start_fault_log_line(&busy, at(every + 30))
            .is_none());

        let other = channel.start_fault_log_line(&gone, at(every + 60)).unwrap();
        assert_eq!(
            other.message, "GPS: the device is gone",
            "a new fault, at once"
        );

        channel.start_worked();
        assert!(
            channel
                .start_fault_log_line(&gone, at(every + 90))
                .is_some(),
            "after a start that worked, the fault is news again"
        );
    }

    #[tokio::test]
    async fn turning_reconnect_off_during_a_failing_attempt_ends_the_retry() {
        // The GUI runs an attempt off its loop (ADR-052), so the choice can be
        // turned off between the attempt being taken and its result landing.
        // The landing must not bring the retry back: nothing would make the
        // next attempt, and status would count down to it for ever.
        use crate::config::ReconnectPolicy;
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let mut config = udp_channel();
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.bind_address = UNBINDABLE.to_string(); // start always fails
        }
        config.reconnect = reconnect_on();
        let id = listener.add_channel(checked(config));
        assert!(listener.start(id).await.is_err());
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        assert!(listener.reconnects_due(at(0), |_| false).is_empty());
        let due = listener.reconnects_due(at(10), |_| false).pop().unwrap();

        listener.set_reconnect_policy(id, ReconnectPolicy { enabled: false });
        let _ = listener.stop(id).await;
        let started = listener.start(id).await.is_ok();
        assert!(!started);
        listener.finish_reconnect(due, started, at(11));

        let stats = listener.channel_stats(id).await.unwrap();
        assert_eq!(stats.reconnect, None, "no retry is shown");
        assert!(!stats.reconnect_pending, "the row reads Faulted");
    }

    /// A Stop that withdrew a reconnect attempt ends the retry: the attempt
    /// lands as failed after the Channel is Stopped, and must not arm another,
    /// or a stopped Channel would show a reconnect counting down for ever.
    #[tokio::test]
    async fn a_reconnect_attempt_a_stop_withdrew_arms_no_retry() {
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let mut config = udp_channel();
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.bind_address = UNBINDABLE.to_string(); // start always fails
        }
        config.reconnect = reconnect_on();
        let id = listener.add_channel(checked(config));
        assert!(listener.start(id).await.is_err());
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        assert!(listener.reconnects_due(at(0), |_| false).is_empty());
        let due = listener.reconnects_due(at(10), |_| false).pop().unwrap();

        // The attempt is out; the user stops the Channel; the attempt lands.
        let attempt = listener.begin_reconnect(id).unwrap();
        listener.stop(id).await.unwrap();
        assert!(listener.finish_start(attempt.open().await).is_err());
        listener.finish_reconnect(due, false, at(11));

        assert_eq!(listener.state(id), Some(ChannelState::Stopped));
        let stats = listener.channel_stats(id).await.unwrap();
        assert_eq!(stats.reconnect, None, "no retry is shown");
        assert!(!stats.reconnect_pending, "the row reads Stopped");
    }

    #[tokio::test]
    async fn turning_reconnect_off_during_a_successful_attempt_keeps_no_sequence() {
        // A success that lands after reconnect was turned off must not leave
        // the sequence behind: turned on again and faulting at once, the
        // Channel starts a fresh sequence at attempt 1.
        use crate::config::ReconnectPolicy;
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let mut config = udp_channel();
        config.reconnect = reconnect_on();
        let id = listener.add_channel(checked(config));
        listener.start(id).await.unwrap();
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        listener
            .channels
            .get(&id)
            .unwrap()
            .faulted
            .store(true, Ordering::Relaxed);
        assert!(listener.reconnects_due(at(0), |_| false).is_empty());
        let due = listener.reconnects_due(at(10), |_| false).pop().unwrap();

        listener.set_reconnect_policy(id, ReconnectPolicy { enabled: false });
        let _ = listener.stop(id).await;
        let started = listener.start(id).await.is_ok();
        assert!(started);
        listener.finish_reconnect(due, started, at(10));

        listener.set_reconnect_policy(id, reconnect_on());
        listener
            .channels
            .get(&id)
            .unwrap()
            .faulted
            .store(true, Ordering::Relaxed);
        assert!(listener.reconnects_due(at(20), |_| false).is_empty());
        let due = listener.reconnects_due(at(21), |_| false).pop().unwrap();
        assert_eq!(due.attempt, 1, "a fresh sequence, after the first wait");
        let _ = listener.stop(id).await;
    }

    #[tokio::test]
    async fn a_channel_that_cannot_start_starts_once_its_resource_appears() {
        // §3.1: start what can start. The boot case — a port in use (or an
        // adapter not yet enumerated) — fails the first start, and the
        // reconnect policy starts the Channel once the resource is free.
        use crate::config::ReconnectPolicy;
        let port = crate::test_ports::reserve_udp_port();
        let blocker = std::net::UdpSocket::bind(("127.0.0.1", port)).unwrap();
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let mut config = udp_channel();
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.bind_address = "127.0.0.1".to_string();
            udp.port = port;
        }
        listener.reconnect_backoff = crate::retry::Backoff {
            first: Duration::from_millis(1),
            max: Duration::from_millis(5),
        };
        config.reconnect = ReconnectPolicy { enabled: true };
        let id = listener.add_channel(checked(config));
        assert!(listener.start(id).await.is_err(), "the port is taken");
        assert_eq!(listener.state(id), Some(ChannelState::Faulted));
        for _ in 0..3 {
            listener.reconnect_tick().await;
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
        assert_eq!(
            listener.state(id),
            Some(ChannelState::Faulted),
            "still taken"
        );

        drop(blocker);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while listener.state(id) != Some(ChannelState::Running) {
            assert!(tokio::time::Instant::now() < deadline, "never started");
            listener.reconnect_tick().await;
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
        listener.stop(id).await.unwrap();
    }

    #[tokio::test]
    async fn repeated_identical_start_faults_keep_one_counted_entry() {
        // A reconnect loop retries the same failing start for as long as the fault
        // lasts. Each failure must update one entry, not add another (§88).
        use crate::diagnostics::DiagnosticSeverity;
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let mut config = udp_channel();
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.bind_address = UNBINDABLE.to_string(); // start always fails
        }
        let id = listener.add_channel(checked(config));
        // Stop then Start, as `reconnect_tick` does.
        for _ in 0..1000 {
            let _ = listener.stop(id).await;
            assert!(listener.start(id).await.is_err());
        }

        let snapshot = listener.snapshot(id).await.unwrap();
        let errors: Vec<_> = snapshot
            .diagnostics
            .to_sorted_vec()
            .into_iter()
            .filter(|d| d.severity == DiagnosticSeverity::Error)
            .collect();
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].message.ends_with("(failed 1000 times)"),
            "{}",
            errors[0].message
        );
    }

    #[test]
    fn retained_start_faults_are_capped_per_severity() {
        // Different faults in a row each get an entry, but the severity's limit
        // still bounds them, oldest evicted first (§88, §89).
        let mut listener = Listener::with_default_capacities();
        let id = listener.add_channel(checked(udp_channel()));
        let channel = listener.channels.get_mut(&id).unwrap();
        for n in 0..10 {
            channel.retain_diagnostic(
                crate::diagnostics::Diagnostic::error(format!("fault {n}")),
                3,
            );
        }
        let messages: Vec<_> = channel
            .retained_diagnostics
            .iter()
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(messages, ["fault 7", "fault 8", "fault 9"]);
    }

    #[tokio::test]
    async fn serial_control_is_unavailable_on_non_serial_channels() {
        // §161: control-line commands/queries only apply to running serial
        // Channels; a UDP channel reports it has no serial control.
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        listener.start(id).await.unwrap();

        assert!(matches!(
            listener.set_rts(id, true).await,
            Err(OrchestratorError::SerialControlUnavailable(_))
        ));
        assert!(listener.serial_control_lines(id).is_none());

        listener.stop(id).await.unwrap();
    }

    #[tokio::test]
    async fn unknown_channel_is_an_error() {
        let mut listener = Listener::with_default_capacities();
        let ghost = ChannelId::new();
        assert!(matches!(
            listener.start(ghost).await,
            Err(OrchestratorError::UnknownChannel(_))
        ));
    }

    #[tokio::test]
    async fn recording_enable_failure_does_not_fault_the_channel() {
        use crate::config::schema::RawRecordingConfig;
        use crate::record::OverwritePolicy;

        // Pre-create the destination so a Refuse policy makes enabling fail
        // (§55/§121).
        let mut path = std::env::temp_dir();
        path.push(format!("listener-orch-{}.bin", uuid::Uuid::new_v4()));
        tokio::fs::write(&path, b"existing").await.unwrap();

        let mut listener = Listener::with_default_capacities();
        let mut events = listener.take_events().unwrap();
        let mut config = udp_channel();
        config.raw_recording = RawRecordingConfig {
            enabled: true,
            destination: Some(path.clone()),
            timestamp_enabled: false,
            overwrite_policy: OverwritePolicy::Refuse,
            file_rotation: FileRotationPolicy::None,
            size_cap: None,
        };
        let id = listener.add_channel(checked(config));

        // Start succeeds: reception runs despite the failed recording enable.
        listener.start(id).await.unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Running));

        // The start-time recording failure surfaces as RecordingFaulted (the same path
        // as the live Begin), so the GUI shows it — it previously only warned, which the
        // GUI didn't surface (start-time recording failed silently). "Record on start"
        // is now begun by the pipeline task, so the event arrives just after start.
        let mut saw_recording_fault = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
                Ok(Some(RuntimeEvent::RecordingFaulted(_, tap))) => {
                    assert_eq!(tap, crate::core::RecordingTap::Raw, "raw lane faulted");
                    saw_recording_fault = true;
                    break;
                }
                Ok(Some(_)) => continue,
                _ => continue,
            }
        }
        assert!(
            saw_recording_fault,
            "a RecordingFaulted event should surface the failure"
        );
        // The pre-existing file was not clobbered (§121).
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"existing");

        listener.stop(id).await.unwrap();
        let _ = tokio::fs::remove_file(&path).await;
    }

    /// A requested shared port reaches the Channel's status (§15, ADR-047).
    #[tokio::test]
    async fn a_shared_port_is_reported_in_the_channel_stats() {
        use crate::transport::udp::{SharedPortStatus, UdpMode};

        let port = crate::test_ports::reserve_udp_port();
        let mut listener = Listener::with_default_capacities();
        let mut config = udp_channel();
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.bind_address = "127.0.0.1".to_string();
            udp.port = port;
            udp.mode = UdpMode::Broadcast;
            udp.shared_port = true;
        }
        let id = listener.add_channel(checked(config));
        listener.start(id).await.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let status = loop {
            let stats = listener.channel_stats(id).await.expect("stats");
            let status = stats.transport_health.udp_shared_port;
            if status != SharedPortStatus::NotRequested {
                break status;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the shared-port status never arrived"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(status, SharedPortStatus::Applied);
        listener.stop(id).await.unwrap();
    }

    /// ADR-108: every rule firing is counted, by rule, across the Channel's
    /// runs, for the CLI's summary; a rule that never fired reads 0.
    #[tokio::test]
    async fn rule_firings_are_counted_by_rule_across_runs() {
        use crate::config::{MatchAction, MatchCondition, MatchRule};
        let port = crate::test_ports::reserve_udp_port();
        let mut listener = Listener::with_default_capacities();
        let mut config = udp_channel();
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.bind_address = "127.0.0.1".to_string();
            udp.port = port;
        }
        let rule = |name: &str, pattern: &[u8]| MatchRule {
            name: name.to_owned(),
            condition: MatchCondition::BytePattern {
                pattern: pattern.to_vec(),
            },
            actions: vec![MatchAction::Notify {
                severity: crate::diagnostics::DiagnosticSeverity::Event,
            }],
            enabled: true,
        };
        config.match_rules = vec![rule("gga", b"GGA"), rule("never", b"ZZZ")];
        let id = listener.add_channel(checked(config));
        let sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let payload = b"$GPGGA,firings*00\r\n";

        for (sent, total) in [(5u64, 5u64), (2, 7)] {
            listener.start(id).await.unwrap();
            for _ in 0..sent {
                sender.send_to(payload, ("127.0.0.1", port)).unwrap();
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let arrived = listener
                    .channel_stats(id)
                    .await
                    .is_some_and(|stats| stats.activity.total_bytes == sent * payload.len() as u64);
                if arrived {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "datagrams did not arrive"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            listener.stop(id).await.unwrap();
            assert_eq!(
                listener.match_firings(id),
                [("gga".to_owned(), total), ("never".to_owned(), 0)]
            );
        }
    }

    /// The at-rest cross-check that surfaced the retained-totals gap: after
    /// Stop, the channel's snapshot must still read the run's exact byte
    /// total (rate zeroed) — previously the stopped-channel snapshot served
    /// default (zero) liveness and the GUI's next poll wiped the readout,
    /// exactly when the user compares it against the sender's total.
    #[tokio::test]
    async fn stopped_channel_retains_exact_totals_at_rest() {
        let port = crate::test_ports::reserve_udp_port();
        let mut listener = Listener::with_default_capacities();
        let mut config = udp_channel();
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.bind_address = "127.0.0.1".to_string();
            udp.port = port;
        }
        let id = listener.add_channel(checked(config));
        listener.start(id).await.unwrap();

        let sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let payload = b"$GPGGA,retained-totals*00\r\n";
        for _ in 0..5 {
            sender.send_to(payload, ("127.0.0.1", port)).unwrap();
        }
        let expected = (5 * payload.len()) as u64;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let (
            live_handoff_timing,
            live_processing_timing,
            live_recent_processing,
            live_chunks,
            live_transport_health,
        ) = loop {
            if let Some(stats) = listener.channel_stats(id).await {
                if stats.activity.total_bytes == expected {
                    break (
                        stats.ingest_delay,
                        stats.ingest_processing,
                        stats.recent_ingest_processing,
                        stats.chunk_shape,
                        stats.transport_health,
                    );
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "datagrams did not arrive"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };

        listener.stop(id).await.unwrap();
        // No live pipeline: both polled lanes keep serving the retained final
        // liveness — exact total, zero rate — stamped with the effective state,
        // so an overview tab (stats) and the detail pane (snapshot) both read
        // exact at rest and self-correct a dropped ChannelStopped event.
        let stats = listener.channel_stats(id).await.expect("retained stats");
        assert_eq!(
            stats.provenance,
            Provenance::Fresh,
            "the final figures of a completed stop are exact"
        );
        let snapshot = listener.snapshot(id).await.expect("retained snapshot");
        assert_eq!(snapshot.provenance, Provenance::Fresh);
        assert_eq!(stats.state, ChannelState::Stopped, "state served at rest");
        assert_eq!(stats.activity.total_bytes, expected, "exact total at rest");
        assert_eq!(
            stats.ingest_delay, live_handoff_timing,
            "handoff timing retained at rest"
        );
        assert!(stats.ingest_delay.sample_count() > 0);
        assert_eq!(
            stats.ingest_processing, live_processing_timing,
            "processing timing retained at rest"
        );
        assert!(stats.ingest_processing.sample_count() > 0);
        assert_eq!(stats.recent_ingest_processing, live_recent_processing);
        assert_eq!(stats.chunk_shape, live_chunks);
        assert_eq!(stats.transport_health, live_transport_health);
        assert_eq!(stats.chunk_shape.chunk_count(), 5);
        assert!(stats.recent_ingest_delay.sample_count() > 0);
        let snap = listener.snapshot(id).await.expect("retained snapshot");
        assert_eq!(snap.state, ChannelState::Stopped, "state served at rest");
        assert_eq!(snap.activity.total_bytes, expected, "exact total at rest");
        assert_eq!(snap.activity.bytes_per_sec, 0.0, "no rate at rest");
        assert_eq!(
            snap.ingest_delay, live_handoff_timing,
            "both lanes agree on handoff timing at rest"
        );
        assert_eq!(
            snap.ingest_processing, live_processing_timing,
            "both lanes agree on processing timing at rest"
        );
        assert_eq!(snap.recent_ingest_processing, live_recent_processing);
        assert_eq!(snap.chunk_shape, live_chunks);
        assert_eq!(snap.transport_health, live_transport_health);
        assert_eq!(snap.recent_ingest_delay, stats.recent_ingest_delay);
        let summary = snap
            .last_run_summary
            .as_ref()
            .expect("completed run summary retained");
        assert!(summary.final_snapshot_complete);
        assert_eq!(summary.total_bytes, expected);
        assert_eq!(summary.chunk_shape.chunk_count(), 5);
        assert_eq!(summary.ingest_delay, live_handoff_timing);
        assert!(summary
            .to_report_text()
            .contains(&format!("received_bytes={expected}\n")));
    }

    /// Stop a started Channel by hand and land the drain `outcome` makes of
    /// the real one, returning the run summary it retained.
    async fn summary_after_drain(
        outcome: impl FnOnce(Drained) -> Option<Drained>,
    ) -> ListenerRunSummary {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        listener.start(id).await.unwrap();
        let handle = listener.take_for_stop(id).unwrap();
        let drained = drain_handle(handle).await;
        listener.finish_drained(id, outcome(drained));
        listener.channels[&id]
            .last_run_summary
            .clone()
            .expect("a run summary is retained")
    }

    #[tokio::test]
    async fn a_normal_stop_summarizes_a_complete_snapshot_and_finalization() {
        let summary = summary_after_drain(Some).await;
        assert!(summary.final_snapshot_complete);
        assert!(summary.finalization_complete);
        let report = summary.to_report_text();
        assert!(report.contains("final_snapshot_complete=true\n"));
        assert!(report.contains("finalization_complete=true\n"));
    }

    #[tokio::test]
    async fn an_abandoned_close_keeps_its_snapshot_but_is_not_complete() {
        let summary = summary_after_drain(|drained| {
            assert!(drained.snapshot.is_some());
            Some(Drained {
                finalized: false,
                ..drained
            })
        })
        .await;
        assert!(summary.final_snapshot_complete);
        assert!(!summary.finalization_complete);
        let report = summary.to_report_text();
        assert!(report.contains("final_snapshot_complete=true\n"));
        assert!(report.contains("finalization_complete=false\n"));
    }

    #[tokio::test]
    async fn a_drain_that_timed_out_has_neither_snapshot_nor_finalization() {
        let summary = summary_after_drain(|_| None).await;
        assert!(!summary.final_snapshot_complete);
        assert!(!summary.finalization_complete);
        let report = summary.to_report_text();
        assert!(report.contains("final_snapshot_complete=false\n"));
        assert!(report.contains("finalization_complete=false\n"));
    }

    fn count_finalization_incomplete(listener: &Listener, id: ChannelId) -> usize {
        listener.channels[&id]
            .retained_diagnostics
            .iter()
            .filter(|d| d.message.starts_with("finalization incomplete"))
            .count()
    }

    #[tokio::test]
    async fn a_drain_that_panicked_lands_as_incomplete_and_is_named_and_logged_once() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        listener.start(id).await.unwrap();
        let handle = listener.take_for_stop(id).unwrap();
        drop(handle);

        // What `StopTicket::drain` makes of a drain task that panicked.
        let drained = Some(Drained::pipeline_panicked());

        let expected = listener.channel_name(id);
        let named = listener.finish_drained(id, drained);
        assert_eq!(named, Some(expected));
        let summary = listener.channels[&id].last_run_summary.clone().unwrap();
        assert!(!summary.finalization_complete);
        assert!(!summary.final_snapshot_complete);
        assert_eq!(count_finalization_incomplete(&listener, id), 1);
    }

    #[tokio::test]
    async fn a_pipeline_that_panicked_is_not_a_finished_close() {
        assert!(!Drained::pipeline_panicked().finalized);
        assert!(
            Drained::default().finalized,
            "no pipeline: nothing to close"
        );
        assert!(Drained::default().snapshot.is_none());
    }

    #[tokio::test]
    async fn no_pipeline_lands_complete_and_logs_nothing() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        listener.start(id).await.unwrap();
        let handle = listener.take_for_stop(id).unwrap();
        drop(handle);

        assert_eq!(listener.finish_drained(id, Some(Drained::default())), None);
        let summary = listener.channels[&id].last_run_summary.clone().unwrap();
        assert!(summary.finalization_complete);
        assert_eq!(count_finalization_incomplete(&listener, id), 0);
    }

    /// Land a stop that kept no final snapshot, after the Channel retained
    /// `bytes` from an earlier completed run, and return its stats and snapshot.
    async fn after_retained_bytes_then(
        newer_stop_abandoned: bool,
        bytes: u64,
    ) -> (ChannelStats, ChannelSnapshot) {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        listener.start(id).await.unwrap();
        let handle = listener.take_for_stop(id).unwrap();
        let mut drained = drain_handle(handle).await;
        drained.snapshot.as_mut().unwrap().activity.total_bytes = bytes;
        listener.finish_drained(id, Some(drained));

        listener.start(id).await.unwrap();
        let handle = listener.take_for_stop(id).unwrap();
        if newer_stop_abandoned {
            drop(handle);
            listener.finish_drained(id, None);
        } else {
            listener.finish_drained(id, Some(drain_handle(handle).await));
        }
        (
            listener.channel_stats(id).await.unwrap(),
            listener.snapshot(id).await.unwrap(),
        )
    }

    #[tokio::test]
    async fn an_abandoned_newer_run_does_not_serve_the_earlier_run_as_fresh() {
        let (stats, snapshot) = after_retained_bytes_then(true, 123).await;
        assert_eq!(stats.provenance, Provenance::Retained);
        assert_eq!(snapshot.provenance, Provenance::Retained);
        assert_eq!(
            snapshot.activity.total_bytes, 123,
            "the earlier run's figures"
        );
    }

    #[tokio::test]
    async fn a_completed_newer_run_serves_its_final_figures_as_fresh() {
        let (stats, snapshot) = after_retained_bytes_then(false, 123).await;
        assert_eq!(stats.provenance, Provenance::Fresh);
        assert_eq!(snapshot.provenance, Provenance::Fresh);
        assert_eq!(
            snapshot.activity.total_bytes, 0,
            "the newer run's own total"
        );
    }

    #[tokio::test]
    async fn a_first_run_without_a_final_snapshot_serves_default_figures_as_retained() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        listener.start(id).await.unwrap();
        drop(listener.take_for_stop(id).unwrap());
        listener.finish_drained(id, None);
        let snapshot = listener.snapshot(id).await.unwrap();
        assert_eq!(snapshot.provenance, Provenance::Retained);
        assert_eq!(snapshot.activity.total_bytes, 0);
    }

    // ---- Step 4: who owns an open, a stop and what they hold ----

    fn named_udp(name: &str) -> ChannelConfig {
        let mut config = udp_channel();
        config.name = crate::core::ChannelName::new(name);
        config
    }

    fn serial_on(name: &str, port: &str) -> ChannelConfig {
        let mut config = templates::serial_template();
        config.name = crate::core::ChannelName::new(name);
        if let InterfaceConfig::Serial(serial) = &mut config.interface {
            serial.port = port.to_owned();
        }
        config
    }

    fn started_events(events: &mut mpsc::Receiver<RuntimeEvent>, id: ChannelId) -> usize {
        let mut started = 0;
        while let Ok(event) = events.try_recv() {
            started += usize::from(event == RuntimeEvent::ChannelStarted(id));
        }
        started
    }

    /// Let the open and drain tasks run until `ready`, in paused time.
    async fn until(listener: &mut Listener, mut ready: impl FnMut(&mut Listener) -> bool) {
        for _ in 0..10_000 {
            listener.settle();
            if ready(listener) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!("never reached");
    }

    /// Acceptance 2: an open a Stop withdrew never produces Running, whether it
    /// then works or fails, and closes what it opened. The Stop is clean when
    /// the open lets go within the deadline.
    async fn stop_during_an_open_that_then(config: ChannelConfig) {
        let mut listener = Listener::with_default_capacities();
        let mut events = listener.take_events().unwrap();
        let hold = listener.hold_opens_for_test();
        let id = listener.add_channel(checked(config));
        let start = listener.begin_start(id).unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Starting));

        let stop = listener.begin_stop(id).unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Stopping));
        hold.add_permits(1);
        let drained = stop.drain().await;
        assert_eq!(listener.finish_stop(drained), None, "a clean stop");
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));

        let opened = start.open().await;
        assert!(
            listener.finish_start(opened).is_err(),
            "a withdrawn open never lands"
        );
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));
        assert_eq!(started_events(&mut events, id), 0);
        until(&mut listener, |l| l.blocked_work() == 0).await;
    }

    #[tokio::test(start_paused = true)]
    async fn stop_during_an_open_that_then_works_never_runs_it() {
        stop_during_an_open_that_then(udp_channel()).await;
    }

    #[tokio::test(start_paused = true)]
    async fn stop_during_an_open_that_then_fails_never_runs_it() {
        let mut config = udp_channel();
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.bind_address = UNBINDABLE.to_string();
        }
        stop_during_an_open_that_then(config).await;
    }

    /// Acceptance 2 and 3: an open still stuck at the Stop's deadline makes the
    /// Stop incomplete, never clean. The Channel is logically Stopped, but its
    /// open stays counted and keeps the Channel from opening again, with
    /// spare capacity, until the open actually ends.
    #[tokio::test(start_paused = true)]
    async fn an_open_stuck_past_the_deadline_is_incomplete_and_still_held() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let hold = listener.hold_opens_for_test();
        let id = listener.add_channel(checked(named_udp("GPS")));
        let start = listener.begin_start(id).unwrap();

        let asked = tokio::time::Instant::now();
        let stop = listener.begin_stop(id).unwrap();
        let drained = stop.drain().await;
        assert_eq!(asked.elapsed(), Listener::STOP_GRACE);
        assert_eq!(listener.finish_stop(drained), Some("GPS".to_owned()));
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));
        assert_eq!(count_finalization_incomplete(&listener, id), 1);
        assert_eq!(
            listener.blocked_work(),
            super::super::lifecycle::UDP_RUN_UNITS as usize,
            "the open's run, and nothing for the stop's wait"
        );

        assert!(matches!(
            listener.begin_start(id),
            Err(OrchestratorError::StillHeld(Holder::ThisChannel))
        ));
        assert_eq!(
            listener.state(id),
            Some(ChannelState::Stopped),
            "refused without effect"
        );

        // One permit for the stuck open, one for the next.
        hold.add_permits(2);
        drop(start);
        until(&mut listener, |l| l.blocked_work() == 0).await;
        listener
            .start(id)
            .await
            .expect("free once the open has ended");
        listener.stop(id).await.unwrap();
    }

    /// The same serial port cannot be opened by a second Channel while an
    /// earlier open of it is still out.
    #[tokio::test(start_paused = true)]
    async fn a_port_held_by_an_earlier_open_is_refused_to_another_channel() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let hold = listener.hold_opens_for_test();
        let first = listener.add_channel(checked(serial_on("First", "COM_STEP4_TEST")));
        let other = listener.add_channel(checked(serial_on("Other", "COM_STEP4_TEST")));
        let _start = listener.begin_start(first).unwrap();
        assert!(matches!(
            listener.begin_start(other),
            Err(OrchestratorError::StillHeld(Holder::Other(what))) if what.contains("COM_STEP4_TEST")
        ));
        assert_eq!(listener.state(other), Some(ChannelState::Stopped));
        hold.add_permits(1);
    }

    /// Acceptance 4: a full pool refuses an open before anything is spawned;
    /// a Stop still runs; capacity returns only when blocked work ends.
    #[tokio::test(start_paused = true)]
    async fn a_full_pool_refuses_opens_but_never_stops() {
        let udp = super::super::lifecycle::UDP_RUN_UNITS as usize;
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        listener.limit_blocked_work_for_test(2 * udp);
        let hold = listener.hold_opens_for_test();
        let a = listener.add_channel(checked(named_udp("A")));
        let b = listener.add_channel(checked(named_udp("B")));
        let c = listener.add_channel(checked(named_udp("C")));
        let _a = listener.begin_start(a).unwrap();
        let _b = listener.begin_start(b).unwrap();
        assert!(matches!(
            listener.begin_start(c),
            Err(OrchestratorError::BlockedWorkLimit { outstanding }) if outstanding == 2 * udp
        ));
        assert_eq!(listener.state(c), Some(ChannelState::Stopped));

        // The Stop is admitted with the pool full, and lands at its deadline.
        listener.stop(a).await.unwrap();
        assert_eq!(listener.state(a), Some(ChannelState::Stopped));
        assert!(listener.begin_start(c).is_err(), "A's open is still out");

        hold.add_permits(2);
        // B's open has ended too, but its result is unread, and holds B's run.
        until(&mut listener, |l| l.blocked_work() == udp).await;
        let _c = listener
            .begin_start(c)
            .expect("capacity returned when A's open ended");
    }

    /// Start `id` and land it Running.
    async fn start_running(listener: &mut Listener, id: ChannelId) {
        let opened = listener.begin_start(id).unwrap().open().await;
        listener.finish_start(opened).unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Running));
    }

    /// Reservations: a run holds its interface's units for as long as it
    /// runs, not only while it opens. A start past the limit is refused with
    /// the reason, a Stop is admitted with the pool full and takes nothing,
    /// and the units return when the run's work has ended.
    #[tokio::test(start_paused = true)]
    async fn a_running_channel_keeps_its_units_and_a_stop_takes_none() {
        use super::super::lifecycle::UDP_RUN_UNITS;
        let udp = UDP_RUN_UNITS as usize;
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        listener.limit_blocked_work_for_test(2 * udp + 1);
        let a = listener.add_channel(checked(named_udp("A")));
        let b = listener.add_channel(checked(named_udp("B")));
        let c = listener.add_channel(checked(named_udp("C")));
        start_running(&mut listener, a).await;
        start_running(&mut listener, b).await;
        assert_eq!(
            listener.units_taken_for_test(),
            2 * udp,
            "both runs hold theirs"
        );
        assert!(matches!(
            listener.begin_start(c),
            Err(OrchestratorError::BlockedWorkLimit { .. })
        ));
        assert_eq!(listener.state(c), Some(ChannelState::Stopped));

        let stop = listener.begin_stop(a).unwrap();
        assert_eq!(
            listener.units_taken_for_test(),
            2 * udp,
            "a Stop takes nothing from the pool"
        );
        let drained = stop.drain().await;
        listener.finish_stop(drained);
        until(&mut listener, |l| l.units_taken_for_test() == udp).await;
        start_running(&mut listener, c).await;
        listener.stop(b).await.unwrap();
        listener.stop(c).await.unwrap();
    }

    /// Reservations: a stuck open keeps its run's units through its
    /// Channel's Stop, removal and replacement, so remove-and-recreate cycles
    /// can never take more than the limit. Twenty cycles are tried; only
    /// those the free units allow are admitted, and the units come back when
    /// the stuck opens finally return.
    #[tokio::test(start_paused = true)]
    async fn stuck_runs_keep_their_units_through_remove_and_recreate() {
        use super::super::lifecycle::UDP_RUN_UNITS;
        let udp = UDP_RUN_UNITS as usize;
        let limit = 2 * udp + 1;
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        listener.limit_blocked_work_for_test(limit);
        let hold = listener.hold_opens_for_test();
        let mut admitted = 0;
        for n in 0..20 {
            let id = listener.add_channel(checked(named_udp(&format!("C{n}"))));
            match listener.begin_start(id) {
                Ok(_ticket) => admitted += 1,
                Err(OrchestratorError::BlockedWorkLimit { .. }) => {}
                Err(other) => panic!("cycle {n}: {other}"),
            }
            assert!(listener.units_taken_for_test() <= limit, "cycle {n}");
            if listener.state(id) == Some(ChannelState::Starting) {
                listener.stop(id).await.unwrap();
            }
            listener.remove_channel(id).await.unwrap();
        }
        assert_eq!(admitted, 2, "only the free units' worth of runs");
        assert_eq!(listener.units_taken_for_test(), 2 * udp);

        // One permit for each stuck open, and one for the start after.
        hold.add_permits(admitted + 1);
        until(&mut listener, |l| l.units_taken_for_test() == 0).await;
        let id = listener.add_channel(checked(named_udp("After")));
        start_running(&mut listener, id).await;
        listener.stop(id).await.unwrap();
    }

    /// Acceptance 4: a Channel removed while opening, then added again from
    /// the same settings, is a new instance; the old open cannot land on it.
    #[tokio::test(start_paused = true)]
    async fn a_late_open_of_a_removed_channel_cannot_land_on_its_replacement() {
        let mut listener = Listener::with_default_capacities();
        let mut events = listener.take_events().unwrap();
        let hold = listener.hold_opens_for_test();
        let old = listener.add_channel(checked(named_udp("GPS")));
        let late = listener.begin_start(old).unwrap();
        listener.remove_channel(old).await.unwrap();
        assert_eq!(listener.state(old), None);

        let new = listener.add_channel(checked(named_udp("GPS")));
        let start = listener.begin_start(new).unwrap();
        hold.add_permits(2);
        let opened = start.open().await;
        listener.finish_start(opened).unwrap();
        let late = late.open().await;
        assert!(listener.finish_start(late).is_err());
        assert_eq!(listener.state(new), Some(ChannelState::Running));
        assert_eq!(started_events(&mut events, new), 1);
        listener.stop(new).await.unwrap();
    }

    /// An open whose ticket was dropped still lands: the coordinator owns it,
    /// not the caller that stopped waiting.
    #[tokio::test(start_paused = true)]
    async fn an_open_nobody_waits_for_still_lands() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        drop(listener.begin_start(id).unwrap());
        until(&mut listener, |l| {
            l.state(id) == Some(ChannelState::Running)
        })
        .await;
        listener.stop(id).await.unwrap();
    }

    /// Wait until the open's result is waiting in `start`, unread.
    async fn until_delivered(start: &StartTicket) {
        for _ in 0..10_000 {
            if !start.landing.is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!("never delivered");
    }

    /// A ticket dropped after its result was delivered, and before it was
    /// read, still lands: the result goes to the coordinator, not down with
    /// the ticket. The core's send succeeded here, so the failed-send path
    /// plays no part.
    #[tokio::test(start_paused = true)]
    async fn an_open_delivered_but_never_read_still_lands() {
        let mut listener = Listener::with_default_capacities();
        let mut events = listener.take_events().unwrap();
        let id = listener.add_channel(checked(udp_channel()));
        let start = listener.begin_start(id).unwrap();
        until_delivered(&start).await;
        drop(start);
        listener.settle();
        assert_eq!(listener.state(id), Some(ChannelState::Running));
        assert_eq!(started_events(&mut events, id), 1);
        listener.stop(id).await.unwrap();
    }

    /// A result delivered, then withdrawn by a Stop while it waits unread,
    /// then dropped: it is closed, never run, and its run's units stay
    /// taken until the coordinator has closed it.
    #[tokio::test(start_paused = true)]
    async fn a_withdrawn_open_delivered_but_never_read_is_closed() {
        let mut listener = Listener::with_default_capacities();
        let mut events = listener.take_events().unwrap();
        let id = listener.add_channel(checked(udp_channel()));
        let start = listener.begin_start(id).unwrap();
        until_delivered(&start).await;
        let stop = listener.begin_stop(id).unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Stopping));
        drop(start);
        assert_eq!(
            listener.blocked_work(),
            super::super::lifecycle::UDP_RUN_UNITS as usize,
            "the dropped result still holds its run"
        );
        listener.settle();
        let drained = stop.drain().await;
        assert_eq!(listener.finish_stop(drained), None, "a clean stop");
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));
        assert_eq!(started_events(&mut events, id), 0);
        until(&mut listener, |l| l.blocked_work() == 0).await;
    }

    /// An old result kept unread past its Channel's removal is released
    /// only once a replacement's open is out. It is closed, and the
    /// replacement's open is left alone and lands. (On one instance a newer
    /// open cannot exist while an older result is alive: the old run's
    /// claim refuses it.)
    #[tokio::test(start_paused = true)]
    async fn an_old_result_released_after_its_replacement_began_leaves_it_alone() {
        use super::super::lifecycle::UDP_RUN_UNITS;
        let udp = UDP_RUN_UNITS as usize;
        let mut listener = Listener::with_default_capacities();
        let mut events = listener.take_events().unwrap();
        let hold = listener.hold_opens_for_test();
        let old = listener.add_channel(checked(named_udp("GPS")));
        let start = listener.begin_start(old).unwrap();
        hold.add_permits(1);
        let kept = start.landing().await;
        listener.remove_channel(old).await.unwrap();

        let new = listener.add_channel(checked(named_udp("GPS")));
        let replacement = listener.begin_start(new).unwrap();
        assert_eq!(listener.blocked_work(), 2 * udp, "both runs are counted");
        drop(kept);
        listener.settle();
        assert_eq!(listener.state(new), Some(ChannelState::Starting));
        until(&mut listener, |l| l.blocked_work() == udp).await;

        hold.add_permits(1);
        let opened = replacement.open().await;
        listener.finish_start(opened).unwrap();
        assert_eq!(listener.state(new), Some(ChannelState::Running));
        assert_eq!(started_events(&mut events, new), 1);
        listener.stop(new).await.unwrap();
    }

    /// A stop whose ticket was dropped still lands, with what its drain
    /// actually did, rather than leaving its Channel Stopping for good.
    #[tokio::test(start_paused = true)]
    async fn a_stop_nobody_waits_for_still_lands_what_its_drain_did() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        listener.start(id).await.unwrap();
        drop(listener.begin_stop(id).unwrap());
        assert_eq!(
            listener.blocked_work(),
            super::super::lifecycle::UDP_RUN_UNITS as usize,
            "the run is held until its tasks have drained"
        );
        until(&mut listener, |l| {
            l.state(id) == Some(ChannelState::Stopped)
        })
        .await;
        // Losing the observer loses nothing: the drain finished cleanly.
        assert_eq!(count_finalization_incomplete(&listener, id), 0);
        let summary = listener.channels[&id].last_run_summary.clone().unwrap();
        assert!(summary.finalization_complete);
        until(&mut listener, |l| l.blocked_work() == 0).await;
    }

    /// A Stop admitted after the result arrived but before it landed wins:
    /// the result is stale and changes nothing.
    #[tokio::test(start_paused = true)]
    async fn a_result_landed_after_a_stop_is_stale() {
        let mut listener = Listener::with_default_capacities();
        let mut events = listener.take_events().unwrap();
        let id = listener.add_channel(checked(udp_channel()));
        let opened = listener.begin_start(id).unwrap().open().await;
        let stop = listener.begin_stop(id).unwrap();
        assert!(listener.finish_start(opened).is_err());
        let drained = stop.drain().await;
        assert_eq!(listener.finish_stop(drained), None);
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));
        assert_eq!(started_events(&mut events, id), 0);
    }

    /// A Running Channel whose transport has just faulted, with reconnect on.
    async fn faulted_with_reconnect(listener: &mut Listener) -> ChannelId {
        listener.reconnect_backoff = crate::retry::Backoff {
            first: Duration::from_millis(1),
            max: Duration::from_millis(10),
        };
        let mut config = named_udp("GPS");
        config.reconnect = crate::config::ReconnectPolicy { enabled: true };
        let id = listener.add_channel(checked(config));
        listener.start(id).await.unwrap();
        listener.channels[&id]
            .faulted
            .store(true, Ordering::Relaxed);
        assert_eq!(listener.state(id), Some(ChannelState::Faulted));
        id
    }

    /// A faulted run that completely fits the pool must be able to reconnect
    /// without another run's capacity. This injects the fault flag through
    /// the existing seam; admission, the old-run drain and reopening use the
    /// production lifecycle. No blocking recorder or physical call is held.
    #[tokio::test(start_paused = true)]
    async fn a_reconnect_can_replace_the_only_run_that_fills_the_pool() {
        let mut listener = Listener::with_default_capacities();
        listener.limit_blocked_work_for_test(UDP_RUN_UNITS as usize);
        let id = faulted_with_reconnect(&mut listener).await;
        assert_eq!(listener.units_taken_for_test(), UDP_RUN_UNITS as usize);

        let reconnect = match listener.begin_reconnect(id) {
            Ok(ticket) => ticket,
            Err(error) => {
                // Clean up before reporting the admission failure.
                listener.stop(id).await.unwrap();
                panic!("the faulted run cannot release its own capacity: {error}");
            }
        };
        listener.finish_start(reconnect.open().await).unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Running));
        assert_eq!(listener.units_taken_for_test(), UDP_RUN_UNITS as usize);
        listener.stop(id).await.unwrap();
        assert_eq!(listener.units_taken_for_test(), 0);
    }

    /// Acceptance 5: a reconnect opens straight from Faulted. Its events are
    /// Reconnecting, Started, Reconnected, with no Stopped between, and the
    /// faulted run is settled once, as ended by its fault, before the new run.
    #[tokio::test(start_paused = true)]
    async fn a_reconnect_opens_straight_from_faulted_and_settles_the_old_run_once() {
        let mut listener = Listener::with_default_capacities();
        let mut events = listener.take_events().unwrap();
        let id = faulted_with_reconnect(&mut listener).await;
        let first_run = listener.channels[&id].active_run.as_ref().unwrap().id;
        while events.try_recv().is_ok() {}

        assert!(
            matches!(
                listener.begin_start(id),
                Err(OrchestratorError::IllegalTransition {
                    from: ChannelState::Faulted,
                    ..
                })
            ),
            "a user's Start from Faulted goes through Stopped (§8.5)"
        );
        listener.reconnect_tick().await;
        // The backoff runs on the real clock, which paused time does not move.
        let due = listener.reconnects_due(Instant::now() + Duration::from_secs(1), |_| false);
        assert_eq!(due.len(), 1);
        let opened = listener.begin_reconnect(id).unwrap().open().await;
        let landed = listener.finish_start(opened);
        assert!(landed.is_ok(), "{landed:?}");
        for attempt in due {
            listener.finish_reconnect(attempt, true, Instant::now());
        }
        assert_eq!(listener.state(id), Some(ChannelState::Running));

        let mut seen = Vec::new();
        while let Ok(event) = events.try_recv() {
            seen.push(match event {
                RuntimeEvent::ChannelReconnecting(_, _) => "reconnecting",
                RuntimeEvent::ChannelStarted(_) => "started",
                RuntimeEvent::ChannelReconnected(_) => "reconnected",
                RuntimeEvent::ChannelStopped(_) => "stopped",
                _ => continue,
            });
        }
        assert_eq!(seen, ["reconnecting", "started", "reconnected"]);
        let summary = listener.channels[&id].last_run_summary.clone().unwrap();
        assert_eq!(summary.run_id, first_run);
        assert_eq!(summary.end_reason, RunEndReason::TransportFault);
        assert_ne!(
            listener.channels[&id].active_run.as_ref().unwrap().id,
            first_run
        );
        listener.stop(id).await.unwrap();
    }

    /// A Stop during a reconnect attempt's open withdraws it, and the faulted
    /// run it took along is still settled.
    #[tokio::test(start_paused = true)]
    async fn a_stop_during_a_reconnect_still_settles_the_faulted_run() {
        let mut listener = Listener::with_default_capacities();
        let mut events = listener.take_events().unwrap();
        let id = faulted_with_reconnect(&mut listener).await;
        let first_run = listener.channels[&id].active_run.as_ref().unwrap().id;
        let hold = listener.hold_opens_for_test();
        let reopen = listener.begin_reconnect(id).unwrap();
        assert_eq!(listener.state(id), Some(ChannelState::Starting));
        while events.try_recv().is_ok() {}

        let stop = listener.begin_stop(id).unwrap();
        hold.add_permits(1);
        let drained = stop.drain().await;
        assert_eq!(listener.finish_stop(drained), None);
        assert!(listener.finish_start(reopen.open().await).is_err());
        assert_eq!(listener.state(id), Some(ChannelState::Stopped));
        assert_eq!(started_events(&mut events, id), 0);
        let summary = listener.channels[&id].last_run_summary.clone().unwrap();
        assert_eq!(summary.run_id, first_run);
        assert_eq!(summary.end_reason, RunEndReason::TransportFault);
    }

    /// A Channel that recorded BEFORE under `folder`, dropped and reconnected.
    async fn recorded_across_a_reconnect(
        folder: &std::path::Path,
        settings: crate::config::RawRecordingConfig,
    ) -> (Listener, ChannelId, u16) {
        let mut listener = Listener::with_default_capacities();
        let port = free_port();
        let mut config = named_udp("GPS");
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.bind_address = "127.0.0.1".into();
            udp.port = port;
        }
        config.reconnect = crate::config::ReconnectPolicy { enabled: true };
        config.raw_recording = settings;
        let id = listener.add_channel(checked(config));
        listener.start(id).await.unwrap();
        send_until_recorded(folder, port, b"BEFORE").await;
        drop_and_reopen(&mut listener, id).await;
        (listener, id, port)
    }

    fn free_port() -> u16 {
        std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    async fn drop_and_reopen(listener: &mut Listener, id: ChannelId) {
        listener.channels[&id]
            .faulted
            .store(true, Ordering::Relaxed);
        let ticket = listener.begin_reconnect(id).unwrap();
        listener.finish_start(ticket.open().await).unwrap();
    }

    /// Send `bytes` once, then wait until some `.raw` file in `folder` ends
    /// with them.
    async fn send_until_recorded(folder: &std::path::Path, port: u16, bytes: &[u8]) {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.send_to(bytes, ("127.0.0.1", port)).unwrap();
        for _ in 0..500 {
            if raw_files(folder)
                .iter()
                .any(|(_, held)| held.ends_with(bytes))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("not recorded: {:?}", raw_files(folder));
    }

    fn raw_files(folder: &std::path::Path) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<_> = std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "raw"))
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                (name, std::fs::read(entry.path()).unwrap())
            })
            .collect();
        files.sort();
        files
    }

    fn recording_folder_for_test() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("wd-reconnect-{}", uuid::Uuid::new_v4()))
    }

    /// ADR-121: a reconnect is not a new recording, so no on-exists setting
    /// loses what came before the drop or what comes after it. The user's own
    /// Start is a new recording, and applies the setting again.
    #[tokio::test]
    async fn a_reconnect_continues_the_recording_under_every_overwrite_policy() {
        use crate::record::OverwritePolicy;
        for (policy, rotation) in [
            (OverwritePolicy::Overwrite, FileRotationPolicy::None),
            (OverwritePolicy::Refuse, FileRotationPolicy::None),
            (OverwritePolicy::AppendIfExists, FileRotationPolicy::None),
            (OverwritePolicy::Overwrite, FileRotationPolicy::Hourly),
            (OverwritePolicy::Overwrite, FileRotationPolicy::Daily),
        ] {
            let folder = recording_folder_for_test();
            let destination = match rotation {
                FileRotationPolicy::None => folder.join("one.raw"),
                _ => folder.clone(),
            };
            let settings = crate::config::RawRecordingConfig {
                enabled: true,
                destination: Some(destination),
                overwrite_policy: policy,
                file_rotation: rotation,
                ..Default::default()
            };
            let (mut listener, id, port) = recorded_across_a_reconnect(&folder, settings).await;
            send_until_recorded(&folder, port, b"AFTER").await;
            // Dropping again continues the same recording.
            drop_and_reopen(&mut listener, id).await;
            send_until_recorded(&folder, port, b"AGAIN").await;
            listener.stop(id).await.unwrap();
            // Joined, as the hour can turn between the parts.
            let held: Vec<u8> = raw_files(&folder)
                .into_iter()
                .flat_map(|(_, bytes)| bytes)
                .collect();
            assert_eq!(
                String::from_utf8_lossy(&held),
                "BEFOREAFTERAGAIN",
                "{policy:?} {rotation:?}"
            );

            if policy == OverwritePolicy::Overwrite && rotation == FileRotationPolicy::None {
                listener.start(id).await.unwrap();
                send_until_recorded(&folder, port, b"NEW").await;
                listener.stop(id).await.unwrap();
                assert_eq!(raw_files(&folder), [("one.raw".into(), b"NEW".to_vec())]);
            }
            std::fs::remove_dir_all(folder).unwrap();
        }
    }

    /// ADR-121: a drive that goes at the same moment as the port, as both can
    /// on one USB hub, leaves an empty path. The reconnect must not record
    /// there: only the user's Start may choose a new folder.
    #[tokio::test]
    async fn a_reconnect_waits_for_the_folder_it_was_recording_in() {
        let folder = recording_folder_for_test();
        let away = folder.with_extension("away");
        let settings = crate::config::RawRecordingConfig {
            enabled: true,
            destination: Some(folder.join("one.raw")),
            overwrite_policy: crate::record::OverwritePolicy::AppendIfExists,
            file_rotation: FileRotationPolicy::None,
            ..Default::default()
        };
        // Windows cannot rename a folder with files open in it, so the run is
        // let go of first, as a vanished drive does.
        let (mut listener, id, port) = recorded_across_a_reconnect(&folder, settings).await;
        listener.channels[&id]
            .faulted
            .store(true, Ordering::Relaxed);
        let handle = listener.channels.get_mut(&id).unwrap().handle.take();
        drain_handle(handle).await;
        std::fs::rename(&folder, &away).unwrap();
        let ticket = listener.begin_reconnect(id).unwrap();
        listener.finish_start(ticket.open().await).unwrap();
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.send_to(b"LOST", ("127.0.0.1", port)).unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!folder.exists(), "nothing was made in its place");
        std::fs::rename(&away, &folder).unwrap();
        listener.stop(id).await.unwrap();
        assert_eq!(raw_files(&folder), [("one.raw".into(), b"BEFORE".to_vec())]);
        std::fs::remove_dir_all(folder).unwrap();
    }

    /// A command for the lifecycle model test.
    #[derive(Clone, Debug)]
    enum Step4Command {
        Start(usize),
        Stop(usize),
        /// Let this many held opens go.
        Release(usize),
        /// Let opens and drains run a little, then settle.
        Settle,
        /// Wait out every stop admitted so far and land it.
        Drain,
    }

    fn step4_command() -> impl proptest::strategy::Strategy<Value = Step4Command> {
        use proptest::prelude::*;
        prop_oneof![
            (0..2usize).prop_map(Step4Command::Start),
            (0..2usize).prop_map(Step4Command::Stop),
            (1..3usize).prop_map(Step4Command::Release),
            Just(Step4Command::Settle),
            Just(Step4Command::Drain),
        ]
    }

    /// Acceptance 1, as a model test: random interleavings of Start, Stop,
    /// stuck opens let go, dropped waiters and settling. Each step keeps the
    /// invariants (no handle unless Running or a faulted run; a refused
    /// command changes nothing), and once everything is let go and settled,
    /// each Channel is where its last admitted command put it and no blocked
    /// work is left counted.
    #[test]
    fn step4_random_lifecycles_end_where_their_last_command_put_them() {
        use proptest::prelude::*;
        let config = ProptestConfig {
            cases: 48,
            failure_persistence: None,
            ..ProptestConfig::default()
        };
        proptest!(config, |(commands in proptest::collection::vec(step4_command(), 1..24))| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();
            runtime.block_on(async {
                let mut listener = Listener::with_default_capacities();
                let _ = listener.take_events();
                let hold = listener.hold_opens_for_test();
                let ids = [
                    listener.add_channel(checked(named_udp("A"))),
                    listener.add_channel(checked(named_udp("B"))),
                ];
                let mut wanted = [ChannelState::Stopped; 2];
                let mut stops: Vec<StopTicket> = Vec::new();
                for command in commands {
                    match command {
                        Step4Command::Start(i) => {
                            // Any call first lands what earlier work finished;
                            // settle now so `before` is what the command meets.
                            listener.settle();
                            let before = listener.state(ids[i]);
                            match listener.begin_start(ids[i]) {
                                // Nobody waits: the coordinator lands it.
                                Ok(ticket) => {
                                    prop_assert_eq!(before, Some(ChannelState::Stopped));
                                    wanted[i] = ChannelState::Running;
                                    drop(ticket);
                                }
                                Err(OrchestratorError::IllegalTransition { .. })
                                | Err(OrchestratorError::StillHeld(_)) => {
                                    prop_assert_eq!(listener.state(ids[i]), before);
                                }
                                Err(other) => prop_assert!(false, "unexpected refusal: {other}"),
                            }
                        }
                        Step4Command::Stop(i) => {
                            // Any call first lands what earlier work finished;
                            // settle now so `before` is what the command meets.
                            listener.settle();
                            let before = listener.state(ids[i]);
                            match listener.begin_stop(ids[i]) {
                                Ok(ticket) => {
                                    wanted[i] = ChannelState::Stopped;
                                    stops.push(ticket);
                                }
                                Err(_) => prop_assert_eq!(listener.state(ids[i]), before),
                            }
                        }
                        Step4Command::Release(n) => hold.add_permits(n),
                        Step4Command::Settle => {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                            listener.settle();
                        }
                        Step4Command::Drain => {
                            for ticket in std::mem::take(&mut stops) {
                                let drained = ticket.drain().await;
                                listener.finish_stop(drained);
                            }
                        }
                    }
                    for id in ids {
                        let channel = &listener.channels[&id];
                        let state = channel.effective_state();
                        prop_assert!(
                            channel.handle.is_none()
                                || matches!(state, ChannelState::Running | ChannelState::Faulted),
                            "a handle in {:?}",
                            state
                        );
                    }
                }
                // Let everything go, land every stop, and settle.
                hold.add_permits(64);
                for ticket in stops {
                    let drained = ticket.drain().await;
                    listener.finish_stop(drained);
                }
                for _ in 0..200 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    listener.settle();
                }
                for (i, id) in ids.iter().enumerate() {
                    prop_assert_eq!(listener.state(*id), Some(wanted[i]), "channel {}", i);
                }
                for id in ids {
                    if listener.state(id) == Some(ChannelState::Running) {
                        listener.stop(id).await.unwrap();
                    }
                }
                prop_assert_eq!(listener.blocked_work(), 0);
                Ok(())
            })?;
        });
    }

    // ---- Step 4 cases ported from Codex's entry A ----

    /// From A: an open lands with the configuration it was admitted with,
    /// not one committed while it was opening.
    #[tokio::test]
    async fn an_open_uses_its_accepted_config_when_the_stored_config_changes() {
        use crate::config::schema::RawRecordingConfig;
        use crate::record::OverwritePolicy;

        let mut listener = Listener::with_default_capacities();
        let original = udp_channel();
        let id = listener.add_channel(checked(original.clone()));
        let opening = listener.begin_start(id).unwrap();

        let destination =
            std::env::temp_dir().join(format!("accepted-{}.raw", uuid::Uuid::new_v4()));
        let mut newer = original;
        newer.raw_recording = RawRecordingConfig {
            enabled: true,
            destination: Some(destination.clone()),
            timestamp_enabled: false,
            overwrite_policy: OverwritePolicy::Overwrite,
            file_rotation: FileRotationPolicy::None,
            size_cap: None,
        };
        listener.commit_config(id, checked(newer)).unwrap();

        listener.finish_start(opening.open().await).unwrap();
        assert!(
            listener.snapshot(id).await.unwrap().raw_recording.is_none(),
            "the newer stored config leaked into an already accepted start"
        );
        listener.stop(id).await.unwrap();
        let _ = tokio::fs::remove_file(&destination).await;
        let _ = tokio::fs::remove_file(format!("{}.lock", destination.display())).await;
    }

    /// From A: a successful open's result held across a Stop keeps the
    /// Channel claimed until the result is landed (and refused) or dropped.
    #[tokio::test(start_paused = true)]
    async fn a_successful_open_held_across_stop_keeps_its_resource_claim() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let id = listener.add_channel(checked(udp_channel()));
        let opened = listener.begin_start(id).unwrap().open().await;
        listener.stop(id).await.unwrap();
        assert!(matches!(
            listener.begin_start(id),
            Err(OrchestratorError::StillHeld(_))
        ));
        assert!(listener.finish_start(opened).is_err());
        drop(listener.begin_start(id).unwrap());
    }

    /// From A: a Stop that was incomplete earlier in the session is still in
    /// the shutdown outcome, so the CLI's exit code reports it. (In C an open
    /// that a Stop withdrew closes what it opened itself, so here the open is
    /// held, as a stuck OS call, to make that Stop incomplete.)
    #[tokio::test(start_paused = true)]
    async fn shutdown_keeps_an_earlier_incomplete_open_stop_visible() {
        let mut listener = Listener::with_default_capacities();
        let _ = listener.take_events();
        let _hold = listener.hold_opens_for_test();
        let id = listener.add_channel(checked(udp_channel()));
        let opening = listener.begin_start(id).unwrap();
        listener.stop(id).await.unwrap();
        let outcome = listener.shutdown().await;
        assert!(!outcome.is_complete());
        assert_eq!(outcome.incomplete.len(), 1);
        drop(opening);
    }

    #[tokio::test]
    async fn two_channels_cannot_record_to_one_destination_and_the_channel_stays_running() {
        // §121 / ADR-014: the second recording to the same file is refused by the advisory
        // lock as a *recording* fault — the channel keeps Running (reception is fine), it
        // is not channel-faulted. The lock is the enforcement point (the friendly named
        // pre-check was removed because it wrongly faulted the channel).
        use crate::config::schema::RawRecordingConfig;
        use crate::record::OverwritePolicy;
        let mut dir = std::env::temp_dir();
        dir.push(format!("listener-dest-{}.raw", uuid::Uuid::new_v4()));

        let raw_to = |path: &std::path::Path| RawRecordingConfig {
            enabled: true,
            destination: Some(path.to_path_buf()),
            timestamp_enabled: false,
            overwrite_policy: OverwritePolicy::Overwrite,
            file_rotation: FileRotationPolicy::None,
            size_cap: None,
        };

        let mut listener = Listener::with_default_capacities();
        let mut events = listener.take_events().unwrap();
        let mut first = udp_channel();
        first.name = crate::core::ChannelName::new("First");
        first.raw_recording = raw_to(&dir);
        let first_id = listener.add_channel(checked(first));

        let mut second = udp_channel();
        second.name = crate::core::ChannelName::new("Second");
        second.raw_recording = raw_to(&dir); // same destination
        let second_id = listener.add_channel(checked(second));

        // Both channels start fine (reception runs); the second's recording faults on the
        // lock. The first file opens in its recorder's task, so wait for it to start
        // before starting the second — otherwise either could win the lock.
        listener.start(first_id).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the first recording never started"
            );
            if let Ok(Some(RuntimeEvent::RecordingStarted(id, _))) =
                tokio::time::timeout(Duration::from_millis(200), events.recv()).await
            {
                if id == first_id {
                    break;
                }
            }
        }
        listener.start(second_id).await.unwrap();
        assert_eq!(listener.state(second_id), Some(ChannelState::Running));

        let mut saw_recording_fault = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
                Ok(Some(RuntimeEvent::RecordingFaulted(id, _))) if id == second_id => {
                    saw_recording_fault = true;
                    break;
                }
                Ok(Some(_)) => continue,
                _ => continue,
            }
        }
        assert!(
            saw_recording_fault,
            "the second recording should fault on the destination lock"
        );

        listener.stop(first_id).await.unwrap();
        listener.stop(second_id).await.unwrap();
        let _ = tokio::fs::remove_file(&dir).await;
        let mut lock = dir.clone().into_os_string();
        lock.push(".lock");
        let _ = tokio::fs::remove_file(std::path::PathBuf::from(lock)).await;
    }
}
