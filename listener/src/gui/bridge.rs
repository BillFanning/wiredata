//! The GUI↔runtime bridge (listener ADR-008).
//!
//! A background **driver** task owns the async [`Listener`] and stands between it
//! and the synchronous egui App. The App never touches the runtime directly
//! (AGENTS §5): it sends [`UiCommand`]s and receives [`UiUpdate`]s over channels,
//! and the driver translates commands into `Listener` method calls, forwards the
//! `RuntimeEvent` stream, and pushes periodic [`ChannelSnapshot`]s plus incremental
//! [`StreamDelta`]s (the scrollback bytes — kept out of the snapshot, ADR-011).
//!
//! This module is **egui-free** so it is unit-testable without a display: the only
//! coupling to the UI is an opaque `repaint` callback the driver invokes after
//! pushing an update (the App passes `egui::Context::request_repaint`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use tokio::sync::mpsc::{self, Receiver, Sender};

use crate::config::{
    check_channel, describe_channel_errors, ChannelConfig, CheckedChannel, DataBits, DefaultConfig,
    DisplayConfig, DisplayRecordingConfig, FlowControl, InterfaceConfig, KeptChannel, Parity,
    Profile, RawRecordingConfig, ReconnectPolicy, RetentionConfig, StopBits,
};
use crate::core::{ChannelId, ChannelName, ChannelState, RuntimeEvent};
use crate::runtime::batch::{self, BatchMember, MemberOutcome};
use crate::runtime::lifecycle::Deadline;
use crate::runtime::listener::{Landing, StartTicket};
use crate::runtime::{
    ChannelSnapshot, ChannelStats, DrainedStop, Listener, OrchestratorError, PipelineCapacities,
    ReconnectAttempt, StreamDelta, ViewMark,
};
use crate::transport::udp::UdpMode;
use crate::transport::SerialControlLines;

use super::bind_scope::{local_addresses, LocalAddress};
use super::command_lanes::{command_lanes, CommandReceiver, CommandSender, Received, Seq, Stops};
use super::result_slots::{Outcome, Reliable, Slot, Unowned};

/// The longest one poll round may run before the Channels it has not reached
/// are left for the next round. Each request already waits at most
/// `STATUS_REPLY_WAIT`; this keeps several unresponsive Channels from
/// multiplying that wait. Checked between Channels, so a round can overrun by
/// the requests of the last Channel it started.
const POLL_ROUND_LIMIT: Duration = crate::runtime::channel::POLL_ROUND_LIMIT;

/// How often the driver polls running Channels for a fresh snapshot (the pull
/// surface, ADR-006). 5 Hz is responsive without busy-polling.
const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Clone, Debug, Default)]
struct StreamPollCursor {
    generation: Option<u64>,
    offset: u64,
    /// The Marks the last delta the GUI took held. A caught-up delta returns
    /// the Marks placed at the end of the stream every time, so this tells a
    /// Mark placed while the stream is quiet, such as a quiet-time rule's,
    /// from one already sent.
    marks: Vec<ViewMark>,
}

impl StreamPollCursor {
    /// Whether `delta` holds anything the GUI has not taken: bytes, a new
    /// run, or a Mark it was not sent.
    fn wants(&self, delta: &StreamDelta) -> bool {
        Some(delta.generation) != self.generation
            || !delta.bytes.is_empty()
            || delta.marks.iter().any(|m| !self.marks.contains(m))
    }

    /// The cursor once the GUI has taken `delta`.
    fn past(delta: &StreamDelta) -> Self {
        Self {
            generation: Some(delta.generation),
            offset: delta.end_offset,
            marks: delta.marks.clone(),
        }
    }
}

/// A command from the GUI to the runtime — the GUI's on-the-wire command form, which
/// the driver translates into [`Listener`] calls (the command surface; ADR-012). There
/// is no separate `core::RuntimeCommand` enum. The lifecycle variants map to `Listener`
/// methods; some variants are driver-owned *workflows* over several runtime calls
/// (`StartAll`/`StopAll` iterate, `SaveProfile`/`LoadProfile` gather/swap configs,
/// `Select` just steers polling). The dynamic in-pipeline actions
/// (`SetMatchRuleEnabled`, `MarkNow`, mid-run recording enable/disable) wait on the
/// command channel into `run_channel` (deferred, ADR-008).
#[derive(Debug)]
pub enum UiCommand {
    /// Register a channel from its config; the driver replies with `ChannelAdded`
    /// carrying the minted [`ChannelId`].
    AddChannel(Box<ChannelConfig>),
    Start(ChannelId),
    Stop(ChannelId),
    /// The unified lifecycle command (maps to `Listener::commit_and_start`): optionally
    /// commit `config`, optionally `start`, in one coordinated server-side sequence.
    /// This is how single-channel Start / Retry / "Apply & Restart" all reach the
    /// runtime — one command, no client-side Stop→Reconfigure→Start choreography, and
    /// the Faulted→Stopped→Starting recovery lives in the runtime, not the GUI. The
    /// driver echoes `ChannelReconfigured` when a config was committed.
    CommitAndStart {
        id: ChannelId,
        config: Option<Box<ChannelConfig>>,
        start: bool,
    },
    /// Start a batch of channels (the "Start all" button) in one command instead of a
    /// per-channel command burst that could overflow the bounded command channel. Each
    /// pair is a channel id and the config to start it with (the GUI has already
    /// validated them and filtered out unconfigured / already-running ones). The driver
    /// runs each through the same `commit_and_start` path as the single-channel command.
    StartAll(Vec<(ChannelId, Box<ChannelConfig>)>),
    /// Stop every channel the driver knows about (the "Stop all" button). One command
    /// per click instead of an N-command burst: a burst of per-channel `Stop`s could
    /// overflow the bounded command channel and silently drop some, leaving those
    /// channels' UI views stuck Running. The driver iterates server-side and stops each
    /// that is live (already-Stopped channels are skipped), off the UI thread.
    StopAll,
    /// Remove a channel from the runtime entirely (stops it first if live). Used to
    /// recover from a misconfigured channel (e.g. a bind conflict).
    RemoveChannel(ChannelId),
    /// Rename a stopped channel (§6); a channel in any other state is refused.
    Rename(ChannelId, ChannelName),
    PauseDisplay(ChannelId),
    ResumeDisplay(ChannelId),
    SetRts(ChannelId, bool),
    SetDtr(ChannelId, bool),
    /// Begin (`true`) or stop (`false`) Raw recording on a running channel live,
    /// without a restart (§50.2, ADR-012). Carries the recording settings read from
    /// the editor **at the moment Record was pressed** — destination/overwrite/
    /// rotation/timestamps — so it records to exactly what's on screen, no separate
    /// Apply. The driver arms the running pipeline from these. The outcome shows up in
    /// the next snapshot's recording state.
    SetRecording(ChannelId, bool, Box<RawRecordingConfig>),
    /// Persist a channel's Raw recording **settings** (destination, rotation, overwrite,
    /// "record on start") into the stored config without a restart — Raw recording is a
    /// live field (ADR-012/-013). Keeps the runtime's config current so a profile save
    /// captures the settings; the live recorder is (re)armed separately by `SetRecording`.
    SetRawRecordingConfig(ChannelId, Box<RawRecordingConfig>),
    /// Begin (`true`) or stop (`false`) **Display** recording live (§54, ADR-012) —
    /// `SetRecording`'s sibling, carrying the display settings read from the editor
    /// at click time.
    SetDisplayRecording(ChannelId, bool, Box<DisplayRecordingConfig>),
    /// Persist a channel's Display recording settings into the stored config without
    /// a restart — `SetRawRecordingConfig`'s sibling (ADR-012/-013).
    SetDisplayRecordingConfig(ChannelId, Box<DisplayRecordingConfig>),
    /// Set a channel's reconnect policy live, without a restart (§9.1, ADR-045).
    SetReconnect(ChannelId, ReconnectPolicy),
    /// Update a channel's per-channel view settings in the stored config without a
    /// restart: the display config (mode, font, colors — §78) and the scroll-buffer
    /// `retention` (§87). The viewer renders these GUI-side and the GUI caps its own
    /// scrollback live, so this only keeps the runtime's stored config current — for a
    /// profile save, and so the runtime adopts the retention on the channel's next start.
    SetViewConfig(ChannelId, Box<DisplayConfig>, Box<RetentionConfig>),
    /// Tell the driver which channel is on screen (`None` = none). Only the selected
    /// channel gets a snapshot + incremental stream delta polled; the rest get cheap
    /// stats (ADR-006).
    Select(Option<ChannelId>),
    /// Tell the driver which channels have a pop-out window open (spec §50.4).
    /// Each of them gets the same incremental stream delta the selected channel
    /// gets, whether or not it is selected. The list replaces the previous one;
    /// ids of channels that do not exist are ignored.
    SetPopouts(Vec<ChannelId>),
    /// Save the current workspace (every registered channel's config) to a TOML
    /// profile at `path` (§67–§71). The driver replies with `ProfileSaved` or, on an
    /// I/O/serialization error, `ProfileError`.
    SaveProfile(std::path::PathBuf),
    /// Stop keeping the loaded profile's selected channel that could not load,
    /// so the next save leaves it out.
    ForgetKept(uuid::Uuid),
    /// Replace the current workspace with the profile loaded from `path` (§70): every
    /// existing channel is stopped and removed, then the profile's channels are
    /// registered Stopped (load never starts a channel). The driver emits the usual
    /// `ChannelRemoved`/`ChannelAdded` updates so the UI folds the change, then
    /// `ProfileLoaded`; a load/parse error yields `ProfileError` and leaves the
    /// workspace untouched.
    LoadProfile(std::path::PathBuf),
    /// Check that a registered profile can resume (ADR-045), opening nothing:
    /// see `resume_check`. Answered with `ResumeChecked`.
    CheckResume(std::path::PathBuf),
    /// Resume a registered profile (ADR-045): check it again, load it, and start
    /// every channel. Recordings set to start with their channel begin then.
    /// Answered with `Resumed`, or `ResumeChecked` with why it could not.
    Resume(std::path::PathBuf),
    /// List the host's local addresses for the UDP bind choice (§15). Answered
    /// with `LocalAddresses`.
    ListLocalAddresses,
    /// Discard the workspace and start empty: stop and remove every channel,
    /// emitting the usual `ChannelRemoved` updates so the UI folds the change.
    /// The teardown half of `LoadProfile` with nothing loaded after it.
    NewProfile,
    /// Open Linemon's hidden Channel with this config, or re-open it with a new
    /// one (spec §50.3). The newest config wins.
    LinemonOpen(uuid::Uuid, Box<ChannelConfig>),
    /// Close Linemon's port. The hidden Channel stops; nothing else is touched.
    LinemonClose,
    /// Set RTS on Linemon's open serial port (§161). Ignored when no port is open.
    LinemonSetRts(bool),
    /// Set DTR on Linemon's open serial port (§161). Ignored when no port is open.
    LinemonSetDtr(bool),
    /// Stop all channels and end the driver (the App is closing).
    Shutdown,
}

/// An update from the runtime to the GUI. The App folds these into its view-model
/// ([`AppState`](super::state::AppState)); none of them borrow runtime state — each
/// carries owned data, so a slow UI can never stall reception.
#[derive(Debug)]
pub enum UiUpdate {
    /// A channel was registered: its runtime id, display name, a one-line
    /// connection description (interface + endpoint), and a copy of its config (so
    /// the UI can edit it, e.g. change the port).
    ChannelAdded(ChannelId, String, String, Box<ChannelConfig>),
    /// A channel's configuration changed (§13): its new connection description and
    /// config, so the UI refreshes its editor and details.
    ChannelReconfigured(ChannelId, String, Box<ChannelConfig>),
    /// A channel was renamed (§6): its new display name. Only a stopped channel
    /// is renamed, so nothing else changes.
    ChannelRenamed(ChannelId, String),
    /// A rename was refused (§6, LL-3): the name the channel keeps, and why.
    /// Apart from `ChannelRenamed`, which also echoes a rename that worked,
    /// so only a refusal puts the kept name back in the Name box; an echo
    /// arriving while the user types on must not.
    RenameRefused(ChannelId, String, String),
    /// A channel was removed from the runtime; the UI should drop it.
    ChannelRemoved(ChannelId),
    /// A command on a channel failed (e.g. a Start whose bind hit "address in
    /// use"): the channel id and the error text, so the UI can show the reason.
    ChannelError(ChannelId, String),
    /// A Start the window asked for was cancelled before it could run, by a
    /// Stop sent after it. Sent once per cancelled Start; the Channel's state
    /// is unchanged by it.
    StartCancelled(ChannelId, StartCancelled),
    /// One ordered terminal result for every input of StartAll.
    StartAllFinished(Vec<(ChannelId, MemberOutcome<BatchStartResult>)>),
    /// A forwarded runtime event (the authoritative push surface, ADR-006).
    Event(RuntimeEvent),
    /// A periodic snapshot of the *selected* running channel's small observable
    /// state — diagnostics, matches, view pause, recording (the pull surface). The
    /// stream bytes ride the separate `StreamDelta` channel, not this.
    Snapshot(ChannelId, Box<ChannelSnapshot>),
    /// Periodic cheap liveness stats for a running channel, polled for *every*
    /// channel to keep per-tab health current (no scrollback cloning).
    Stats(ChannelId, Box<ChannelStats>),
    /// Current serial control/status lines for a running serial channel (§161),
    /// polled alongside snapshots.
    ControlLines(ChannelId, SerialControlLines),
    /// Incremental stream scrollback for the *selected* channel (§87, ADR-009):
    /// only the bytes new since the GUI's cursor, so the driver never re-ships the
    /// whole retained buffer (up to the 256 KB scroll cap) each poll. The App
    /// appends them to its live view.
    StreamDelta(ChannelId, Box<StreamDelta>),
    /// The workspace was saved to a profile file (the path, for a confirmation).
    ProfileSaved(std::path::PathBuf),
    /// Whether a Save would write something other than the profile as last
    /// loaded or saved (§67). Checked every poll round and sent when it
    /// changes; a dropped one is sent again the next round.
    Unsaved(bool),
    /// A profile was loaded (its name); the channel set has been replaced via the
    /// preceding `ChannelRemoved`/`ChannelAdded` updates.
    ProfileLoaded(String),
    /// A profile save or load failed; carries a human-readable reason. The current
    /// workspace is unchanged.
    ProfileError(String),
    /// A channel or import notice, not a failed profile operation.
    WorkspaceNotice(String),
    /// New has completed teardown and cleared the workspace.
    ProfileNew,
    /// The loaded profile's channels that could not load, by name and why, in
    /// the order a save writes them back (§71). Empty once none are left.
    KeptChannels(Vec<(String, String, uuid::Uuid)>),
    /// Whether a registered profile can resume: its name, or why not (ADR-045).
    ResumeChecked(std::path::PathBuf, Result<String, String>),
    /// A registered profile resumed, at this time (ADR-045).
    Resumed(String, std::time::SystemTime),
    /// The host's local addresses, or why the OS could not list them (§15).
    LocalAddresses(Result<Vec<LocalAddress>, String>),
    /// Something about Linemon's hidden Channel (spec §50.3).
    Linemon(uuid::Uuid, LinemonUpdate),
}

/// Terminal status of a batch member that was not cancelled.
#[derive(Debug, PartialEq, Eq)]
pub enum BatchStartResult {
    Started,
    Failed(String),
}

/// Why a Start was cancelled before it ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartCancelled {
    /// A Stop for its Channel, or Stop all, was sent after it.
    ByStop,
}

/// An update about Linemon's hidden Channel. It never appears as an ordinary
/// Channel update, so the main window's model never sees it.
#[derive(Debug)]
pub enum LinemonUpdate {
    /// New bytes of the stream (the same incremental delta a Channel's view gets).
    Stream(Box<StreamDelta>),
    /// The hidden Channel's snapshot: its state, totals and diagnostics.
    Snapshot(Box<ChannelSnapshot>),
    /// Opening or re-opening failed; the reason, as a sentence for the window.
    Error(String),
    /// The command was refused before reaching the device.
    LineNotSent(&'static str),
    /// The open serial port's live control lines (§161).
    ControlLines(SerialControlLines),
}

impl UiUpdate {
    /// Whether this update rides the bounded best-effort lane. Telemetry and
    /// every runtime event are periodic; only structural results, which
    /// nothing re-sends, ride the reliable lane (see [`update_lanes`]).
    ///
    /// A runtime event is periodic so that it keeps its order relative to the
    /// snapshots and stats around it, and so that no autonomous source can
    /// fill the unbounded lane. Dropping one under a full queue costs only
    /// lateness: the next poll carries the Channel's state, totals, timing
    /// and recording state, and the stream delta's generation tells the GUI a
    /// new run began. What a dropped event cannot restore is the one-off
    /// notice `RecordingFaulted` raises, whose reason stays in the Channel's
    /// diagnostics.
    ///
    /// The match is exhaustive, so a new update must be classified to compile.
    pub fn is_periodic(&self) -> bool {
        match self {
            Self::Snapshot(..)
            | Self::Stats(..)
            | Self::ControlLines(..)
            | Self::StreamDelta(..)
            | Self::Unsaved(_)
            | Self::Linemon(
                _,
                LinemonUpdate::Stream(_)
                | LinemonUpdate::Snapshot(_)
                | LinemonUpdate::ControlLines(_),
            )
            | Self::Event(_) => true,
            Self::ChannelAdded(..)
            | Self::ChannelReconfigured(..)
            | Self::ChannelRenamed(..)
            | Self::RenameRefused(..)
            | Self::ChannelRemoved(_)
            | Self::ChannelError(..)
            | Self::StartCancelled(..)
            | Self::StartAllFinished(..)
            | Self::ProfileSaved(_)
            | Self::ProfileLoaded(_)
            | Self::WorkspaceNotice(_)
            | Self::ProfileNew
            | Self::ProfileError(_)
            | Self::KeptChannels(_)
            | Self::ResumeChecked(..)
            | Self::Resumed(..)
            | Self::LocalAddresses(_)
            | Self::Linemon(_, LinemonUpdate::Error(_) | LinemonUpdate::LineNotSent(_)) => false,
        }
    }
}

/// The driver's end of the update lanes made by [`update_lanes`].
pub struct UpdateSender {
    periodic: Sender<UiUpdate>,
    reliable: mpsc::UnboundedSender<Reliable>,
    unowned: std::sync::Arc<Unowned>,
}

impl UpdateSender {
    /// Queue one update on the lane its [`UiUpdate::is_periodic`] names. Never
    /// blocks. A structural result goes out as one of `owner`'s results; with
    /// no owner it is an error kept as the newest for its Channel (see
    /// [`result_slots`](super::result_slots)). Returns whether the update was
    /// queued: a periodic update is dropped when its bounded lane is full,
    /// and a structural result only when the receiver has gone.
    fn send(&self, update: UiUpdate, owner: Option<&Outcome>) -> bool {
        if update.is_periodic() {
            return self.periodic.try_send(update).is_ok();
        }
        if let Some(owner) = owner {
            return owner.send(update);
        }
        match self.unowned.keep(update) {
            Ok(()) => !self.reliable.is_closed(),
            Err(update) => {
                // Every other structural result belongs to a command, so
                // this is a driver bug: tests stop on it.
                debug_assert!(false, "a structural result with no command: {update:?}");
                drop_unowned(&update)
            }
        }
    }

    /// The outcome of a command holding `slot`.
    fn outcome(&self, slot: Option<Slot>) -> Outcome {
        Outcome::new(slot, self.reliable.clone())
    }

    /// Forget a removed Channel's unread unowned error.
    fn forget(&self, id: ChannelId) {
        self.unowned.forget(id);
    }

    /// Send as a command no slot limits would (tests only).
    #[cfg(test)]
    fn send_test(&self, update: UiUpdate) -> bool {
        self.send(update, Some(&self.outcome(None)))
    }
}

/// What becomes of a structural result no command owns that is not an
/// error: it is logged and dropped. Sending it would put it on the reliable
/// lane with no slot behind it, outside the lane's bound. Reaching here is a
/// broken invariant, not an outcome: the update is lost, and no legitimate
/// command path comes here. Returns `false`, as nothing was queued.
fn drop_unowned(update: &UiUpdate) -> bool {
    tracing::error!(
        "a window update that no command owns was dropped; this is a driver bug: {update:?}"
    );
    false
}

/// The GUI's end of the update lanes made by [`update_lanes`].
pub struct UpdateReceiver {
    periodic: Receiver<UiUpdate>,
    reliable: mpsc::UnboundedReceiver<Reliable>,
    unowned: std::sync::Arc<Unowned>,
}

impl UpdateReceiver {
    /// The next update without waiting. Every structural result queued is
    /// returned before any periodic update, each lane in the order it was sent,
    /// so telemetry never arrives ahead of the channel it describes. Reading
    /// past a command's last result frees its slot.
    pub fn try_recv(&mut self) -> Result<UiUpdate, mpsc::error::TryRecvError> {
        if let Some(update) = self.try_structural() {
            return Ok(update);
        }
        self.periodic.try_recv()
    }

    /// The next structural result, or unowned error, without waiting.
    fn try_structural(&mut self) -> Option<UiUpdate> {
        while let Ok(reliable) = self.reliable.try_recv() {
            match reliable {
                Reliable::Update(update) => return Some(update),
                // Its command's results are all read: the slot is free.
                Reliable::Done(_slot) => {}
            }
        }
        self.unowned.take()
    }

    /// The next update, waiting for one; `None` once the driver is gone and
    /// both lanes are empty. Ordered as [`try_recv`](Self::try_recv).
    pub async fn recv(&mut self) -> Option<UiUpdate> {
        loop {
            if let Some(update) = self.try_structural() {
                return Some(update);
            }
            let unowned = std::sync::Arc::clone(&self.unowned);
            tokio::select! {
                biased;
                Some(reliable) = self.reliable.recv() => match reliable {
                    Reliable::Update(update) => return Some(update),
                    Reliable::Done(_slot) => {}
                },
                () = unowned.arrived() => {}
                update = self.periodic.recv() => return update,
            }
        }
    }
}

/// Make the lanes between the driver and the GUI.
///
/// The periodic lane holds `periodic_capacity` updates and drops what does not
/// fit: the next poll sends fresh telemetry anyway. Runtime events ride this
/// lane too, so they stay in order with the telemetry they precede. The
/// reliable lane never drops, because structural results are not re-sent and
/// the GUI cannot rebuild a missing one. It is bounded by the commands'
/// result slots, not by its own capacity: every structural result belongs to
/// a command holding a slot until the GUI has read past it, and an error no
/// command owns is kept only as the newest for its Channel (see
/// [`result_slots`](super::result_slots)).
pub fn update_lanes(periodic_capacity: usize) -> (UpdateSender, UpdateReceiver) {
    let (periodic_tx, periodic_rx) = mpsc::channel(periodic_capacity);
    let (reliable_tx, reliable_rx) = mpsc::unbounded_channel();
    let unowned = std::sync::Arc::new(Unowned::default());
    (
        UpdateSender {
            periodic: periodic_tx,
            reliable: reliable_tx,
            unowned: std::sync::Arc::clone(&unowned),
        },
        UpdateReceiver {
            periodic: periodic_rx,
            reliable: reliable_rx,
            unowned,
        },
    )
}

/// Run file work on the blocking pool and await it, so a slow disk or network
/// share occupies a blocking thread and not an async worker. A panic in the
/// work comes back as an error message.
async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    #[expect(
        clippy::disallowed_methods,
        reason = "awaited here; a panic comes back as an error message"
    )]
    let task = tokio::task::spawn_blocking(work);
    task.await
        .map_err(|err| format!("the file work did not finish: {err}"))
}

type ResumePins = std::collections::BTreeMap<String, Vec<(std::path::PathBuf, uuid::Uuid)>>;
type ResumeResult = Result<(Profile, Vec<String>, ResumePins), String>;

/// Whether a registered profile can resume (ADR-045). It must still be where it
/// was registered, load, and have only valid channels; and every folder a
/// channel can record to automatically must carry its destination marker
/// (ADR-043) — without it the folder may be on a different disk, such as an
/// empty mount point whose drive is not plugged in. Only reads files.
pub(crate) fn resume_check(path: &std::path::Path) -> ResumeResult {
    if !path.is_file() {
        return Err(format!("{} is no longer there", path.display()));
    }
    let (profile, warnings) = Profile::load_with_warnings(path)
        .map_err(|err| format!("{} does not load: {err}", path.display()))?;
    let checked = profile.clone().check_channels();
    let invalid: Vec<String> = checked
        .iter()
        .filter_map(|result| result.as_ref().err())
        .map(|skipped| {
            format!(
                "\"{}\": {}",
                skipped.name,
                describe_channel_errors(&skipped.errors)
            )
        })
        .collect();
    if !invalid.is_empty() {
        return Err(format!(
            "{} has invalid channels:\n{}",
            path.display(),
            invalid.join("\n")
        ));
    }
    use crate::config::{MatchAction, RecordControl, RecordTarget};
    let mut pins = ResumePins::new();
    for checked in checked.into_iter().flatten() {
        let channel = checked.get();
        let raw = &channel.raw_recording;
        let display = &channel.display_recording;
        let armed = |tap| {
            channel
                .match_rules
                .iter()
                .filter(|rule| rule.enabled)
                .flat_map(|rule| &rule.actions)
                .any(|action| {
                    matches!(action,
                    MatchAction::Record {target, control: RecordControl::Begin}
                    if *target == tap || *target == RecordTarget::Both)
                })
        };
        for (needed, destination, rotation) in [
            (
                raw.enabled || armed(RecordTarget::Raw),
                &raw.destination,
                raw.file_rotation,
            ),
            (
                display.enabled || armed(RecordTarget::Display),
                &display.destination,
                display.file_rotation,
            ),
        ] {
            if !needed {
                continue;
            }
            let dest = destination
                .as_ref()
                .ok_or_else(|| format!("{} has no recording destination", channel.name.as_str()))?;
            let folder = crate::record::recording_folder(dest, rotation);
            let id = crate::record::segments::read_marker(&folder).map_err(|e| {
                format!(
                    "channel {} records to {}, which has no {} marker with a valid identity: {e}",
                    channel.name.as_str(),
                    folder.display(),
                    crate::record::DESTINATION_MARKER
                )
            })?;
            pins.entry(channel.name.as_str().to_owned())
                .or_default()
                .push((folder, id));
        }
    }
    Ok((profile, warnings, pins))
}

/// A one-line, human-readable description of a channel's interface and endpoint,
/// for the connection-details line in the UI.
fn describe_interface(config: &ChannelConfig) -> String {
    match &config.interface {
        InterfaceConfig::Udp(udp) => {
            let mode = match udp.mode {
                UdpMode::Unicast => "unicast",
                UdpMode::Broadcast => "broadcast",
                UdpMode::Multicast => "multicast",
            };
            // As talker writes it: the mode, then the address and port. The
            // header's hover says who can reach the address (§15, ADR-047).
            format!("UDP {mode} {}:{}", udp.bind_address, udp.port)
        }
        InterfaceConfig::Serial(serial) => {
            // Conventional serial notation — `9600,8,N,1` — so the line reads
            // the way the settings are written down and spoken, rather than
            // spelling out one term and omitting the rest.
            let data = match serial.data_bits {
                DataBits::Five => 5,
                DataBits::Six => 6,
                DataBits::Seven => 7,
                DataBits::Eight => 8,
            };
            let parity = match serial.parity {
                Parity::None => "N",
                Parity::Even => "E",
                Parity::Odd => "O",
                Parity::Mark => "M",
                Parity::Space => "S",
            };
            let stop = match serial.stop_bits {
                StopBits::One => "1",
                StopBits::OnePointFive => "1.5",
                StopBits::Two => "2",
            };
            let flow = match serial.flow_control {
                FlowControl::None => "None",
                FlowControl::XonXoff => "XON/XOFF",
                FlowControl::RtsCts => "RTS/CTS",
            };
            format!(
                "Serial: {} {},{data},{parity},{stop} flow:{flow}",
                serial.port, serial.baud_rate,
            )
        }
    }
}

/// Derive a profile name from its file path: the file stem, or a fallback. The
/// schema requires a `name`; the filename is the natural default for a Save.
fn profile_name_from_path(path: &std::path::Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "workspace".to_string())
}

/// The background driver: owns the `Listener`, drains commands, forwards events,
/// and polls snapshots. Built by [`spawn`]; runs until `Shutdown` or the command
/// channel closes (the App dropped its sender).
/// One step of a Channel's lifecycle work in the driver (ADR-052). A Channel
/// runs its steps one at a time, in order; an interface open or a stop's drain
/// runs off the loop, so every other readout keeps updating meanwhile.
enum Step {
    BatchCommit {
        checked: Box<CheckedChannel>,
        member: BatchMember<BatchStartResult>,
        cancelled: bool,
    },
    BatchStart(BatchMember<BatchStartResult>),
    /// Start; `report` says whether a failure is shown on the Channel. A
    /// reconnect attempt's is not: its reconnect status says it.
    Start {
        report: bool,
    },
    /// Stop a Starting, Running or Faulted Channel; nothing otherwise.
    StopIfLive,
    /// Bring the Channel up unless it is Running, stopping a Faulted one
    /// first (§8.5).
    StartIfDown,
    /// Adopt a configuration (§13) and echo it to the UI.
    Commit(Box<CheckedChannel>),
    /// Drop the Channel from the runtime and the UI.
    Remove,
    /// Reopen a Faulted Channel for a reconnect attempt (§9.1).
    Reopen,
    /// Record how a reconnect attempt went (§9.1).
    Reconnected(Box<ReconnectAttempt>),
}

/// What Linemon's window last asked of its hidden Channel (spec §50.3).
enum LinemonRequest {
    /// Run on this config.
    Open(uuid::Uuid, Box<ChannelConfig>),
    /// Stop.
    Close,
}

/// Linemon's hidden Channel. It is registered with the runtime but never in
/// the driver's `channels`, so nothing that walks the user's Channels reaches
/// it, and everything about it goes out as [`UiUpdate::Linemon`].
struct LinemonChannel {
    id: ChannelId,
    request: uuid::Uuid,
    confirmed: bool,
    /// The window wants the port open. Polling and error reports follow it.
    open: bool,
    /// The newest request that arrived while a step of the hidden Channel was
    /// in flight. It replaces any older one and runs when the Channel's steps
    /// are done, so a burst of changes ends on the last without queueing the
    /// ones between.
    waiting: Option<LinemonRequest>,
    /// Where the window's stream is up to.
    cursor: StreamPollCursor,
}

/// The name the hidden Channel has in the runtime. The runtime does not check
/// names for uniqueness, so a user Channel of the same name cannot collide.
pub(super) const LINEMON_CHANNEL_NAME: &str = "Linemon";

/// `config` as Linemon's hidden Channel runs it: named for Linemon, and with
/// no recording, since Linemon is never a recording (spec §50.3).
fn linemon_config(mut config: ChannelConfig) -> ChannelConfig {
    config.name = ChannelName::new(LINEMON_CHANNEL_NAME);
    config.raw_recording.enabled = false;
    config.display_recording.enabled = false;
    config
}

/// The Channel a runtime event is about.
fn event_channel(event: &RuntimeEvent) -> ChannelId {
    match event {
        RuntimeEvent::ChannelStarted(id)
        | RuntimeEvent::ChannelStopped(id)
        | RuntimeEvent::ChannelFaulted(id)
        | RuntimeEvent::RecordingFaulted(id, _)
        | RuntimeEvent::RecordingStarted(id, _)
        | RuntimeEvent::WarningRaised(id)
        | RuntimeEvent::ReceptionStalled(id, _)
        | RuntimeEvent::ReceptionResumed(id, _)
        | RuntimeEvent::ControlLinesChanged(id)
        | RuntimeEvent::ChannelReconnecting(id, _)
        | RuntimeEvent::ChannelReconnected(id)
        | RuntimeEvent::MatchTriggered(id, _) => *id,
    }
}

/// A queued step, and the command it belongs to (see
/// [`result_slots`](super::result_slots)); `None` for work no command owns,
/// such as a Stop or a reconnect attempt.
struct Queued {
    step: Step,
    owner: Option<Outcome>,
}

/// A Channel's queued steps, and how its last step off the loop went.
#[derive(Default)]
struct ChannelSteps {
    batch: Option<BatchMember<BatchStartResult>>,
    queue: VecDeque<Queued>,
    /// The command that owns the open or drain the queue waits for.
    owner: Option<Outcome>,
    /// The operation id of the open the queue waits for. An open a Stop
    /// withdrew is no longer waited for: its result, whenever it comes, is
    /// landed (so what it opened is closed) and is otherwise not news.
    opening: Option<u64>,
    /// A stop's drain is out; the queue waits for it.
    draining: bool,
    /// Whether the running start's failure is shown on the Channel.
    report: bool,
    /// Whether the last start reached Running.
    started: bool,
}

impl ChannelSteps {
    /// A step is running off the loop; the queue waits for it.
    fn running(&self) -> bool {
        self.opening.is_some() || self.draining
    }
}

/// Forward a start's result to the driver's loop, off the loop. The task
/// holds nothing but the result's [`Landing`], which hands an untaken result
/// to the coordinator if this task or the driver goes first; so the driver
/// keeps no handle to it and never aborts it.
fn forward_open(ticket: StartTicket, done: mpsc::UnboundedSender<StepDone>) {
    #[expect(
        clippy::disallowed_methods,
        reason = "owner: the Landing, which hands an untaken result to the coordinator; the driver never aborts it"
    )]
    tokio::spawn(async move {
        let _ = done.send(StepDone::Opened(Box::new(ticket.landing().await)));
    });
}

/// What a step running off the loop sends back when it finishes.
enum StepDone {
    Batch(
        Vec<(ChannelId, MemberOutcome<BatchStartResult>)>,
        Option<Outcome>,
    ),
    /// A start's result, still in its landing until `on_done` lands it: a
    /// result dropped on the way (the driver gone) goes to the coordinator.
    Opened(Box<Landing>),
    Drained(Box<DrainedStop>),
    /// Profile file work finished (see [`ProfileWork`]).
    Profile(Box<ProfileDone>),
}

/// What a Save writes: each Channel's settings, in order, and the channels
/// kept aside because they could not load (§67, §71).
#[derive(Clone, Debug, Default, PartialEq)]
struct SavedForm {
    channels: Vec<ChannelConfig>,
    kept: Vec<KeptChannel>,
}

impl SavedForm {
    fn of(profile: &Profile) -> Self {
        Self {
            channels: profile.channels.clone(),
            kept: profile.kept.clone(),
        }
    }
}

/// Profile file work, run off the loop so a slow or hung disk or network share
/// cannot hold the driver. One piece runs at a time, in the order the commands
/// came; a command issued while one is outstanding waits behind it. The loop
/// keeps serving every other command meanwhile, so a Channel's state may change
/// before the work lands.
enum ProfileWork {
    /// Write the Channel configs gathered when the command was issued.
    Save {
        path: std::path::PathBuf,
        profile: Box<Profile>,
    },
    Load {
        path: std::path::PathBuf,
    },
    CheckResume {
        path: std::path::PathBuf,
    },
    Resume {
        path: std::path::PathBuf,
    },
}

/// One entry of the profile queue, taken in the order the window asked.
enum ProfileTurn {
    /// File work, run off the loop.
    Run(ProfileWork),
    /// A Save. When its turn comes, every Load asked before it has read its
    /// file and queued its workspace change, so it joins the workspace queue
    /// behind them and gathers what they leave (LG-4).
    Save(std::path::PathBuf),
}

type LoadedProfile = Result<(Profile, Vec<String>), String>;

/// What finished [`ProfileWork`] hands back to the loop.
enum ProfileDone {
    Saved {
        path: std::path::PathBuf,
        /// What was written, or why nothing was.
        result: Result<SavedForm, String>,
    },
    Loaded(LoadedProfile),
    Checked {
        path: std::path::PathBuf,
        result: Result<(String, ResumePins), String>,
    },
    ResumeRead {
        path: std::path::PathBuf,
        result: ResumeResult,
    },
}

/// What lost profile work lands as, given why it was lost.
type LostProfileWork = Box<dyn FnOnce(String) -> ProfileDone + Send>;

impl ProfileWork {
    /// What this work lands as if its task is lost: the same kind of result,
    /// failed for the reason given.
    fn lost(&self) -> LostProfileWork {
        match self {
            Self::Save { path, .. } => {
                let path = path.clone();
                Box::new(move |why| ProfileDone::Saved {
                    path,
                    result: Err(why),
                })
            }
            Self::Load { .. } => Box::new(|why| ProfileDone::Loaded(Err(why))),
            Self::CheckResume { path } => {
                let path = path.clone();
                Box::new(move |why| ProfileDone::Checked {
                    path,
                    result: Err(why),
                })
            }
            Self::Resume { path } => {
                let path = path.clone();
                Box::new(move |why| ProfileDone::ResumeRead {
                    path,
                    result: Err(why),
                })
            }
        }
    }

    /// Do the file work, on the blocking pool. `before_files` runs first on that
    /// thread (tests use it to hold the work).
    async fn run(self, before_files: FileHook) -> ProfileDone {
        let hold = move || {
            if let Some(hook) = before_files {
                hook();
            }
        };
        match self {
            Self::Save { path, profile } => {
                let saving = path.clone();
                let written = SavedForm::of(&profile);
                let result = run_blocking(move || {
                    hold();
                    profile.save(&saving).map_err(|err| err.to_string())
                })
                .await
                .and_then(|saved| saved)
                .map(|()| written);
                ProfileDone::Saved { path, result }
            }
            Self::Load { path } => ProfileDone::Loaded(
                run_blocking(move || {
                    hold();
                    Profile::load_with_warnings(&path).map_err(|err| err.to_string())
                })
                .await
                .and_then(|loaded| loaded),
            ),
            Self::CheckResume { path } => {
                let checking = path.clone();
                let result = run_blocking(move || {
                    hold();
                    resume_check(&checking)
                })
                .await
                .and_then(|checked| checked)
                .map(|(profile, _, pins)| (profile.name, pins));
                ProfileDone::Checked { path, result }
            }
            Self::Resume { path } => {
                let checking = path.clone();
                let result = run_blocking(move || {
                    hold();
                    resume_check(&checking)
                })
                .await
                .and_then(|checked| checked);
                ProfileDone::ResumeRead { path, result }
            }
        }
    }
}

/// Runs on the blocking thread before any profile file is touched. Always
/// `None` outside tests.
type FileHook = Option<std::sync::Arc<dyn Fn() + Send + Sync>>;

/// Where each poll round starts, so that Channels left unreached by one round
/// are the first of the next.
#[derive(Default)]
struct PollRotation {
    /// Where the next round starts.
    next: usize,
    /// Where this round started, and how many Channels it has visited.
    start: usize,
    visited: usize,
}

impl PollRotation {
    /// Begin a round over `len` Channels, from where the last round stopped.
    fn begin(&mut self, len: usize) {
        self.start = if len == 0 { 0 } else { self.next % len };
        self.visited = 0;
    }

    /// The next Channel to visit in this round, or `None` when the round is
    /// over: every Channel visited, or `limit` passed since `began`, in which
    /// case the next round starts with the first Channel not visited. At least
    /// one Channel is visited per round, so a round always makes progress.
    fn next_in_round(
        &mut self,
        ids: &[ChannelId],
        began: tokio::time::Instant,
        limit: Duration,
    ) -> Option<ChannelId> {
        if ids.is_empty() {
            return None;
        }
        if self.visited >= ids.len() {
            self.next = 0;
            return None;
        }
        let at = (self.start + self.visited) % ids.len();
        if self.visited > 0 && began.elapsed() >= limit {
            self.next = at;
            return None;
        }
        self.visited += 1;
        Some(ids[at])
    }
}

/// A workspace change, made once no Channel has steps left (ADR-052).
enum WorkspaceStep {
    /// Forget the selection and the stream cursors.
    Clear { new_profile: bool },
    /// Register a profile's Channels, and start them for a resume.
    Load {
        profile: Box<Profile>,
        /// What loading the file had to give up (see `Profile::load_with_warnings`).
        warnings: Vec<String>,
        pins: Option<ResumePins>,
    },
    /// Announce a resume, after the runtime events of its starts.
    Resumed(String),
    /// Write the workspace to this path. Queued like the other changes, so it
    /// saves what was asked before it, such as an Apply still waiting behind
    /// a slow open (LG-4).
    Save(std::path::PathBuf),
}

pub struct Driver {
    listener: Listener,
    /// The loaded profile's channels that could not load, which a save writes
    /// back unchanged until they are removed (§71).
    kept: Vec<(uuid::Uuid, KeptChannel)>,
    /// What a Save would have written when the profile was last loaded or
    /// saved; empty after New and at launch.
    saved: SavedForm,
    /// The unsaved flag the window last took, `None` until it took one.
    unsaved_told: Option<bool>,
    events: Receiver<RuntimeEvent>,
    commands: CommandReceiver,
    /// The newest Stop sent for each Channel, and the newest Stop all: a
    /// Start sent before either is cancelled, not run.
    stopped_at: HashMap<ChannelId, Seq>,
    all_stopped_at: Seq,
    updates: UpdateSender,
    repaint: Box<dyn Fn() + Send>,
    /// Channels registered so far, polled for stats.
    channels: Vec<ChannelId>,
    /// The channel currently on screen; only this one gets a snapshot + stream delta
    /// polled (the rest get cheap stats).
    selected: Option<ChannelId>,
    /// Channels with a pop-out window open (spec §50.4). Like the selected
    /// channel they get a stream delta each poll, and they keep the cheap stats.
    popouts: HashSet<ChannelId>,
    /// Per-channel live stream cursors (§87, ADR-009). Preserving these across
    /// selection changes avoids re-shipping the retained window whenever the user
    /// revisits a tab. Generation changes still force a reliable run reset.
    stream_cursors: HashMap<ChannelId, StreamPollCursor>,
    /// Each Channel's queued lifecycle steps (ADR-052).
    steps: HashMap<ChannelId, ChannelSteps>,
    /// Workspace changes waiting for every Channel's steps to finish, each
    /// with the command it belongs to.
    workspace: VecDeque<(WorkspaceStep, Option<Outcome>)>,
    /// The command whose work is being done now, which owns what it queues
    /// and the structural results it sends (see
    /// [`result_slots`](super::result_slots)).
    owner: Option<Outcome>,
    /// Steps running off the loop report here. Unbounded, because each Channel
    /// has at most one step running.
    done_tx: mpsc::UnboundedSender<StepDone>,
    done_rx: mpsc::UnboundedReceiver<StepDone>,
    /// Profile file work waiting its turn behind the piece running now, each
    /// with the command it belongs to.
    checked_pins: Option<ResumePins>,
    profile_work: VecDeque<(ProfileTurn, Option<Outcome>)>,
    /// A piece of profile file work is running off the loop. It is not a
    /// Channel step: Shutdown does not wait for it.
    profile_running: bool,
    /// Only the latest accepted replacement can install a file result.
    workspace_epoch: u64,
    reading_epoch: Option<u64>,
    stale_save: bool,
    /// The command that owns the piece running now.
    profile_owner: Option<Outcome>,
    /// Where the next status poll round starts.
    poll_rotation: PollRotation,
    /// Linemon's hidden Channel, once the window has opened it.
    linemon: Option<LinemonChannel>,
    /// Held by the profile file work before it touches a file (tests only).
    #[cfg(test)]
    file_hook: FileHook,
    /// Makes the next stop's waiting task panic (tests only).
    #[cfg(test)]
    fail_stop_waiter: bool,
    /// Makes the next profile work's task panic (tests only).
    #[cfg(test)]
    fail_profile_task: bool,
}

impl Driver {
    /// Build a driver over an already-constructed `Listener` whose event stream has
    /// been taken. (`spawn` does this for the real GUI; tests build it directly.)
    pub fn new(
        listener: Listener,
        events: Receiver<RuntimeEvent>,
        commands: CommandReceiver,
        updates: UpdateSender,
        repaint: Box<dyn Fn() + Send>,
    ) -> Self {
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        Self {
            listener,
            kept: Vec::new(),
            saved: SavedForm::default(),
            unsaved_told: None,
            events,
            commands,
            stopped_at: HashMap::new(),
            all_stopped_at: Seq::default(),
            updates,
            repaint,
            channels: Vec::new(),
            selected: None,
            popouts: HashSet::new(),
            stream_cursors: HashMap::new(),
            steps: HashMap::new(),
            workspace: VecDeque::new(),
            owner: None,
            done_tx,
            done_rx,
            checked_pins: None,
            profile_work: VecDeque::new(),
            profile_running: false,
            workspace_epoch: 0,
            reading_epoch: None,
            stale_save: false,
            profile_owner: None,
            poll_rotation: PollRotation::default(),
            linemon: None,
            #[cfg(test)]
            file_hook: None,
            #[cfg(test)]
            fail_stop_waiter: false,
            #[cfg(test)]
            fail_profile_task: false,
        }
    }

    fn file_hook(&self) -> FileHook {
        #[cfg(test)]
        {
            self.file_hook.clone()
        }
        #[cfg(not(test))]
        {
            None
        }
    }

    /// Run until shutdown. Drains commands, forwards events, and on a timer polls
    /// each known channel for a snapshot and ticks auto-reconnect.
    pub async fn run(mut self) {
        let mut snapshot_tick = tokio::time::interval(SNAPSHOT_INTERVAL);
        snapshot_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut reconnect_tick = tokio::time::interval(crate::retry::RECONNECT_CHECK_EVERY);
        reconnect_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut events_open = true;

        loop {
            tokio::select! {
                received = self.commands.recv() => match received {
                    Some(Received::Stops(stops)) => {
                        if !self.take_stops(stops) {
                            break; // Shutdown
                        }
                    }
                    Some(Received::Command(seq, cmd, slot)) => {
                        if !self.handle_sent(seq, cmd, Some(slot)).await {
                            break; // Shutdown
                        }
                    }
                    None => break, // the App dropped its command sender — close down
                },
                ev = self.events.recv(), if events_open => match ev {
                    Some(ev) => self.forward_event(ev),
                    None => events_open = false, // stream closed; keep serving commands
                },
                Some(done) = self.done_rx.recv() => self.on_done(done),
                _ = snapshot_tick.tick() => self.poll_snapshots().await,
                _ = reconnect_tick.tick() => self.queue_reconnects(),
            }
            self.pump().await;
        }

        // The App is gone (or asked to shut down): let what is opening or
        // draining land, then stop every channel cleanly.
        let deadline = Deadline::after(Listener::STOP_GRACE);
        self.finish_in_flight(deadline).await;
        self.listener.shutdown_by(deadline).await;
    }

    /// Queue `steps` for a Channel, after any it already has (ADR-052), as
    /// work of the command being handled.
    fn queue(&mut self, id: ChannelId, steps: impl IntoIterator<Item = Step>) {
        let owned = self.owned(steps);
        self.steps.entry(id).or_default().queue.extend(owned);
    }

    /// `steps` as work of the command being handled.
    fn owned(&self, steps: impl IntoIterator<Item = Step>) -> Vec<Queued> {
        steps
            .into_iter()
            .map(|step| Queued {
                step,
                owner: self.owner.clone(),
            })
            .collect()
    }

    /// A Stop does not wait behind a start (core redesign step 4): starts
    /// still queued for the Channel are dropped, an open already out is
    /// withdrawn now, and otherwise `stop` goes to the front of the queue.
    /// `then` runs after it.
    ///
    /// Every Start dropped or withdrawn here was sent before this Stop: one
    /// sent after it is not queued until the Stop has been taken. Each such
    /// Start the window asked for is reported cancelled once; a reconnect
    /// attempt, which nobody asked for, is dropped quietly.
    fn stop_first(&mut self, id: ChannelId, stop: Step, then: impl IntoIterator<Item = Step>) {
        let (stop, then) = (self.owned([stop]), self.owned(then));
        let steps = self.steps.entry(id).or_default();
        // Each cancelled Start is reported to the command that asked for it.
        let mut cancelled = Vec::new();
        for queued in std::mem::take(&mut steps.queue) {
            match queued.step {
                Step::BatchStart(_) => {}
                Step::BatchCommit {
                    checked, member, ..
                } => steps.queue.push_back(Queued {
                    step: Step::BatchCommit {
                        checked,
                        member,
                        cancelled: true,
                    },
                    owner: queued.owner,
                }),
                Step::Start { .. } | Step::StartIfDown => cancelled.push(queued.owner),
                // A reconnect attempt and its bookkeeping go together: the
                // Stop ends the retry, so nothing is left to record.
                Step::Reopen | Step::Reconnected(_) => {}
                _ => steps.queue.push_back(queued),
            }
        }
        let withdrawn = steps.opening.take().is_some();
        if withdrawn {
            steps.batch.take();
            let owner = steps.owner.take();
            if steps.report {
                cancelled.push(owner);
            }
        }
        // A Start no command owns was asked for by nobody: dropped quietly.
        for owner in cancelled.into_iter().flatten() {
            self.updates.send(
                UiUpdate::StartCancelled(id, StartCancelled::ByStop),
                Some(&owner),
            );
            (self.repaint)();
        }
        let steps = self.steps.entry(id).or_default();
        if withdrawn {
            steps.started = false;
            steps.queue.extend(then);
            self.stop_step(id);
        } else {
            for (at, queued) in stop.into_iter().chain(then).enumerate() {
                steps.queue.insert(at, queued);
            }
        }
    }

    /// The steps of "optionally adopt `config`, optionally start" (§13): a live
    /// Channel stops first, so it comes back up on the new configuration.
    ///
    /// `config` is checked here, before anything is queued (§71). One that
    /// fails queues nothing: the reasons go to the Channel, and a live Channel
    /// keeps running on the configuration it has.
    fn commit_steps(
        &self,
        id: ChannelId,
        config: Option<Box<ChannelConfig>>,
        start: bool,
    ) -> Option<Vec<Step>> {
        let mut steps = Vec::new();
        if let Some(config) = config {
            // A taken name is refused here too, before a live Channel is
            // stopped for it; the commit checks again when it runs.
            let checked = check_channel(*config, &DefaultConfig::default())
                .map_err(OrchestratorError::Invalid)
                .and_then(|checked| {
                    self.listener
                        .refuse_taken_name(id, checked.get().name.as_str())
                        .map(|()| checked)
                });
            match checked {
                Ok(checked) => steps.extend([Step::StopIfLive, Step::Commit(Box::new(checked))]),
                Err(error) => {
                    self.push_channel_error(id, error);
                    return None;
                }
            }
        }
        if start {
            steps.push(Step::StartIfDown);
        }
        Some(steps)
    }

    /// Stop and remove every Channel.
    fn queue_removal_of_all(&mut self) {
        for id in self.channels.clone() {
            self.queue(id, [Step::StopIfLive, Step::Remove]);
        }
    }

    /// Run every step that can run now and, once no Channel has steps left,
    /// the next workspace change (ADR-052).
    async fn pump(&mut self) {
        self.start_profile_work();
        loop {
            self.dispatch_linemon_waiting();
            let ready: Vec<ChannelId> = self
                .steps
                .iter()
                .filter(|(_, steps)| !steps.running() && !steps.queue.is_empty())
                .map(|(id, _)| *id)
                .collect();
            for id in ready {
                while let Some(Queued { step, owner }) = self.next_step(id) {
                    let outer = std::mem::replace(&mut self.owner, owner);
                    self.run_step(id, step).await;
                    self.owner = outer;
                }
            }
            self.steps
                .retain(|_, steps| steps.running() || !steps.queue.is_empty());
            if self.linemon_ready() {
                continue;
            }
            // Linemon's hidden Channel is not part of the workspace, so its
            // steps do not hold a workspace change back.
            if self.steps.keys().any(|id| !self.is_linemon(*id)) {
                break;
            }
            match self.workspace.pop_front() {
                Some((change, owner)) => {
                    let outer = std::mem::replace(&mut self.owner, owner);
                    self.run_workspace(change);
                    self.owner = outer;
                }
                None => break,
            }
        }
    }

    fn is_linemon(&self, id: ChannelId) -> bool {
        self.linemon
            .as_ref()
            .is_some_and(|linemon| linemon.id == id)
    }

    /// Whether a request is waiting for Linemon's hidden Channel and the
    /// Channel has no steps left to wait for.
    fn linemon_ready(&self) -> bool {
        self.linemon.as_ref().is_some_and(|linemon| {
            linemon.waiting.is_some() && !self.steps.contains_key(&linemon.id)
        })
    }

    /// Queue the steps of the request waiting for Linemon's hidden Channel,
    /// once it is free.
    fn dispatch_linemon_waiting(&mut self) {
        if !self.linemon_ready() {
            return;
        }
        let Some(linemon) = self.linemon.as_mut() else {
            return;
        };
        let id = linemon.id;
        if let Some(request) = linemon.waiting.take() {
            self.queue_linemon(id, request);
        }
    }

    /// Queue the steps that carry out one Linemon request: the same stop,
    /// commit and start "Apply & Restart" runs (§13).
    fn queue_linemon(&mut self, id: ChannelId, request: LinemonRequest) {
        let steps = match request {
            LinemonRequest::Open(request, config) => {
                if let Some(channel) = self.linemon.as_mut() {
                    channel.request = request;
                    channel.confirmed = false;
                    channel.cursor = StreamPollCursor::default();
                }
                // A rejected configuration must not leave the old port
                // running under the new request.
                self.commit_steps(id, Some(config), true)
                    .or_else(|| Some(vec![Step::StopIfLive]))
            }
            LinemonRequest::Close => Some(vec![Step::StopIfLive]),
        };
        if let Some(steps) = steps {
            self.queue(id, steps);
        }
    }

    /// Take a request from Linemon's window. The hidden Channel is registered on
    /// the first open and reused after. A request that arrives while a step of
    /// the Channel is in flight waits as the one newest request.
    fn linemon_request(&mut self, request: LinemonRequest) {
        let id = match (&self.linemon, &request) {
            (Some(linemon), _) => linemon.id,
            (None, LinemonRequest::Open(request, config)) => {
                let checked = match check_channel((**config).clone(), &DefaultConfig::default()) {
                    Ok(checked) => checked,
                    Err(errors) => {
                        let why = OrchestratorError::Invalid(errors).to_string();
                        self.push(UiUpdate::Linemon(*request, LinemonUpdate::Error(why)));
                        return;
                    }
                };
                let id = self.listener.add_channel(checked);
                self.linemon = Some(LinemonChannel {
                    id,
                    request: *request,
                    confirmed: false,
                    open: false,
                    waiting: None,
                    cursor: StreamPollCursor::default(),
                });
                id
            }
            (None, LinemonRequest::Close) => return,
        };
        let busy = self.steps.contains_key(&id);
        let Some(linemon) = self.linemon.as_mut() else {
            return;
        };
        linemon.open = matches!(request, LinemonRequest::Open(..));
        if busy {
            linemon.waiting = Some(request);
        } else {
            linemon.waiting = None;
            self.queue_linemon(id, request);
        }
    }

    /// A Channel's next step, unless one is still running off the loop.
    fn next_step(&mut self, id: ChannelId) -> Option<Queued> {
        let steps = self.steps.get_mut(&id)?;
        if steps.running() {
            None
        } else {
            steps.queue.pop_front()
        }
    }

    async fn run_step(&mut self, id: ChannelId, step: Step) {
        match step {
            Step::BatchCommit {
                checked,
                member,
                cancelled,
            } => {
                let config = Box::new(checked.get().clone());
                let details = describe_interface(&config);
                match self.listener.commit_config(id, *checked) {
                    Ok(()) => {
                        self.push(UiUpdate::ChannelReconfigured(id, details, config));
                        if !cancelled {
                            self.steps.entry(id).or_default().queue.push_front(Queued {
                                step: Step::BatchStart(member),
                                owner: self.owner.clone(),
                            });
                        }
                    }
                    Err(err) => member.complete(BatchStartResult::Failed(err.to_string())),
                }
            }
            Step::BatchStart(member) => {
                self.steps.entry(id).or_default().batch = Some(member);
                self.start_step(id, false);
            }
            Step::Start { report } => self.start_step(id, report),
            Step::Reopen => self.reopen_step(id),
            Step::StopIfLive => {
                if matches!(
                    self.listener.state(id),
                    Some(ChannelState::Running | ChannelState::Faulted | ChannelState::Starting)
                ) {
                    self.stop_step(id);
                }
            }
            Step::StartIfDown => {
                let state = self.listener.state(id);
                if state != Some(ChannelState::Running) {
                    let start = Queued {
                        step: Step::Start { report: true },
                        owner: self.owner.clone(),
                    };
                    self.steps.entry(id).or_default().queue.push_front(start);
                    if state == Some(ChannelState::Faulted) {
                        self.stop_step(id);
                    }
                }
            }
            Step::Commit(checked) => {
                let config = Box::new(checked.get().clone());
                let details = describe_interface(&config);
                match self.listener.commit_config(id, *checked) {
                    // The window knows what it asked for.
                    Ok(()) if self.is_linemon(id) => {}
                    Ok(()) => {
                        self.push(UiUpdate::ChannelReconfigured(id, details, config));
                    }
                    Err(err) => {
                        if self.is_linemon(id) {
                            self.steps.entry(id).or_default().queue.clear();
                        }
                        self.push_channel_error(id, err);
                    }
                }
            }
            Step::Remove => {
                // Already stopped by the step before, so this does not wait.
                let _ = self.listener.remove_channel(id).await;
                self.channels.retain(|c| *c != id);
                // Its id is never used again, so its newest Stop is not needed.
                self.stopped_at.remove(&id);
                self.updates.forget(id);
                self.stream_cursors.remove(&id);
                self.popouts.remove(&id);
                self.push(UiUpdate::ChannelRemoved(id));
            }
            Step::Reconnected(attempt) => {
                let started = self.steps.get(&id).is_some_and(|steps| steps.started);
                self.listener
                    .finish_reconnect(*attempt, started, std::time::Instant::now());
            }
        }
    }

    /// Begin a start, and open its interface off the loop (ADR-052).
    fn start_step(&mut self, id: ChannelId, report: bool) {
        match self.listener.begin_start(id) {
            Ok(ticket) => {
                let owner = self.owner.clone();
                let steps = self.steps.entry(id).or_default();
                steps.opening = Some(ticket.op());
                steps.owner = owner;
                steps.report = report;
                forward_open(ticket, self.done_tx.clone());
            }
            Err(err) => {
                let steps = self.steps.entry(id).or_default();
                steps.started = false;
                if let Some(member) = steps.batch.take() {
                    member.complete(BatchStartResult::Failed(err.to_string()));
                }
                if report {
                    self.push_channel_error(id, err);
                }
            }
        }
    }

    /// Begin a reconnect attempt's open, off the loop (ADR-052, §9.1). Its
    /// failure is not shown on the Channel: its reconnect status says it.
    fn reopen_step(&mut self, id: ChannelId) {
        match self.listener.begin_reconnect(id) {
            Ok(ticket) => {
                let steps = self.steps.entry(id).or_default();
                steps.opening = Some(ticket.op());
                steps.owner = None;
                steps.report = false;
                forward_open(ticket, self.done_tx.clone());
            }
            Err(_) => self.steps.entry(id).or_default().started = false,
        }
    }

    /// Begin a stop, and drain it off the loop (ADR-052).
    fn stop_step(&mut self, id: ChannelId) {
        match self.listener.begin_stop(id) {
            Ok(ticket) => {
                let owner = self.owner.clone();
                let steps = self.steps.entry(id).or_default();
                steps.draining = true;
                steps.owner = owner;
                let done = self.done_tx.clone();
                #[cfg(test)]
                let fail = std::mem::take(&mut self.fail_stop_waiter);
                // The waiter is a task of its own, so a failure in it cannot
                // lose the Stop: its supervisor keeps a second observer of the
                // same Stop, and goes on waiting with it, within the same
                // deadline, before the Stop is landed.
                let observer = ticket.observer();
                #[expect(
                    clippy::disallowed_methods,
                    reason = "a supervisor with no fallible work: it awaits the waiter, or the observer, and sends the result"
                )]
                tokio::spawn(async move {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "awaited below; if it fails, the observer goes on waiting within the Stop's deadline"
                    )]
                    let waiter = tokio::spawn(async move {
                        #[cfg(test)]
                        assert!(!fail, "a stop waiter failed (test)");
                        ticket.drain().await
                    });
                    let drained = match waiter.await {
                        Ok(drained) => drained,
                        Err(error) => {
                            tracing::error!(
                                "the wait for a channel's stop failed ({error}); still waiting for it within the stop's time limit"
                            );
                            observer.drain().await
                        }
                    };
                    let _ = done.send(StepDone::Drained(Box::new(drained)));
                });
            }
            Err(err) => self.push_channel_error(id, err),
        }
    }

    /// Land a step that ran off the loop (ADR-052).
    fn on_done(&mut self, done: StepDone) {
        match done {
            StepDone::Batch(results, owner) => {
                self.updates
                    .send(UiUpdate::StartAllFinished(results), owner.as_ref());
                (self.repaint)();
            }
            StepDone::Opened(landing) => {
                let Some(opened) = landing.take() else {
                    return;
                };
                let (id, op) = (opened.id(), opened.op());
                // Landed either way, so what a withdrawn open opened is closed.
                let result = self.listener.finish_start(opened);
                let steps = self.steps.entry(id).or_default();
                if steps.opening != Some(op) {
                    // Withdrawn by a Stop: refused on purpose, and not news.
                    return;
                }
                steps.opening = None;
                steps.started = result.is_ok();
                if let Some(channel) = self.linemon.as_mut().filter(|l| l.id == id) {
                    channel.confirmed = result.is_ok();
                }
                if let Some(member) = steps.batch.take() {
                    member.complete(match &result {
                        Ok(_) => BatchStartResult::Started,
                        Err(err) => BatchStartResult::Failed(err.to_string()),
                    });
                }
                let report = steps.report;
                // The open is the Start's last work: its command lets go here.
                let owner = steps.owner.take();
                if let Err(err) = result {
                    if report {
                        let outer = std::mem::replace(&mut self.owner, owner);
                        self.push_channel_error(id, err);
                        self.owner = outer;
                    }
                }
            }
            StepDone::Drained(drained) => {
                let id = drained.id();
                self.listener.finish_stop(*drained);
                let steps = self.steps.entry(id).or_default();
                steps.draining = false;
                steps.owner = None;
            }
            StepDone::Profile(done) => {
                self.profile_running = false;
                let owner = self.profile_owner.take();
                let outer = std::mem::replace(&mut self.owner, owner);
                let stale = self
                    .reading_epoch
                    .take()
                    .is_some_and(|epoch| epoch != self.workspace_epoch);
                if std::mem::take(&mut self.stale_save) {
                    if let ProfileDone::Saved { path, result } = *done {
                        let message = match result {
                            Ok(_) => format!("Saved the previous workspace to {}.", path.display()),
                            Err(e) => format!("Saving the previous workspace failed: {e}"),
                        };
                        self.push(UiUpdate::WorkspaceNotice(message));
                    }
                } else if !stale {
                    self.land_profile(*done);
                }
                self.owner = outer;
            }
        }
    }

    /// Start the next piece of profile file work unless one is running, off
    /// the loop.
    fn start_profile_work(&mut self) {
        let work = loop {
            if self.profile_running {
                return;
            }
            match self.profile_work.pop_front() {
                None => return,
                Some((ProfileTurn::Save(path), owner)) => {
                    self.workspace.push_back((WorkspaceStep::Save(path), owner));
                }
                Some((ProfileTurn::Run(work), owner)) => break (work, owner),
            }
        };
        let (work, owner) = work;
        self.profile_running = true;
        self.reading_epoch =
            (!matches!(work, ProfileWork::Save { .. })).then_some(self.workspace_epoch);
        self.profile_owner = owner;
        let done = self.done_tx.clone();
        let hook = self.file_hook();
        #[cfg(test)]
        let fail = std::mem::take(&mut self.fail_profile_task);
        // The work is a task of its own, so a failure in it still lands as
        // this turn's failure, and the queue behind it moves on.
        let lost = work.lost();
        #[expect(
            clippy::disallowed_methods,
            reason = "a supervisor with no fallible work: it awaits the worker and sends its result, or the turn's failure"
        )]
        tokio::spawn(async move {
            #[expect(
                clippy::disallowed_methods,
                reason = "awaited below; a failure lands as this turn's failure"
            )]
            let worker = tokio::spawn(async move {
                #[cfg(test)]
                assert!(!fail, "profile work failed (test)");
                work.run(hook).await
            });
            let finished = match worker.await {
                Ok(finished) => finished,
                Err(error) => lost(format!("the file work did not finish: {error}")),
            };
            let _ = done.send(StepDone::Profile(Box::new(finished)));
        });
    }

    /// Land profile file work that finished: report it, or queue the
    /// workspace change it asked for.
    fn land_profile(&mut self, done: ProfileDone) {
        match done {
            ProfileDone::Saved { path, result } => match result {
                Ok(written) => {
                    self.saved = written;
                    self.push(UiUpdate::ProfileSaved(path));
                }
                Err(err) => {
                    self.push(UiUpdate::ProfileError(format!("save failed: {err}")));
                }
            },
            ProfileDone::Loaded(result) => match result {
                Ok((profile, warnings)) => self.replace_workspace(profile, warnings, None, None),
                Err(err) => {
                    self.push(UiUpdate::ProfileError(format!("load failed: {err}")));
                }
            },
            ProfileDone::Checked { path, result } => {
                self.checked_pins = None;
                let name = result.map(|(name, pins)| {
                    self.checked_pins = Some(pins);
                    name
                });
                self.push(UiUpdate::ResumeChecked(path, name));
            }
            ProfileDone::ResumeRead { path, result } => match result {
                Ok((profile, warnings, pins)) => {
                    if self
                        .checked_pins
                        .take()
                        .is_some_and(|checked| checked != pins)
                    {
                        self.push(UiUpdate::ResumeChecked(
                            path,
                            Err("Recording destinations changed during countdown".into()),
                        ));
                        return;
                    }
                    let name = profile.name.clone();
                    self.replace_workspace(profile, warnings, Some(pins), Some(name));
                }
                Err(why) => {
                    self.push(UiUpdate::ResumeChecked(path, Err(why)));
                }
            },
        }
    }

    /// Queue the teardown of every Channel, then registering `profile`'s: and
    /// for a resume, starting them and announcing it as `resumed`.
    fn replace_workspace(
        &mut self,
        profile: Profile,
        warnings: Vec<String>,
        pins: Option<ResumePins>,
        resumed: Option<String>,
    ) {
        self.supersede_queued_loads();
        self.queue_removal_of_all();
        self.queue_workspace(WorkspaceStep::Clear { new_profile: false });
        self.queue_workspace(WorkspaceStep::Load {
            profile: Box::new(profile),
            warnings,
            pins,
        });
        if let Some(name) = resumed {
            self.queue_workspace(WorkspaceStep::Resumed(name));
        }
    }

    /// Queue a workspace change as work of the command being handled.
    fn queue_workspace(&mut self, change: WorkspaceStep) {
        self.workspace.push_back((change, self.owner.clone()));
    }

    /// Queue the reconnect attempts now due (§9.1): each a stop and a start,
    /// off the loop like any other (ADR-052). A Channel mid-step waits.
    fn queue_reconnects(&mut self) {
        // Linemon's hidden Channel is never reconnected: the window opens it
        // again when it wants it.
        let linemon = self.linemon.as_ref().map(|linemon| linemon.id);
        let attempts = self
            .listener
            .reconnects_due(std::time::Instant::now(), |id| {
                self.steps.contains_key(&id) || Some(id) == linemon
            });
        for attempt in attempts {
            let id = attempt.id();
            self.queue(id, [Step::Reopen, Step::Reconnected(Box::new(attempt))]);
        }
    }

    fn run_workspace(&mut self, change: WorkspaceStep) {
        match change {
            WorkspaceStep::Clear { new_profile } => {
                self.saved = SavedForm::default();
                if !self.kept.is_empty() {
                    self.kept.clear();
                    self.push(UiUpdate::KeptChannels(Vec::new()));
                }
                self.selected = None;
                self.popouts.clear();
                self.stream_cursors.clear();
                if new_profile {
                    self.push(UiUpdate::ProfileNew);
                }
            }
            WorkspaceStep::Load {
                profile,
                warnings,
                pins,
            } => {
                let added = self.register_profile(*profile, &warnings);
                self.saved = self.saving_form();
                if let Some(pins) = pins {
                    for id in added {
                        if let Some(expected) = self
                            .listener
                            .config(id)
                            .and_then(|c| pins.get(c.name.as_str()))
                        {
                            self.listener.pin_resume_destinations(id, expected.clone());
                        }
                        self.queue(id, [Step::Start { report: true }]);
                    }
                }
            }
            WorkspaceStep::Resumed(name) => {
                self.drain_events();
                self.push(UiUpdate::Resumed(name, std::time::SystemTime::now()));
            }
            WorkspaceStep::Save(path) => self.save_profile(path),
        }
    }

    /// Drop a Load, and the resume it belongs to, that has not run yet: a newer
    /// Load or New replaces the workspace it would have filled. Left queued,
    /// a second Load registered both profiles' Channels, and New left the
    /// first profile's in place (LG-4). A Save queued before it stays.
    fn supersede_queued_loads(&mut self) {
        let mut cancelled = Vec::new();
        self.workspace.retain(|(step, owner)| match step {
            WorkspaceStep::Load { .. } => false,
            WorkspaceStep::Resumed(name) => {
                cancelled.push((name.clone(), owner.clone()));
                false
            }
            WorkspaceStep::Clear { .. } | WorkspaceStep::Save(_) => true,
        });
        // Told to the resume that was replaced, as its last result.
        for (name, owner) in cancelled {
            let outer = std::mem::replace(&mut self.owner, owner);
            self.push(UiUpdate::ProfileError(format!(
                "resuming \u{201C}{name}\u{201D} was replaced by a later request"
            )));
            self.owner = outer;
        }
    }

    /// Land every step still running off the loop, starting no more, within
    /// the stop grace: an open still hanging then is abandoned.
    async fn finish_in_flight(&mut self, deadline: Deadline) {
        for steps in self.steps.values_mut() {
            steps.queue.clear();
        }
        // Opens still out are the shutdown's to withdraw; only stops already
        // draining are waited for here, within the shutdown's one deadline.
        while self.steps.values().any(|steps| steps.draining) {
            match tokio::time::timeout(deadline.remaining(), self.done_rx.recv()).await {
                // Profile file work that lands now changes nothing: the app is
                // closing, and starting a teardown here would only delay it.
                Ok(Some(StepDone::Profile(_))) => {}
                Ok(Some(done)) => self.on_done(done),
                _ => break,
            }
        }
    }

    /// Forward one runtime event to the GUI, applying the stream-cursor reset a
    /// (re)start needs (§87). Shared by the `select!` loop and `drain_events`.
    fn forward_event(&mut self, ev: RuntimeEvent) {
        // A (re)start resets the channel's stream offset to 0. Forget the old run's
        // cursor even if this advisory event cannot be forwarded; StreamDelta's
        // generation remains the fallback when the runtime event itself is dropped.
        if let RuntimeEvent::ChannelStarted(id) | RuntimeEvent::ChannelReconnected(id) = ev {
            self.stream_cursors.remove(&id);
        }
        // Linemon's hidden Channel is not a Channel to the main window: its
        // state reaches Linemon through the snapshot.
        let about = event_channel(&ev);
        if let Some(linemon) = self.linemon.as_mut().filter(|l| l.id == about) {
            if matches!(
                ev,
                RuntimeEvent::ChannelStarted(_) | RuntimeEvent::ChannelReconnected(_)
            ) {
                linemon.cursor = StreamPollCursor::default();
            }
            return;
        }
        self.push(UiUpdate::Event(ev));
    }

    /// Forward every event currently queued in the runtime→driver channel, without
    /// blocking. The driver owns the `Listener` in this task, so while a long command
    /// handler (`StartAll`/`StopAll`) awaits the runtime, the `select!` arm that
    /// normally drains events isn't running — the runtime's `try_send` lifecycle
    /// events would just pile up in the bounded channel. Calling this after each
    /// per-channel await keeps it drained so a large batch can't overflow it and lose
    /// a `ChannelStarted`/`ChannelStopped` (the bug behind stale GUI status).
    fn drain_events(&mut self) {
        while let Ok(ev) = self.events.try_recv() {
            self.forward_event(ev);
        }
    }

    /// Take the Stops the window recorded (see [`command_lanes`]). Returns
    /// `false` when Shutdown was among them (end the loop).
    fn take_stops(&mut self, stops: Stops) -> bool {
        if let Some(all) = stops.all {
            self.all_stopped_at = self.all_stopped_at.max(all);
            for id in self.channels.clone() {
                self.stop_first(id, Step::StopIfLive, []);
            }
        }
        for (id, seq) in stops.channels {
            // Only registered Channels are kept, so the record is bounded by
            // them and a removed Channel's entry goes with it; a Stop for an
            // id the driver does not know changes nothing.
            if !self.channels.contains(&id) {
                continue;
            }
            let newest = self.stopped_at.entry(id).or_default();
            *newest = (*newest).max(seq);
            // A Stop overtakes the Starts sent before it, so the Channel may
            // not have started yet, or a Stop all may be stopping it already.
            self.stop_first(id, Step::StopIfLive, []);
        }
        !stops.shutdown
    }

    /// Whether a Start sent at `seq` for `id` was overtaken by a Stop sent
    /// after it.
    fn start_cancelled(&self, id: ChannelId, seq: Seq) -> bool {
        let stopped = self.stopped_at.get(&id).copied().unwrap_or_default();
        seq < stopped.max(self.all_stopped_at)
    }

    /// `start`, unless a Stop sent after `seq` cancelled it, which is
    /// reported.
    fn start_if_not_cancelled(&mut self, id: ChannelId, seq: Seq, start: bool) -> bool {
        if start && self.start_cancelled(id, seq) {
            self.push(UiUpdate::StartCancelled(id, StartCancelled::ByStop));
            return false;
        }
        start
    }

    /// Apply one command as if sent after every other (tests drive the
    /// driver directly with this).
    #[cfg(test)]
    async fn handle(&mut self, cmd: UiCommand) -> bool {
        self.handle_sent(Seq::after_all(), cmd, None).await
    }

    /// Apply one command, sent at `seq` holding `slot`. Everything it sets
    /// going is its work, which holds the slot until it ends and its results
    /// are read. Returns `false` only for `Shutdown` (end the loop).
    async fn handle_sent(&mut self, seq: Seq, cmd: UiCommand, slot: Option<Slot>) -> bool {
        let outer = self.owner.replace(self.updates.outcome(slot));
        let go_on = self.handle_command(seq, cmd).await;
        self.owner = outer;
        go_on
    }

    async fn handle_command(&mut self, seq: Seq, cmd: UiCommand) -> bool {
        match cmd {
            UiCommand::AddChannel(config) => {
                if self.reading_epoch == Some(self.workspace_epoch)
                    || self.profile_work.iter().any(|(w, _)| {
                        matches!(
                            w,
                            ProfileTurn::Run(ProfileWork::Load { .. } | ProfileWork::Resume { .. })
                        )
                    })
                    || self.workspace.iter().any(|(w, _)| {
                        matches!(w, WorkspaceStep::Clear { .. } | WorkspaceStep::Load { .. })
                    })
                {
                    self.push(UiUpdate::WorkspaceNotice(
                        "Channel not added. A profile replacement is in progress.".into(),
                    ));
                    return true;
                }
                let name = config.name.as_str().to_string();
                let details = describe_interface(&config);
                let echo = config.clone();
                let checked = match check_channel(*config, &DefaultConfig::default()) {
                    Ok(checked) => checked,
                    Err(errors) => {
                        let why = describe_channel_errors(&errors);
                        self.push(UiUpdate::WorkspaceNotice(format!(
                            "the channel was not added: {why}"
                        )));
                        return true;
                    }
                };
                let id = self.listener.add_channel(checked);
                self.channels.push(id);
                self.push(UiUpdate::ChannelAdded(id, name, details, echo));
            }
            // Lifecycle commands queue steps (ADR-052): each Channel runs its
            // own in order, and opens and drains run off this loop. A failure is
            // surfaced on the Channel (e.g. a bind "address in use"), rather than
            // leaving it Faulted with no explanation.
            UiCommand::Start(id) => {
                if self.start_if_not_cancelled(id, seq, true) {
                    self.queue(id, [Step::Start { report: true }]);
                }
            }
            // A command sender routes these to the Stop lane; one reaching
            // here is taken the same way.
            UiCommand::Stop(id) => {
                self.take_stops(Stops {
                    channels: HashMap::from([(id, seq)]),
                    ..Stops::default()
                });
            }
            // A Channel already Stopped is skipped, so only a genuine problem
            // surfaces as an error.
            UiCommand::StopAll => {
                self.take_stops(Stops {
                    all: Some(seq),
                    ..Stops::default()
                });
            }
            UiCommand::CommitAndStart { id, config, start } => {
                let start = self.start_if_not_cancelled(id, seq, start);
                if let Some(steps) = self.commit_steps(id, config, start) {
                    self.queue(id, steps);
                }
            }
            UiCommand::StartAll(batch) => {
                let ids: Vec<_> = batch.iter().map(|(id, _)| *id).collect();
                let owner = self.owner.clone();
                let done = self.done_tx.clone();
                let members = batch::collect(batch.len(), move |outcomes| {
                    let _ = done.send(StepDone::Batch(
                        ids.into_iter().zip(outcomes).collect(),
                        owner,
                    ));
                });
                for ((id, config), member) in batch.into_iter().zip(members) {
                    let checked = check_channel(*config, &DefaultConfig::default());
                    let taken = checked.as_ref().ok().and_then(|checked| {
                        self.listener
                            .refuse_taken_name(id, checked.get().name.as_str())
                            .err()
                    });
                    if let Some(error) = taken {
                        member.complete(BatchStartResult::Failed(error.to_string()));
                        continue;
                    }
                    match checked {
                        Ok(checked) => self.queue(
                            id,
                            [
                                Step::StopIfLive,
                                Step::BatchCommit {
                                    checked: Box::new(checked),
                                    member,
                                    cancelled: self.start_cancelled(id, seq),
                                },
                            ],
                        ),
                        Err(errors) => member
                            .complete(BatchStartResult::Failed(describe_channel_errors(&errors))),
                    }
                }
            }
            UiCommand::RemoveChannel(id) => self.stop_first(id, Step::StopIfLive, [Step::Remove]),
            UiCommand::Rename(id, name) => match self.listener.rename(id, name.clone()) {
                Ok(()) => {
                    self.push(UiUpdate::ChannelRenamed(id, name.as_str().to_string()));
                }
                // The window applied the name already; put the kept one back
                // and say why (§6, LL-3).
                Err(error) => {
                    if let Some(kept) = self.listener.config(id).map(|c| c.name.to_string()) {
                        self.push(UiUpdate::RenameRefused(
                            id,
                            kept,
                            format!("the name \u{201C}{name}\u{201D} was not taken: {error}"),
                        ));
                    }
                }
            },
            UiCommand::PauseDisplay(id) => {
                let _ = self.listener.pause_display(id);
            }
            UiCommand::ResumeDisplay(id) => {
                let _ = self.listener.resume_display(id);
            }
            // Admission refusals are command results. The worker reports the
            // device outcome in the channel's control-line snapshot.
            UiCommand::SetRts(id, on) => {
                let result = self.listener.set_rts(id, on).await;
                self.report_untaken(id, result);
            }
            UiCommand::SetDtr(id, on) => {
                let result = self.listener.set_dtr(id, on).await;
                self.report_untaken(id, result);
            }
            UiCommand::SetRecording(id, enabled, raw_config) => {
                // Arm from the settings read at click time (passed from the editor), so
                // recording goes exactly where the controls say — no Apply needed. A
                // `false` return means the command didn't reach a running data channel;
                // a begin that reaches the pipeline but can't open the file reports
                // separately via RecordingFaulted (§55).
                match self.listener.set_recording(id, enabled, *raw_config).await {
                    Ok(true) => {}
                    Ok(false) => self
                        .push_channel_error(id, "can't change recording — channel isn't running"),
                    Err(err) => self.push_channel_error(id, err),
                }
            }
            UiCommand::SetRawRecordingConfig(id, raw) => {
                // Persist the Raw recording settings into the stored config (no restart),
                // so a profile save captures them. Arming the live recorder is separate
                // (SetRecording).
                if let Err(err) = self.listener.set_raw_recording_config(id, *raw) {
                    self.push_channel_error(id, err);
                }
            }
            UiCommand::SetDisplayRecording(id, enabled, display) => {
                // The Raw toggle's sibling (§54): arm from click-time settings; a begin
                // that can't open the file reports via RecordingFaulted (§55).
                match self
                    .listener
                    .set_display_recording(id, enabled, *display)
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => self.push_channel_error(
                        id,
                        "can't change display recording — channel isn't running",
                    ),
                    Err(err) => self.push_channel_error(id, err),
                }
            }
            UiCommand::SetDisplayRecordingConfig(id, display) => {
                if let Err(err) = self.listener.set_display_recording_config(id, *display) {
                    self.push_channel_error(id, err);
                }
            }
            UiCommand::SetReconnect(id, policy) => {
                self.listener.set_reconnect_policy(id, policy);
            }
            UiCommand::SetViewConfig(id, display, retention) => {
                // View settings render GUI-side and the scroll buffer is capped GUI-side
                // live, so this just keeps the stored config current (no restart): for a
                // profile save, and so the runtime adopts the retention on next start.
                if let Err(err) = self.listener.set_view_config(id, *display, *retention) {
                    self.push_channel_error(id, err);
                }
            }
            UiCommand::Select(id) => {
                // Each channel retains its own cursor, so revisiting a tab fetches only
                // bytes that arrived while it was off-screen.
                self.selected = id;
            }
            UiCommand::SetPopouts(ids) => {
                self.popouts = ids
                    .into_iter()
                    .filter(|id| self.channels.contains(id))
                    .collect();
            }
            // Profile file work runs off the loop, one piece at a time (see
            // `ProfileWork`).
            // After every load and step asked for before it (LG-4).
            UiCommand::SaveProfile(path) => self.queue_profile(ProfileTurn::Save(path)),
            UiCommand::ForgetKept(id) => {
                if let Some(index) = self.kept.iter().position(|(key, _)| *key == id) {
                    self.kept.remove(index);
                    self.push(UiUpdate::KeptChannels(self.kept_list()));
                }
            }
            UiCommand::LoadProfile(path) => {
                self.begin_replacement(false);
                self.checked_pins = None;
                self.queue_profile(ProfileTurn::Run(ProfileWork::Load { path }));
            }
            UiCommand::CheckResume(path) => {
                self.queue_profile(ProfileTurn::Run(ProfileWork::CheckResume { path }));
            }
            UiCommand::Resume(path) => {
                self.begin_replacement(false);
                self.queue_profile(ProfileTurn::Run(ProfileWork::Resume { path }));
            }
            UiCommand::ListLocalAddresses => {
                self.push(UiUpdate::LocalAddresses(local_addresses()));
            }
            UiCommand::NewProfile => self.new_profile(),
            UiCommand::LinemonOpen(request, config) => {
                self.linemon_request(LinemonRequest::Open(
                    request,
                    Box::new(linemon_config(*config)),
                ));
            }
            UiCommand::LinemonClose => self.linemon_request(LinemonRequest::Close),
            UiCommand::LinemonSetRts(on) => self.linemon_set_line(true, on).await,
            UiCommand::LinemonSetDtr(on) => self.linemon_set_line(false, on).await,
            UiCommand::Shutdown => return false,
        }
        true
    }

    /// Queue saving every registered channel's config to a TOML profile (§67).
    /// Gathers configs from the authoritative `Listener` in `self.channels`
    /// order when the command arrives; a missing config (a channel removed
    /// mid-flight) is skipped. Non-fatal: an I/O or serialization error is
    /// reported via `ProfileError`, not a panic.
    fn save_profile(&mut self, path: std::path::PathBuf) {
        let mut profile = Profile::new(profile_name_from_path(&path));
        let SavedForm { channels, kept } = self.saving_form();
        profile.channels = channels;
        profile.kept = kept;
        self.queue_profile(ProfileTurn::Run(ProfileWork::Save {
            path,
            profile: Box::new(profile),
        }));
    }

    /// What a Save would write now.
    fn saving_form(&self) -> SavedForm {
        SavedForm {
            channels: self
                .channels
                .iter()
                .filter_map(|id| self.listener.config(*id).cloned())
                .collect(),
            kept: self.kept.iter().map(|(_, entry)| entry.clone()).collect(),
        }
    }

    /// Whether a Save would write something other than the profile as last
    /// loaded or saved. Compares in place, without gathering a copy.
    fn unsaved(&self) -> bool {
        let configs = self
            .channels
            .iter()
            .filter_map(|id| self.listener.config(*id));
        !(configs.eq(self.saved.channels.iter())
            && self
                .kept
                .iter()
                .map(|(_, entry)| entry)
                .eq(self.saved.kept.iter()))
    }

    /// Queue profile file work as work of the command being handled.
    fn queue_profile(&mut self, turn: ProfileTurn) {
        self.profile_work.push_back((turn, self.owner.clone()));
    }

    /// Each kept channel's name and why it could not load, for the list.
    fn kept_list(&self) -> Vec<(String, String, uuid::Uuid)> {
        self.kept
            .iter()
            .map(|(id, kept)| (kept.name.clone(), kept.why.clone(), *id))
            .collect()
    }

    // File work already running may finish, even after New. Drop queued
    // reads and invalidate the in-flight read before accepting another.
    fn begin_replacement(&mut self, new: bool) {
        let cancel_saves = new
            || self.reading_epoch == Some(self.workspace_epoch)
            || self.profile_work.iter().any(|(turn, _)| {
                matches!(
                    turn,
                    ProfileTurn::Run(ProfileWork::Load { .. } | ProfileWork::Resume { .. })
                )
            })
            || self
                .workspace
                .iter()
                .any(|(step, _)| matches!(step, WorkspaceStep::Load { .. }));
        self.workspace_epoch = self.workspace_epoch.wrapping_add(1);
        self.supersede_queued_loads();
        self.profile_work.retain(|(turn, _)| {
            matches!(
                turn,
                ProfileTurn::Save(_) | ProfileTurn::Run(ProfileWork::Save { .. })
            )
        });
        if new {
            self.checked_pins = None;
            self.stale_save = self.profile_running && self.reading_epoch.is_none();
        }
        // A queued Save has no snapshot yet. Never let it capture a
        // different workspace. A snapshot already sent to disk stays valid.
        if cancel_saves {
            let mut cancelled = Vec::new();
            self.profile_work.retain(|(turn, owner)| {
                if new || matches!(turn, ProfileTurn::Save(_)) {
                    cancelled.push(owner.clone());
                    return false;
                }
                true
            });
            self.workspace.retain(|(step, owner)| {
                if matches!(step, WorkspaceStep::Save(_)) {
                    cancelled.push(owner.clone());
                    return false;
                }
                true
            });
            for owner in cancelled {
                let outer = std::mem::replace(&mut self.owner, owner);
                self.push(UiUpdate::WorkspaceNotice(
                    "Save cancelled because the requested workspace was replaced.".into(),
                ));
                self.owner = outer;
            }
        }
    }

    /// Tear the workspace down and leave it empty: every Channel is stopped
    /// (§8.5) and removed, then the selection and cursors are cleared.
    fn new_profile(&mut self) {
        self.begin_replacement(true);
        self.queue_removal_of_all();
        self.queue_workspace(WorkspaceStep::Clear { new_profile: true });
    }

    /// Preserve a refusal before a command reaches the device.
    fn report_untaken(&self, id: ChannelId, result: Result<(), OrchestratorError>) {
        if let Err(err) = result {
            self.push_channel_error(id, err);
        }
    }

    /// Register a profile's Channels Stopped, and return their ids. Each
    /// addition emits the usual update, so the App folds the swap with no
    /// special-casing.
    fn register_profile(&mut self, profile: Profile, warnings: &[String]) -> Vec<ChannelId> {
        // Check before registering (§71, ADR-014): a hand-edited profile can carry an
        // invalid channel (e.g. a duplicate name) — skip those and load the rest, like
        // the CLI. The check covers rules across channels too, so duplicate names flag
        // every carrier.
        let mut skipped: Vec<String> = Vec::new();
        let mut added = Vec::new();
        let profile_name = profile.name.clone();
        for result in profile.check_channels() {
            let checked = match result {
                Ok(checked) => checked,
                Err(gone) => {
                    skipped.push(format!(
                        "\"{}\": {}",
                        gone.name,
                        describe_channel_errors(&gone.errors)
                    ));
                    self.kept.push((uuid::Uuid::new_v4(), gone.into_kept()));
                    continue;
                }
            };
            let config = checked.get();
            let name = config.name.as_str().to_string();
            let details = describe_interface(config);
            let echo = config.clone();
            let id = self.listener.add_channel(checked);
            self.channels.push(id);
            added.push(id);
            self.push(UiUpdate::ChannelAdded(id, name, details, Box::new(echo)));
        }
        // The skip notice goes after ProfileLoaded: both set the one status
        // line, so the other way round "Loaded" replaced the reasons at once.
        self.push(UiUpdate::ProfileLoaded(profile_name.clone()));
        if !self.kept.is_empty() {
            self.push(UiUpdate::KeptChannels(self.kept_list()));
        }
        if !warnings.is_empty() {
            self.push(UiUpdate::WorkspaceNotice(format!(
                "Loaded “{}” with changes to its old settings:\n{}",
                profile_name,
                warnings.join("\n")
            )));
        }
        if !skipped.is_empty() {
            self.push(UiUpdate::WorkspaceNotice(format!(
                "Loaded “{}” with {} channel(s) skipped (invalid):\n{}",
                profile_name,
                skipped.len(),
                skipped.join("\n")
            )));
        }
        added
    }

    /// Poll channels for the UI's pull surface. Every unselected channel gets cheap
    /// **stats** (per-tab health); the **selected** channel gets a snapshot (its
    /// bounded diagnostic/match detail) instead. The selected channel and every
    /// channel with a pop-out open also get an incremental **stream delta** (only the
    /// scrollback bytes new since our cursor — never the whole buffer, §87/ADR-009).
    /// Stopped/unknown channels yield `None`.
    ///
    /// Takes `&mut self` (not `&self`) so the `run` future stays `Send` — a shared
    /// `&Driver` held across the await would require `Driver: Sync`, which the mpsc
    /// `Receiver` is not. The real driver runs via `block_on` (no `Send` needed),
    /// but keeping it `Send` lets it run on a multi-thread runtime and be spawned.
    async fn poll_snapshots(&mut self) {
        let ids = self.channels.clone();
        let began = tokio::time::Instant::now();
        self.poll_rotation.begin(ids.len());
        // Linemon's Channel goes first, so a round that runs out of time
        // never starves it; the limit still ends the round after it.
        self.poll_linemon().await;
        while let Some(id) = self
            .poll_rotation
            .next_in_round(&ids, began, POLL_ROUND_LIMIT)
        {
            self.poll_channel(id).await;
        }
        self.tell_unsaved();
    }

    /// Tell the window whether the workspace is unsaved, when that changed
    /// or the last telling was dropped, so an idle workspace sends nothing.
    fn tell_unsaved(&mut self) {
        let unsaved = self.unsaved();
        if self.unsaved_told != Some(unsaved) && self.push(UiUpdate::Unsaved(unsaved)) {
            self.unsaved_told = Some(unsaved);
        }
    }

    /// Set RTS (`rts`) or DTR on Linemon's hidden Channel, while the window
    /// has its port open and no newer request waits (§161). A line its serial
    /// reader did not take in time is not reported: the shown level changes
    /// only when the reader sets the line, so the window still shows the level
    /// last set.
    async fn linemon_set_line(&mut self, rts: bool, on: bool) {
        let Some(id) = self
            .linemon
            .as_ref()
            .filter(|l| l.open && l.waiting.is_none())
            .map(|l| l.id)
        else {
            return;
        };
        let result = if rts {
            self.listener.set_rts(id, on).await
        } else {
            self.listener.set_dtr(id, on).await
        };
        if let (Err(_), Some(l)) = (result, self.linemon.as_ref()) {
            self.push(UiUpdate::Linemon(
                l.request,
                LinemonUpdate::LineNotSent(if rts { "RTS" } else { "DTR" }),
            ));
        }
    }

    /// Linemon's share of a poll round: a snapshot and the stream's new bytes,
    /// with the cursor rules of [`poll_channel`](Self::poll_channel). Nothing is
    /// sent once the window has closed the port, or while a newer request waits
    /// for the Channel: what the Channel shows then is about to change.
    async fn poll_linemon(&mut self) {
        let Some(linemon) = self.linemon.as_ref() else {
            return;
        };
        if !linemon.open || !linemon.confirmed || linemon.waiting.is_some() {
            return;
        }
        let (id, cursor, request) = (linemon.id, linemon.cursor.clone(), linemon.request);
        if let Some(snap) = self.listener.snapshot(id).await {
            self.push(UiUpdate::Linemon(
                request,
                LinemonUpdate::Snapshot(Box::new(snap)),
            ));
        }
        // `None` for UDP, or a serial port not open yet.
        if let Some(lines) = self.listener.serial_control_lines(id) {
            self.push(UiUpdate::Linemon(
                request,
                LinemonUpdate::ControlLines(lines),
            ));
        }
        if let Some(delta) = self.listener.stream_delta(id, cursor.offset).await {
            let next = StreamPollCursor::past(&delta);
            let advance = !cursor.wants(&delta)
                || self.push(UiUpdate::Linemon(
                    request,
                    LinemonUpdate::Stream(Box::new(delta)),
                ));
            if advance {
                if let Some(linemon) = self.linemon.as_mut() {
                    linemon.cursor = next;
                }
            }
        }
    }

    /// One Channel's share of a poll round: stats for every unselected Channel, a
    /// snapshot for the selected one, and the stream's new bytes for the selected
    /// Channel and for each Channel with a pop-out open. A Channel that is both
    /// is polled once.
    async fn poll_channel(&mut self, id: ChannelId) {
        let selected = Some(id) == self.selected;
        if selected {
            // Two requests to the pipeline per poll, the snapshot and the
            // stream delta, where one would do. Not worth changing on its
            // own: fold them together when `PipelineRequest` next changes.
            if let Some(snap) = self.listener.snapshot(id).await {
                self.push(UiUpdate::Snapshot(id, Box::new(snap)));
            }
        } else if let Some(stats) = self.listener.channel_stats(id).await {
            self.push(UiUpdate::Stats(id, Box::new(stats)));
        }
        if selected || self.popouts.contains(&id) {
            self.poll_stream(id).await;
        }
        // Live serial control/status lines (§161); `None` for non-serial or
        // stopped channels.
        if let Some(lines) = self.listener.serial_control_lines(id) {
            self.push(UiUpdate::ControlLines(id, lines));
        }
    }

    /// Incremental live stream (§87, ADR-009): fetch only the bytes new since
    /// the Channel's cursor, so we never re-ship the whole scrollback. A
    /// "caught up" delta with nothing new is a no-op (just advance past it).
    /// A delta with new bytes, a new run, or a Mark placed while the stream
    /// was quiet goes to the GUI, and the cursor advances ONLY if the push was
    /// accepted — if the bounded update channel was full and dropped it, keep
    /// the cursor so the next poll re-fetches it instead of skipping it.
    async fn poll_stream(&mut self, id: ChannelId) {
        let cursor = self.stream_cursors.get(&id).cloned().unwrap_or_default();
        if let Some(delta) = self.listener.stream_delta(id, cursor.offset).await {
            // A new generation goes even with no bytes, so a restart clears
            // stale bytes when no new data has arrived yet.
            let next = StreamPollCursor::past(&delta);
            let advance =
                !cursor.wants(&delta) || self.push(UiUpdate::StreamDelta(id, Box::new(delta)));
            if advance {
                self.stream_cursors.insert(id, next);
            }
        }
    }

    /// Hand one update to the GUI and wake it. Non-blocking (§99): a periodic
    /// update is dropped when its bounded lane is full rather than stalling the
    /// driver, while a structural result always has room (see [`update_lanes`]).
    /// Returns whether the update was actually enqueued — the stream-delta poll
    /// uses this to avoid advancing its cursor past bytes the UI never received.
    fn push(&self, update: UiUpdate) -> bool {
        let sent = self.updates.send(update, self.owner.as_ref());
        (self.repaint)();
        sent
    }

    /// Surface a channel error. The id routes it to the right channel, and the
    /// text is the error alone.
    ///
    /// The channel name used to be prefixed, but every surface that shows this
    /// already identifies the channel — the detail pane sits under that
    /// channel's Name field, and the list row is that channel's own tab — so the
    /// prefix repeated what was next to it. It also made these messages differ
    /// from talker's for the same failure, and from Listener's own
    /// `complain_unconfigured`, which never prefixed.
    fn push_channel_error(&self, id: ChannelId, error: impl std::fmt::Display) {
        // Linemon's hidden Channel reports to its window, and only for the
        // newest request: a failure of one already replaced is not news.
        if let Some(linemon) = self.linemon.as_ref().filter(|l| l.id == id) {
            if linemon.open && linemon.waiting.is_none() {
                self.push(UiUpdate::Linemon(
                    linemon.request,
                    LinemonUpdate::Error(error.to_string()),
                ));
            }
            return;
        }
        self.push(UiUpdate::ChannelError(id, error.to_string()));
    }
}

/// A handle the egui App holds: the command sender, the update receiver, and the
/// runtime thread's join handle (kept alive for the App's lifetime).
pub struct BridgeHandle {
    pub commands: CommandSender,
    pub updates: UpdateReceiver,
    /// The runtime thread, taken and joined by [`shutdown_and_join`](Self::shutdown_and_join)
    /// on app exit. `Option` so it can be moved out of `&mut self` (in `on_exit`).
    runtime_thread: Option<std::thread::JoinHandle<()>>,
}

impl BridgeHandle {
    /// Orderly shutdown on app exit: tell the driver to stop, then **block** until its
    /// thread finishes. The driver's loop runs `Listener::shutdown()` on its way out,
    /// which finalizes (flushes + closes) every open recording. Without this join the
    /// process could exit while a recording's last bytes were still buffered, leaving a
    /// `.raw`/`.disp` file unflushed — this is the X-button close path. Idempotent.
    pub fn shutdown_and_join(&mut self) {
        // Best-effort signal; if the channel is already closed the driver is stopping
        // anyway. `blocking_send` is correct from this (non-async) UI thread.
        let _ = self.commands.blocking_send(UiCommand::Shutdown);
        if let Some(handle) = self.runtime_thread.take() {
            #[expect(
                clippy::disallowed_methods,
                reason = "a panic of the runtime thread is logged below"
            )]
            let joined = handle.join();
            if let Err(payload) = joined {
                let why = payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_owned())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "no message".to_owned());
                tracing::error!("the runtime thread stopped unexpectedly ({why})");
            }
        }
    }
}

/// Channel depths for the bridge. Commands are rare (user clicks); periodic
/// updates are higher-volume (5 Hz snapshots) but advisory.
const COMMAND_CAPACITY: usize = 64;
const UPDATE_CAPACITY: usize = 256;

/// Start the runtime on its own thread and return the App's [`BridgeHandle`].
///
/// `repaint` is invoked whenever an update is pushed; the App passes
/// `egui::Context::request_repaint` so a streaming source wakes the UI.
pub fn spawn(repaint: impl Fn() + Send + 'static) -> anyhow::Result<BridgeHandle> {
    let (cmd_tx, cmd_rx) = command_lanes(COMMAND_CAPACITY);
    let (upd_tx, upd_rx) = update_lanes(UPDATE_CAPACITY);

    // Built here, so a failure is this function's error. Built on the
    // thread, it was logged and the handle returned anyway: the window
    // opened with nothing behind it and blamed every click on a busy
    // runtime (LG-9).
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|e| anyhow::anyhow!("starting the async runtime: {e}"))?;
    let runtime_thread = std::thread::Builder::new()
        .name("listener-runtime".into())
        .spawn(move || {
            runtime.block_on(async move {
                let mut listener = Listener::new(PipelineCapacities::default());
                let events = listener
                    .take_events()
                    .expect("the event stream is available exactly once");
                Driver::new(listener, events, cmd_rx, upd_tx, Box::new(repaint))
                    .run()
                    .await;
            });
            // The window waits on this thread to exit; a file operation stuck
            // in the blocking pool must not keep it, or the process, alive
            // (§113).
            runtime.shutdown_timeout(crate::runtime::RUNTIME_SHUTDOWN_LIMIT);
        })?;

    Ok(BridgeHandle {
        commands: cmd_tx,
        updates: upd_rx,
        runtime_thread: Some(runtime_thread),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A valid address no local interface holds (TEST-NET-1, RFC 5737): the
    /// channel passes its check, and binding it fails at start.
    const UNBINDABLE: &str = "192.0.2.1";
    use crate::config::{templates, InterfaceConfig};

    // Shared with the other lib-test modules so concurrent callers in this one
    // test process never pick the same port (the AddrInUse-flake fix).
    use crate::test_ports::reserve_udp_port as free_udp_port;

    /// `config` named for channel `id`, as each channel's own settings are:
    /// a commit refuses another channel's name, as a rename does.
    fn named_for(id: ChannelId, mut config: ChannelConfig) -> ChannelConfig {
        config.name = ChannelName::new(format!("ch_{id}"));
        config
    }

    fn udp_config(port: u16) -> ChannelConfig {
        let mut config = templates::udp_template();
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.bind_address = "127.0.0.1".to_string();
            udp.port = port;
        }
        config
    }

    /// The header line reads as talker's does: the mode, then the address
    /// and port. Who can reach the address is the hover's to explain.
    #[test]
    fn a_udp_header_reads_as_talker_s_does() {
        let mut config = templates::udp_template();
        let InterfaceConfig::Udp(udp) = &mut config.interface else {
            unreachable!("the UDP template is UDP")
        };
        udp.bind_address = "0.0.0.0".to_string();
        udp.port = 10110;
        assert_eq!(describe_interface(&config), "UDP unicast 0.0.0.0:10110");
        assert_eq!(
            describe_interface(&udp_config(10110)),
            "UDP unicast 127.0.0.1:10110"
        );
    }

    /// PLAN 7.6: the GUI's status keeps updating at least once a second while
    /// one Channel's start blocks for 10 s — a serial port slow to open must
    /// not freeze every other readout.
    #[tokio::test(start_paused = true)]
    async fn status_keeps_updating_while_a_start_blocks() {
        const OPEN_TAKES: Duration = Duration::from_secs(10);
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        listener.delay_opens_for_test(OPEN_TAKES);
        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut upd_rx) = update_lanes(4096);
        let handle =
            tokio::spawn(Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {})).run());

        cmd_tx
            .send(UiCommand::AddChannel(Box::new(udp_config(free_udp_port()))))
            .await
            .unwrap();
        let id = loop {
            if let Some(UiUpdate::ChannelAdded(id, ..)) = upd_rx.recv().await {
                break id;
            }
        };
        let asked = tokio::time::Instant::now();
        cmd_tx.send(UiCommand::Start(id)).await.unwrap();

        // Seconds of the start in which a snapshot reached the UI.
        let mut seconds_with_an_update = std::collections::BTreeSet::new();
        loop {
            match upd_rx.recv().await.expect("the driver keeps running") {
                // An unselected Channel's readouts come as stats, a selected
                // one's as a snapshot: either is the status updating.
                UiUpdate::Snapshot(..) | UiUpdate::Stats(..) => {
                    let at = asked.elapsed();
                    if at < OPEN_TAKES {
                        seconds_with_an_update.insert(at.as_secs());
                    }
                }
                UiUpdate::Event(RuntimeEvent::ChannelStarted(_)) => break,
                _ => {}
            }
        }
        assert!(asked.elapsed() >= OPEN_TAKES, "the start did block");
        assert_eq!(
            seconds_with_an_update.len(),
            OPEN_TAKES.as_secs() as usize,
            "status updated in only these seconds of the start: {seconds_with_an_update:?}"
        );

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    /// A driver whose every interface open takes `open_takes`, with `n` UDP
    /// Channels added. Returns the command sender, the update receiver, the
    /// Channel ids and the driver task.
    async fn slow_driver(
        open_takes: Duration,
        n: usize,
    ) -> (
        CommandSender,
        UpdateReceiver,
        Vec<ChannelId>,
        tokio::task::JoinHandle<()>,
    ) {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        listener.delay_opens_for_test(open_takes);
        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut upd_rx) = update_lanes(4096);
        let handle =
            tokio::spawn(Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {})).run());
        let mut ids = Vec::new();
        for _ in 0..n {
            cmd_tx
                .send(UiCommand::AddChannel(Box::new(udp_config(free_udp_port()))))
                .await
                .unwrap();
            ids.push(loop {
                if let Some(UiUpdate::ChannelAdded(id, ..)) = upd_rx.recv().await {
                    break id;
                }
            });
        }
        (cmd_tx, upd_rx, ids, handle)
    }

    /// Read every update waiting, as the window does each frame, which also
    /// reads past the markers that free result slots.
    fn read_all(rx: &mut UpdateReceiver) -> Vec<UiUpdate> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    /// A command's result keeps its slot until the window has read past it,
    /// and a command with no result frees its slot at once.
    #[tokio::test]
    async fn a_result_holds_its_slot_until_the_window_reads_past_it() {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let (_cmd_tx, cmd_rx) = command_lanes(4);
        let (upd_tx, mut upd_rx) = update_lanes(64);
        let mut driver = Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {}));
        let pool = super::super::result_slots::SlotPool::new(1);

        let add = UiCommand::AddChannel(Box::new(udp_config(free_udp_port())));
        driver
            .handle_sent(Seq::default(), add, pool.try_take())
            .await;
        assert_eq!(pool.free(), 0, "the result is unread");
        assert!(matches!(upd_rx.try_recv(), Ok(UiUpdate::ChannelAdded(..))));
        assert_eq!(pool.free(), 0, "the window has not read past it yet");
        assert!(upd_rx.try_recv().is_err());
        assert_eq!(pool.free(), 1);

        driver
            .handle_sent(Seq::default(), UiCommand::Select(None), pool.try_take())
            .await;
        assert_eq!(pool.free(), 1, "nothing to read, so nothing held");
        assert!(upd_rx.try_recv().is_err(), "and no message for it");
    }

    /// A Start's slot is held while its open is out, and freed when the
    /// open lands Running, though a successful Start sends no result.
    #[tokio::test(start_paused = true)]
    async fn a_start_holds_its_slot_until_its_open_lands() {
        let (cmd_tx, mut upd_rx, ids, handle) = slow_driver(Duration::from_secs(10), 1).await;
        read_all(&mut upd_rx);
        let all = cmd_tx.free_slots();
        cmd_tx.send(UiCommand::Start(ids[0])).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        read_all(&mut upd_rx);
        assert_eq!(cmd_tx.free_slots(), all - 1, "the open is still out");
        loop {
            if let Some(UiUpdate::Event(RuntimeEvent::ChannelStarted(_))) = upd_rx.recv().await {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        read_all(&mut upd_rx);
        assert_eq!(cmd_tx.free_slots(), all);
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    /// A Start a Stop cancelled reports it as its own result, and then
    /// frees its slot: the Stop, which has no slot, owns none of it.
    #[tokio::test(start_paused = true)]
    async fn a_cancelled_start_reports_through_its_own_slot() {
        let (cmd_tx, mut upd_rx, ids, handle) = slow_driver(Duration::from_secs(30), 1).await;
        read_all(&mut upd_rx);
        let all = cmd_tx.free_slots();
        cmd_tx.send(UiCommand::Start(ids[0])).await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        cmd_tx.send(UiCommand::Stop(ids[0])).await.unwrap();
        let cancelled = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(UiUpdate::StartCancelled(..)) = upd_rx.recv().await {
                    break;
                }
            }
        });
        cancelled.await.expect("the cancelled Start is reported");
        assert_eq!(cmd_tx.free_slots(), all - 1, "read, but not past");
        read_all(&mut upd_rx);
        assert_eq!(cmd_tx.free_slots(), all);
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    /// A Load takes one slot for all it does — the removals, the Channels it
    /// adds and what it reports — and frees it once all of it is read.
    #[tokio::test]
    async fn a_load_holds_one_slot_until_its_last_result_is_read() {
        let (cmd_tx, mut upd_rx, _ids, handle) = slow_driver(Duration::ZERO, 1).await;
        read_all(&mut upd_rx);
        let all = cmd_tx.free_slots();
        let mut profile = Profile::new("slots");
        let mut a = udp_config(free_udp_port());
        a.name = crate::core::ChannelName::new("A");
        let mut b = udp_config(free_udp_port());
        b.name = crate::core::ChannelName::new("B");
        profile.channels = vec![a, b];
        let path =
            std::env::temp_dir().join(format!("listener-slots-{}.toml", uuid::Uuid::new_v4()));
        profile.save(&path).unwrap();

        cmd_tx
            .send(UiCommand::LoadProfile(path.clone()))
            .await
            .unwrap();
        let mut seen = Vec::new();
        loop {
            let update = upd_rx.recv().await.unwrap();
            assert!(cmd_tx.free_slots() >= all - 1, "the Load took one slot");
            let loaded = matches!(update, UiUpdate::ProfileLoaded(_));
            seen.push(update);
            if loaded {
                break;
            }
        }
        assert!(seen
            .iter()
            .any(|u| matches!(u, UiUpdate::ChannelRemoved(_))));
        assert_eq!(
            seen.iter()
                .filter(|u| matches!(u, UiUpdate::ChannelAdded(..)))
                .count(),
            2
        );
        assert_eq!(cmd_tx.free_slots(), all - 1, "not yet read past");
        read_all(&mut upd_rx);
        assert_eq!(cmd_tx.free_slots(), all);
        let _ = std::fs::remove_file(&path);
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    /// A structural result no command owns that is not an error is dropped
    /// in a release build rather than put on the reliable lane, where no
    /// slot would bound it. (A debug build stops on it first; this checks
    /// what the release path does.)
    #[test]
    fn an_unowned_structural_result_never_reaches_the_reliable_lane() {
        let (_tx, mut rx) = update_lanes(4);
        assert!(!drop_unowned(&UiUpdate::ChannelRemoved(ChannelId::new())));
        assert!(rx.try_recv().is_err());
    }

    /// An error no command owns, such as a Stop's, is kept as the newest for
    /// its Channel, and forgotten when the Channel is removed.
    #[tokio::test]
    async fn an_unowned_error_is_kept_newest_and_forgotten_on_removal() {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let (_cmd_tx, cmd_rx) = command_lanes(4);
        let (upd_tx, mut upd_rx) = update_lanes(64);
        let mut driver = Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {}));
        driver
            .handle(UiCommand::AddChannel(Box::new(udp_config(free_udp_port()))))
            .await;
        let Some(UiUpdate::ChannelAdded(id, ..)) = read_all(&mut upd_rx).into_iter().next() else {
            panic!("the Channel was added");
        };
        for n in 0..50 {
            driver.push_channel_error(id, format!("refused {n}"));
        }
        let read = read_all(&mut upd_rx);
        assert!(
            matches!(read.as_slice(), [UiUpdate::ChannelError(_, why)] if why == "refused 49"),
            "{read:?}"
        );

        driver.push_channel_error(id, "unread");
        driver.owner = Some(driver.updates.outcome(None));
        driver.run_step(id, Step::Remove).await;
        driver.owner = None;
        let read = read_all(&mut upd_rx);
        assert!(
            matches!(read.as_slice(), [UiUpdate::ChannelRemoved(_)]),
            "{read:?}"
        );
    }

    /// LG-4: while a start held the workspace, a second Load queued a second
    /// registration of the same profile, so its Channels were added twice.
    /// The later Load replaces the earlier one, and a Save sent after both
    /// writes the one profile they leave.
    #[tokio::test(start_paused = true)]
    async fn a_second_load_during_a_slow_start_replaces_the_first() {
        let (cmd_tx, mut upd_rx, ids, handle) = slow_driver(Duration::from_secs(10), 1).await;
        cmd_tx.send(UiCommand::Start(ids[0])).await.unwrap();

        let mut profile = Profile::new("twice");
        let mut a = udp_config(free_udp_port());
        a.name = crate::core::ChannelName::new("A");
        let mut b = udp_config(free_udp_port());
        b.name = crate::core::ChannelName::new("B");
        profile.channels = vec![a, b];
        let dir = std::env::temp_dir();
        let path = dir.join(format!("listener-twice-{}.toml", uuid::Uuid::new_v4()));
        let saved = dir.join(format!(
            "listener-twice-saved-{}.toml",
            uuid::Uuid::new_v4()
        ));
        profile.save(&path).unwrap();

        cmd_tx
            .send(UiCommand::LoadProfile(path.clone()))
            .await
            .unwrap();
        cmd_tx
            .send(UiCommand::LoadProfile(path.clone()))
            .await
            .unwrap();
        cmd_tx
            .send(UiCommand::SaveProfile(saved.clone()))
            .await
            .unwrap();
        let mut added = 0;
        loop {
            match upd_rx.recv().await.expect("the driver keeps running") {
                UiUpdate::ChannelAdded(..) => added += 1,
                UiUpdate::ProfileSaved(_) => break,
                UiUpdate::ProfileError(e) if e.starts_with("Loaded") => {}
                UiUpdate::ProfileError(e) => panic!("{e}"),
                _ => {}
            }
        }
        assert_eq!(added, 2, "the profile's Channels were registered once");
        assert_eq!(Profile::load(&saved).unwrap().channels.len(), 2);

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&saved);
    }

    /// Step 4: a Stop sent while the Channel is still starting does not wait
    /// behind it. The open is withdrawn and never runs, a Start queued behind
    /// it is dropped, and the Channel lands Stopped at the Stop's deadline,
    /// since the open is still out. Nothing is reported as an error.
    #[tokio::test(start_paused = true)]
    async fn a_stop_during_a_slow_start_withdraws_it_and_drops_queued_starts() {
        let (cmd_tx, mut upd_rx, ids, handle) = slow_driver(Duration::from_secs(10), 1).await;
        let id = ids[0];
        let asked = tokio::time::Instant::now();
        cmd_tx.send(UiCommand::Start(id)).await.unwrap();
        // Let the first Start's open begin, so the Stop finds it out.
        tokio::time::sleep(Duration::from_millis(10)).await;
        cmd_tx.send(UiCommand::Start(id)).await.unwrap();
        cmd_tx.send(UiCommand::Stop(id)).await.unwrap();
        let mut cancelled = 0;
        loop {
            match upd_rx.recv().await.expect("the driver keeps running") {
                UiUpdate::StartCancelled(_, StartCancelled::ByStop) => cancelled += 1,
                UiUpdate::Event(RuntimeEvent::ChannelStarted(_)) => panic!("a withdrawn open ran"),
                UiUpdate::Event(RuntimeEvent::ChannelStopped(_)) => break,
                UiUpdate::ChannelError(_, why) => panic!("an error was shown: {why}"),
                _ => {}
            }
        }
        assert!(asked.elapsed() <= Listener::STOP_GRACE + Duration::from_millis(100));
        assert_eq!(cancelled, 2, "the open withdrawn and the Start queued");
        // The withdrawn open lands at 10 s; nothing starts after it.
        tokio::time::sleep(Duration::from_secs(15)).await;
        while let Ok(update) = upd_rx.try_recv() {
            if let UiUpdate::Event(RuntimeEvent::ChannelStarted(_)) = update {
                panic!("the queued Start ran after the Stop");
            }
        }
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    /// An open a Stop withdrew no longer holds up the Channel's steps: once
    /// the Stop lands, the Channel can be removed at once, without waiting
    /// for the withdrawn open, which here takes 30 s, to come back.
    #[tokio::test(start_paused = true)]
    async fn a_withdrawn_open_does_not_hold_up_later_steps() {
        let (cmd_tx, mut upd_rx, ids, handle) = slow_driver(Duration::from_secs(30), 1).await;
        let id = ids[0];
        cmd_tx.send(UiCommand::Start(id)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        cmd_tx.send(UiCommand::Stop(id)).await.unwrap();
        loop {
            if let UiUpdate::Event(RuntimeEvent::ChannelStopped(_)) = upd_rx.recv().await.unwrap() {
                break;
            }
        }
        let asked = tokio::time::Instant::now();
        cmd_tx.send(UiCommand::RemoveChannel(id)).await.unwrap();
        loop {
            if let UiUpdate::ChannelRemoved(_) = upd_rx.recv().await.unwrap() {
                break;
            }
        }
        assert!(
            asked.elapsed() < Duration::from_secs(1),
            "the removal waited {:?} for the withdrawn open",
            asked.elapsed()
        );
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    /// A Stop cancels only the Starts sent before it: one sent after it runs,
    /// and nothing is reported cancelled.
    #[tokio::test(start_paused = true)]
    async fn a_start_sent_after_a_stop_runs() {
        let (cmd_tx, mut upd_rx, ids, handle) = slow_driver(Duration::from_millis(1), 1).await;
        let id = ids[0];
        cmd_tx.send(UiCommand::Stop(id)).await.unwrap();
        cmd_tx.send(UiCommand::Start(id)).await.unwrap();
        loop {
            match upd_rx.recv().await.expect("the driver keeps running") {
                UiUpdate::Event(RuntimeEvent::ChannelStarted(_)) => break,
                UiUpdate::StartCancelled(..) => panic!("a Start sent after the Stop was cancelled"),
                UiUpdate::ChannelError(_, why) => panic!("an error was shown: {why}"),
                _ => {}
            }
        }
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    /// Stop all cancels every Start sent before it, in a batch or alone,
    /// once each.
    #[tokio::test(start_paused = true)]
    async fn stop_all_cancels_the_starts_sent_before_it() {
        let (cmd_tx, mut upd_rx, ids, handle) = slow_driver(Duration::from_secs(10), 2).await;
        cmd_tx
            .send(UiCommand::StartAll(
                ids.iter()
                    .map(|id| (*id, Box::new(named_for(*id, udp_config(free_udp_port())))))
                    .collect(),
            ))
            .await
            .unwrap();
        cmd_tx.send(UiCommand::StopAll).await.unwrap();
        let mut cancelled = HashMap::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout_at(deadline, upd_rx.recv()).await {
                Ok(Some(UiUpdate::StartAllFinished(results))) => {
                    for (id, result) in results {
                        assert_eq!(result, MemberOutcome::Cancelled);
                        *cancelled.entry(id).or_insert(0) += 1;
                    }
                }
                Ok(Some(UiUpdate::StartCancelled(..))) => {
                    panic!("batch emitted an individual cancellation")
                }
                Ok(Some(UiUpdate::Event(RuntimeEvent::ChannelStarted(_)))) => {
                    panic!("a Start sent before Stop all ran")
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        assert_eq!(cancelled, ids.iter().map(|id| (*id, 1)).collect());
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn batch_reports_success_failure_and_repeated_inputs_in_order() {
        let (tx, mut rx, ids, handle) = slow_driver(Duration::from_millis(1), 2).await;
        let unknown = ChannelId::new();
        let inputs = [ids[0], unknown, ids[0], ids[1]];
        tx.send(UiCommand::StartAll(
            inputs
                .iter()
                .map(|id| (*id, Box::new(named_for(*id, udp_config(free_udp_port())))))
                .collect(),
        ))
        .await
        .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let UiUpdate::StartAllFinished(result) = rx.recv().await.unwrap() {
                    break result;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(result.iter().map(|(id, _)| *id).collect::<Vec<_>>(), inputs);
        for (index, (_, outcome)) in result.iter().enumerate() {
            if index == 1 {
                assert!(matches!(
                    outcome,
                    MemberOutcome::Completed(BatchStartResult::Failed(_))
                ));
            } else {
                assert_eq!(
                    *outcome,
                    MemberOutcome::Completed(BatchStartResult::Started)
                );
            }
        }
        tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    /// A member whose Start is refused at admission settles as Failed, so the
    /// aggregate still finishes. Two channels on one fixed port: whichever
    /// opens first holds the port for its run, and the other is refused.
    #[tokio::test(start_paused = true)]
    async fn batch_member_refused_at_admission_settles_failed() {
        let (tx, mut rx, ids, handle) = slow_driver(Duration::from_millis(1), 2).await;
        let mut config = udp_config(free_udp_port());
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.shared_port = false;
        }
        tx.send(UiCommand::StartAll(
            ids.iter()
                .map(|id| (*id, Box::new(named_for(*id, config.clone()))))
                .collect(),
        ))
        .await
        .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let UiUpdate::StartAllFinished(result) = rx.recv().await.unwrap() {
                    break result;
                }
            }
        })
        .await
        .expect("the aggregate finished");
        let started = result
            .iter()
            .filter(|(_, r)| *r == MemberOutcome::Completed(BatchStartResult::Started))
            .count();
        let refused: Vec<_> = result
            .iter()
            .filter_map(|(_, r)| match r {
                MemberOutcome::Completed(BatchStartResult::Failed(why)) => Some(why),
                _ => None,
            })
            .collect();
        assert_eq!(started, 1, "{result:?}");
        assert_eq!(refused.len(), 1, "{result:?}");
        assert!(refused[0].contains("127.0.0.1"), "{}", refused[0]);
        tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn batch_uses_one_slot_through_cancel_and_unread_aggregate() {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let hold = listener.hold_opens_for_test();
        let config = udp_config(free_udp_port());
        let id =
            listener.add_channel(check_channel(config.clone(), &DefaultConfig::default()).unwrap());
        let (_tx, commands) = command_lanes(1);
        let (updates, mut rx) = update_lanes(64);
        let mut driver = Driver::new(listener, events, commands, updates, Box::new(|| {}));
        driver.channels.push(id);
        let pool = super::super::result_slots::SlotPool::new(1);
        driver
            .handle_sent(
                Seq::default(),
                UiCommand::StartAll(vec![(id, Box::new(config))]),
                pool.try_take(),
            )
            .await;
        driver.pump().await;
        assert!(driver.steps[&id].opening.is_some());
        assert_eq!(pool.free(), 0);
        assert!(pool.try_take().is_none());
        driver.stop_first(id, Step::StopIfLive, []);
        let done = driver.done_rx.recv().await.unwrap();
        assert!(matches!(done, StepDone::Batch(..)));
        driver.on_done(done);
        assert_eq!(pool.free(), 0, "unread aggregate owns the only slot");
        let results = read_all(&mut rx);
        assert_eq!(
            results
                .iter()
                .filter(|u| matches!(u, UiUpdate::StartAllFinished(_)))
                .count(),
            1
        );
        assert!(!results
            .iter()
            .any(|u| matches!(u, UiUpdate::StartCancelled(..))));
        assert!(results.iter().any(|u| matches!(u, UiUpdate::StartAllFinished(r) if r == &vec![(id, MemberOutcome::Cancelled)])));
        assert_eq!(pool.free(), 1);
        hold.add_permits(1);
        // Late physical completion must not publish a second member outcome.
        for _ in 0..2 {
            let done = tokio::time::timeout(Duration::from_secs(5), driver.done_rx.recv())
                .await
                .unwrap()
                .unwrap();
            driver.on_done(done);
        }
        assert!(!read_all(&mut rx)
            .iter()
            .any(|u| matches!(u, UiUpdate::StartAllFinished(_))));
        assert_eq!(driver.listener.state(id), Some(ChannelState::Stopped));
    }

    // A start result that reaches a driver whose loop has gone is not lost
    // with the unread message: its landing hands it to the coordinator,
    // which lands it at its next call.
    #[tokio::test(start_paused = true)]
    async fn a_start_result_the_driver_never_reads_still_lands() {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let config = udp_config(free_udp_port());
        let id = listener.add_channel(check_channel(config, &DefaultConfig::default()).unwrap());
        let (_tx, commands) = command_lanes(2);
        let (updates, _rx) = update_lanes(64);
        let mut driver = Driver::new(listener, events, commands, updates, Box::new(|| {}));
        driver.channels.push(id);
        driver.start_step(id, false);
        for _ in 0..10_000 {
            if !driver.done_rx.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(!driver.done_rx.is_empty(), "the result arrived");
        drop(std::mem::replace(
            &mut driver.done_rx,
            mpsc::unbounded_channel().1,
        ));
        assert_eq!(driver.listener.state(id), Some(ChannelState::Starting));
        driver.listener.settle();
        assert_eq!(driver.listener.state(id), Some(ChannelState::Running));
        driver.listener.stop(id).await.unwrap();
    }

    // A Start all whose driver goes while a member's open is out: the
    // member still settles, Cancelled, beside the one that had finished,
    // and the batch's result slot comes back. Nothing reaches the window,
    // which has gone with the driver; this checks settlement, not delivery.
    #[tokio::test(start_paused = true)]
    async fn batch_settles_and_frees_its_slot_when_the_driver_goes() {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let _hold = listener.hold_opens_for_test();
        let config = udp_config(free_udp_port());
        let mut out_config = config.clone();
        out_config.name = ChannelName::new("out");
        let checked = |config: &ChannelConfig| {
            check_channel(config.clone(), &DefaultConfig::default()).unwrap()
        };
        let finished = listener.add_channel(checked(&config));
        let out = listener.add_channel(checked(&out_config));
        let (_tx, commands) = command_lanes(1);
        let (updates, mut rx) = update_lanes(64);
        let mut driver = Driver::new(listener, events, commands, updates, Box::new(|| {}));
        driver.channels.extend([finished, out]);
        let mut invalid = config.clone();
        if let InterfaceConfig::Udp(udp) = &mut invalid.interface {
            udp.bind_address = "not an IP address".into();
        }
        let pool = super::super::result_slots::SlotPool::new(1);
        driver
            .handle_sent(
                Seq::default(),
                UiCommand::StartAll(vec![
                    (finished, Box::new(invalid)),
                    (out, Box::new(out_config.clone())),
                ]),
                pool.try_take(),
            )
            .await;
        driver.pump().await;
        assert!(driver.steps[&out].opening.is_some());
        assert_eq!(pool.free(), 0);

        let mut done_rx = std::mem::replace(&mut driver.done_rx, mpsc::unbounded_channel().1);
        drop(driver);
        let batch = loop {
            match tokio::time::timeout(Duration::from_secs(5), done_rx.recv()).await {
                Ok(Some(StepDone::Batch(results, owner))) => break (results, owner),
                Ok(Some(_)) => {}
                other => panic!("no batch result: {}", other.is_ok()),
            }
        };
        let (results, owner) = batch;
        assert!(
            matches!(
                &results[0],
                (id, MemberOutcome::Completed(BatchStartResult::Failed(_))) if *id == finished
            ),
            "{results:?}"
        );
        assert_eq!(results[1], (out, MemberOutcome::Cancelled));
        assert_eq!(pool.free(), 0, "the unread result holds the slot");
        drop(owner);
        // Whatever the command had already sent is still read, and the slot
        // follows it; but no Start all result is among it.
        assert!(!read_all(&mut rx)
            .iter()
            .any(|u| matches!(u, UiUpdate::StartAllFinished(_))));
        assert_eq!(pool.free(), 1);
    }

    /// A driver over one UDP channel whose open is held, started, then
    /// stopped with a waiter that panics. Returns the open's hold and when
    /// the Stop was asked for.
    async fn stopped_with_a_failed_waiter() -> (
        Driver,
        ChannelId,
        std::sync::Arc<tokio::sync::Semaphore>,
        tokio::time::Instant,
    ) {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let hold = listener.hold_opens_for_test();
        let config = udp_config(free_udp_port());
        let id = listener.add_channel(check_channel(config, &DefaultConfig::default()).unwrap());
        let (_tx, commands) = command_lanes(2);
        let (updates, _rx) = update_lanes(64);
        let mut driver = Driver::new(listener, events, commands, updates, Box::new(|| {}));
        driver.channels.push(id);
        driver.start_step(id, false);
        driver.fail_stop_waiter = true;
        let asked = tokio::time::Instant::now();
        driver.stop_step(id);
        (driver, id, hold, asked)
    }

    // A stop whose waiting task fails is not landed early: the supervisor
    // goes on waiting with a second observer, so the channel stays Stopping,
    // and its run's units stay taken, until the drain has finished.
    #[tokio::test(start_paused = true)]
    async fn a_failed_stop_waiter_lands_the_stop_only_once_it_has_drained() {
        let (mut driver, id, hold, _) = stopped_with_a_failed_waiter().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(driver.done_rx.is_empty(), "nothing landed early");
        assert!(driver.steps[&id].draining);
        assert_eq!(driver.listener.state(id), Some(ChannelState::Stopping));
        assert_eq!(
            driver.listener.blocked_work(),
            crate::runtime::lifecycle::UDP_RUN_UNITS as usize
        );

        hold.add_permits(1);
        while driver.steps[&id].draining {
            let done = tokio::time::timeout(Duration::from_secs(1), driver.done_rx.recv())
                .await
                .unwrap()
                .unwrap();
            driver.on_done(done);
        }
        assert_eq!(driver.listener.state(id), Some(ChannelState::Stopped));
    }

    // With the drain still held, the supervisor's second wait ends at the
    // Stop's own deadline, not a fresh grace after the failure.
    #[tokio::test(start_paused = true)]
    async fn a_failed_stop_waiter_still_ends_at_the_stops_own_deadline() {
        let (mut driver, id, hold, asked) = stopped_with_a_failed_waiter().await;
        let done = tokio::time::timeout(2 * Listener::STOP_GRACE, driver.done_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(done, StepDone::Drained(_)));
        assert_eq!(asked.elapsed(), Listener::STOP_GRACE);
        driver.on_done(done);
        assert!(!driver.steps[&id].draining);
        assert_eq!(driver.listener.state(id), Some(ChannelState::Stopped));
        hold.add_permits(1);
    }

    // Profile work whose task fails still lands, as that turn's failure,
    // and the next queued turn runs.
    // Real time: the file work runs on the blocking pool.
    #[tokio::test]
    async fn profile_work_whose_task_fails_lands_and_the_queue_moves_on() {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let (_tx, commands) = command_lanes(2);
        let (updates, mut rx) = update_lanes(64);
        let mut driver = Driver::new(listener, events, commands, updates, Box::new(|| {}));
        let mut profile = Profile::new("after");
        profile.channels = vec![udp_config(free_udp_port())];
        let path =
            std::env::temp_dir().join(format!("listener-lost-work-{}.toml", uuid::Uuid::new_v4()));
        profile.save(&path).unwrap();

        driver.fail_profile_task = true;
        // A Save is serialized with Load, whereas two Loads supersede.
        driver.handle(UiCommand::SaveProfile(path.clone())).await;
        driver.pump().await;
        driver.pump().await;
        driver.handle(UiCommand::LoadProfile(path.clone())).await;
        driver.pump().await;
        let mut updates = Vec::new();
        for _ in 0..2 {
            let done = tokio::time::timeout(Duration::from_secs(5), driver.done_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(done, StepDone::Profile(_)));
            driver.on_done(done);
            driver.pump().await;
            updates.extend(read_all(&mut rx));
        }
        let errors: Vec<_> = updates
            .iter()
            .filter_map(|u| match u {
                UiUpdate::ProfileError(e) => Some(e.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("did not finish"), "{errors:?}");
        assert!(!driver.profile_running);
        let _ = std::fs::remove_file(&path);
    }

    // A real withdrawn open releases its physical claim before its result is
    // delivered. Hold that old delivery while a new batch opens the same id.
    #[tokio::test(start_paused = true)]
    async fn batch_old_open_cannot_settle_new_member_on_same_channel() {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let hold = listener.hold_opens_for_test();
        let config = udp_config(free_udp_port());
        let id =
            listener.add_channel(check_channel(config.clone(), &DefaultConfig::default()).unwrap());
        let (_tx, commands) = command_lanes(2);
        let (updates, mut rx) = update_lanes(64);
        let mut driver = Driver::new(listener, events, commands, updates, Box::new(|| {}));
        driver.channels.push(id);
        let pool = super::super::result_slots::SlotPool::new(2);
        driver
            .handle_sent(
                Seq::default(),
                UiCommand::StartAll(vec![(id, Box::new(config.clone()))]),
                pool.try_take(),
            )
            .await;
        driver.pump().await;
        let old_op = driver.steps[&id].opening.unwrap();
        driver.stop_first(id, Step::StopIfLive, []);
        hold.add_permits(1);
        let mut late = None;
        for _ in 0..3 {
            let done = tokio::time::timeout(Duration::from_secs(5), driver.done_rx.recv())
                .await
                .unwrap()
                .unwrap();
            match done {
                StepDone::Opened(_) => late = Some(done),
                other => driver.on_done(other),
            }
        }
        driver.pump().await;
        assert_eq!(driver.listener.state(id), Some(ChannelState::Stopped));
        read_all(&mut rx);
        driver
            .handle_sent(
                Seq::default(),
                UiCommand::StartAll(vec![(id, Box::new(config))]),
                pool.try_take(),
            )
            .await;
        driver.pump().await;
        let new_op = driver.steps[&id].opening.unwrap();
        assert_ne!(old_op, new_op);
        driver.on_done(late.unwrap());
        assert_eq!(
            driver.steps[&id].opening,
            Some(new_op),
            "old delivery erased the new operation"
        );
        assert!(
            driver.steps[&id].batch.is_some(),
            "old delivery settled the new member"
        );
        assert!(!read_all(&mut rx)
            .iter()
            .any(|u| matches!(u, UiUpdate::StartAllFinished(_))));
        hold.add_permits(1);
        for _ in 0..2 {
            let done = tokio::time::timeout(Duration::from_secs(5), driver.done_rx.recv())
                .await
                .unwrap()
                .unwrap();
            driver.on_done(done);
        }
        let results = read_all(&mut rx);
        assert!(results.iter().any(|u| matches!(u, UiUpdate::StartAllFinished(r) if r == &vec![(id, MemberOutcome::Completed(BatchStartResult::Started))])));
        assert_eq!(pool.free(), 2);
        driver.listener.stop(id).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn batch_invalid_configuration_does_not_commit_or_start() {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let config = udp_config(free_udp_port());
        let id =
            listener.add_channel(check_channel(config.clone(), &DefaultConfig::default()).unwrap());
        let mut invalid = config.clone();
        let InterfaceConfig::Udp(ref mut udp) = invalid.interface else {
            unreachable!()
        };
        udp.bind_address = "not an IP address".into();
        assert!(check_channel(invalid.clone(), &DefaultConfig::default()).is_err());
        let (_tx, commands) = command_lanes(1);
        let (updates, mut rx) = update_lanes(64);
        let mut driver = Driver::new(listener, events, commands, updates, Box::new(|| {}));
        driver.channels.push(id);
        driver
            .handle(UiCommand::StartAll(vec![(id, Box::new(invalid))]))
            .await;
        driver.pump().await;
        let done = driver.done_rx.recv().await.unwrap();
        driver.on_done(done);
        let results = read_all(&mut rx);
        assert_eq!(results.len(), 1);
        assert!(
            matches!(&results[0], UiUpdate::StartAllFinished(r) if matches!(&r[0].1, MemberOutcome::Completed(BatchStartResult::Failed(_))))
        );
        assert_eq!(driver.listener.state(id), Some(ChannelState::Stopped));
        assert_eq!(
            driver.listener.config(id).unwrap().interface,
            config.interface
        );
        assert!(driver.steps.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn batch_gui_disconnect_does_not_cancel_open_or_leak_slot() {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let hold = listener.hold_opens_for_test();
        let config = udp_config(free_udp_port());
        let id =
            listener.add_channel(check_channel(config.clone(), &DefaultConfig::default()).unwrap());
        let (_tx, commands) = command_lanes(1);
        let (updates, rx) = update_lanes(64);
        let mut driver = Driver::new(listener, events, commands, updates, Box::new(|| {}));
        driver.channels.push(id);
        let pool = super::super::result_slots::SlotPool::new(1);
        driver
            .handle_sent(
                Seq::default(),
                UiCommand::StartAll(vec![(id, Box::new(config))]),
                pool.try_take(),
            )
            .await;
        driver.pump().await;
        drop(rx);
        assert_eq!(driver.listener.state(id), Some(ChannelState::Starting));
        hold.add_permits(1);
        for _ in 0..2 {
            let done = tokio::time::timeout(Duration::from_secs(5), driver.done_rx.recv())
                .await
                .unwrap()
                .unwrap();
            driver.on_done(done);
        }
        assert_eq!(driver.listener.state(id), Some(ChannelState::Running));
        assert_eq!(
            pool.free(),
            1,
            "undeliverable aggregate leaked its result slot"
        );
        driver.listener.stop(id).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn stop_during_driver_reconnect_discards_late_success_and_retry_event() {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut config = udp_config(socket.local_addr().unwrap().port());
        config.reconnect = ReconnectPolicy { enabled: true };
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        listener.set_reconnect_backoff_for_test(crate::retry::Backoff {
            first: Duration::ZERO,
            max: Duration::ZERO,
        });
        let id = listener.add_channel(check_channel(config, &DefaultConfig::default()).unwrap());
        assert!(listener.start(id).await.is_err());
        drop(socket);
        let hold = listener.hold_opens_for_test();
        let (_tx, commands) = command_lanes(1);
        let (updates, mut rx) = update_lanes(64);
        let mut driver = Driver::new(listener, events, commands, updates, Box::new(|| {}));
        driver.channels.push(id);
        driver.queue_reconnects();
        driver.queue_reconnects();
        driver.pump().await;
        assert!(driver.steps[&id].opening.is_some());
        driver.stop_first(id, Step::StopIfLive, []);
        assert!(!driver.steps[&id]
            .queue
            .iter()
            .any(|q| matches!(q.step, Step::Reconnected(_))));
        hold.add_permits(1);
        for _ in 0..2 {
            let done = tokio::time::timeout(Duration::from_secs(5), driver.done_rx.recv())
                .await
                .unwrap()
                .unwrap();
            driver.on_done(done);
        }
        driver.pump().await;
        driver.queue_reconnects();
        assert_eq!(driver.listener.state(id), Some(ChannelState::Stopped));
        assert!(!driver.steps.contains_key(&id));
        while let Ok(event) = driver.events.try_recv() {
            assert!(!matches!(
                event,
                RuntimeEvent::ChannelReconnected(_) | RuntimeEvent::ChannelStarted(_)
            ));
        }
        assert!(!read_all(&mut rx)
            .iter()
            .any(|u| matches!(u, UiUpdate::StartCancelled(..))));
    }

    #[tokio::test(start_paused = true)]
    async fn empty_batch_publishes_one_terminal_result() {
        let (tx, mut rx, _, handle) = slow_driver(Duration::from_millis(1), 0).await;
        tx.send(UiCommand::StartAll(Vec::new())).await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let UiUpdate::StartAllFinished(result) = rx.recv().await.unwrap() {
                    break result;
                }
            }
        })
        .await
        .unwrap();
        assert!(result.is_empty());
        tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    /// Shutdown with an open still out spends one stop deadline in all, not
    /// one for the open and another for the shutdown. (Ported from A.)
    #[tokio::test(start_paused = true)]
    async fn shutdown_with_a_slow_open_uses_one_stop_deadline() {
        let (cmd_tx, _upd_rx, ids, handle) = slow_driver(Duration::from_secs(10), 1).await;
        let asked = tokio::time::Instant::now();
        cmd_tx.send(UiCommand::Start(ids[0])).await.unwrap();
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
        assert!(
            asked.elapsed() <= Listener::STOP_GRACE + Duration::from_millis(100),
            "shutdown restarted the stop deadline: {:?}",
            asked.elapsed()
        );
    }

    /// ADR-052: Channels do not wait on each other. Two starts that each take
    /// 10 s both land at 10 s, not one at 10 s and the other at 20 s.
    #[tokio::test(start_paused = true)]
    async fn slow_starts_on_two_channels_overlap() {
        const OPEN_TAKES: Duration = Duration::from_secs(10);
        let (cmd_tx, mut upd_rx, ids, handle) = slow_driver(OPEN_TAKES, 2).await;
        let asked = tokio::time::Instant::now();
        cmd_tx
            .send(UiCommand::StartAll(
                ids.iter()
                    .map(|id| (*id, Box::new(named_for(*id, udp_config(free_udp_port())))))
                    .collect(),
            ))
            .await
            .unwrap();
        let mut started = 0;
        while started < 2 {
            if let UiUpdate::Event(RuntimeEvent::ChannelStarted(_)) =
                upd_rx.recv().await.expect("the driver keeps running")
            {
                started += 1;
            }
        }
        assert!(
            asked.elapsed() < OPEN_TAKES * 2,
            "the second start waited for the first: {:?}",
            asked.elapsed()
        );
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    /// File work goes to the blocking pool: on a one-thread runtime another
    /// task keeps running while the work waits. Run on the loop itself, the
    /// work would hold the only thread and the ticker would not advance.
    #[tokio::test(flavor = "current_thread")]
    async fn file_work_runs_off_the_loop() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;
        let ticks = Arc::new(AtomicU32::new(0));
        let ticking = ticks.clone();
        let ticker = tokio::spawn(async move {
            loop {
                ticking.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
            }
        });
        let seen = ticks.clone();
        let (start, end) = (ticks.clone(), ticks.clone());
        let before = run_blocking(move || {
            let first = start.load(Ordering::SeqCst);
            while end.load(Ordering::SeqCst) < first + 3 {
                std::thread::yield_now();
            }
            first
        })
        .await
        .unwrap();
        assert!(seen.load(Ordering::SeqCst) >= before + 3);
        ticker.abort();
    }

    #[tokio::test]
    async fn the_driver_lists_local_addresses() {
        async fn next(rx: &mut UpdateReceiver) -> UiUpdate {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("driver update timed out")
                .expect("update stream closed")
        }
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let (cmd_tx, cmd_rx) = command_lanes(8);
        let (upd_tx, mut upd_rx) = update_lanes(64);
        let handle =
            tokio::spawn(Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {})).run());
        cmd_tx.send(UiCommand::ListLocalAddresses).await.unwrap();
        loop {
            if let UiUpdate::LocalAddresses(listed) = next(&mut upd_rx).await {
                let listed = listed.expect("the OS lists its addresses");
                assert!(listed.iter().any(|a| a.ip.is_loopback()), "{listed:?}");
                break;
            }
        }
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    /// A running driver with one UDP Channel added: the command sender, the
    /// update receiver, the Channel's id and port, and the driver task.
    async fn popout_driver() -> (
        CommandSender,
        UpdateReceiver,
        ChannelId,
        u16,
        tokio::task::JoinHandle<()>,
    ) {
        udp_driver(|_| {}).await
    }

    /// A driver with one UDP Channel on a free port, its config changed by
    /// `edit` before it is added.
    async fn udp_driver(
        edit: impl FnOnce(&mut ChannelConfig),
    ) -> (
        CommandSender,
        UpdateReceiver,
        ChannelId,
        u16,
        tokio::task::JoinHandle<()>,
    ) {
        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut upd_rx) = update_lanes(256);
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let handle =
            tokio::spawn(Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {})).run());
        let port = free_udp_port();
        let mut config = udp_config(port);
        edit(&mut config);
        cmd_tx
            .send(UiCommand::AddChannel(Box::new(config)))
            .await
            .unwrap();
        let id = loop {
            let update = tokio::time::timeout(Duration::from_secs(5), upd_rx.recv())
                .await
                .expect("driver update timed out")
                .expect("update stream closed");
            if let UiUpdate::ChannelAdded(id, ..) = update {
                break id;
            }
        };
        (cmd_tx, upd_rx, id, port, handle)
    }

    /// Wait until the Channel's start is reported.
    async fn wait_started(rx: &mut UpdateReceiver, id: ChannelId) {
        loop {
            let update = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("driver update timed out")
                .expect("update stream closed");
            if matches!(update, UiUpdate::Event(RuntimeEvent::ChannelStarted(c)) if c == id) {
                return;
            }
        }
    }

    /// Spec §50.2: a Mark a quiet-time rule places after the last bytes have
    /// reached the GUI still reaches it while the line stays quiet, and only
    /// once. The bytes alone carry no Mark, so the Mark proves the
    /// annotation-only delta was sent.
    #[tokio::test]
    async fn a_quiet_time_mark_reaches_the_gui_while_the_line_stays_quiet() {
        use crate::config::{MatchAction, MatchCondition, MatchRule};
        let (cmd_tx, mut upd_rx, id, port, handle) = udp_driver(|config| {
            config.match_rules = vec![MatchRule {
                name: "quiet".into(),
                enabled: true,
                condition: MatchCondition::Idle { timeout_ms: 300 },
                actions: vec![MatchAction::Mark { timestamp: None }],
            }];
        })
        .await;
        cmd_tx.send(UiCommand::Select(Some(id))).await.unwrap();
        cmd_tx.send(UiCommand::Start(id)).await.unwrap();
        wait_started(&mut upd_rx, id).await;

        let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(b"hello", ("127.0.0.1", port)).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let (mut bytes, mut fired, mut sent) = (false, false, 0);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(100), upd_rx.recv()).await {
                Ok(Some(UiUpdate::StreamDelta(sid, delta))) if sid == id => {
                    bytes |= !delta.bytes.is_empty();
                    sent += delta.marks.len();
                }
                Ok(Some(UiUpdate::Event(RuntimeEvent::MatchTriggered(sid, _)))) if sid == id => {
                    fired = true;
                }
                Ok(None) => panic!("update stream closed early"),
                _ => {}
            }
        }
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("driver did not shut down")
            .unwrap();
        assert!(bytes && fired, "the channel never received or never fired");
        assert_eq!(sent, 1, "the quiet-time Mark reached the GUI once");
    }

    /// Spec §50.4: a Channel with a pop-out open gets its stream whether or not
    /// it is selected, and stops getting it once it leaves the set.
    #[tokio::test]
    async fn a_popped_out_unselected_channel_streams_until_removed_from_the_set() {
        let (cmd_tx, mut upd_rx, id, port, handle) = popout_driver().await;
        cmd_tx.send(UiCommand::SetPopouts(vec![id])).await.unwrap();
        cmd_tx.send(UiCommand::Start(id)).await.unwrap();
        wait_started(&mut upd_rx, id).await;

        let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut got_stream = false;
        while !got_stream {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no stream delta arrived for the popped-out channel"
            );
            let _ = client.send_to(b"hello", ("127.0.0.1", port)).await;
            match tokio::time::timeout(Duration::from_millis(250), upd_rx.recv()).await {
                Ok(Some(UiUpdate::StreamDelta(sid, delta))) if sid == id => {
                    got_stream = !delta.bytes.is_empty();
                }
                Ok(Some(UiUpdate::Snapshot(sid, _))) if sid == id => {
                    panic!("an unselected channel got a snapshot")
                }
                Ok(Some(_)) | Err(_) => {}
                Ok(None) => panic!("update stream closed early"),
            }
        }

        // Out of the set: let anything already queued land, then no new bytes
        // may arrive however much the channel receives.
        cmd_tx
            .send(UiCommand::SetPopouts(Vec::new()))
            .await
            .unwrap();
        let settle = tokio::time::Instant::now() + Duration::from_millis(700);
        while tokio::time::Instant::now() < settle {
            let _ = tokio::time::timeout(Duration::from_millis(50), upd_rx.recv()).await;
        }
        let quiet = tokio::time::Instant::now() + Duration::from_millis(900);
        while tokio::time::Instant::now() < quiet {
            let _ = client.send_to(b"more", ("127.0.0.1", port)).await;
            if let Ok(Some(UiUpdate::StreamDelta(sid, delta))) =
                tokio::time::timeout(Duration::from_millis(50), upd_rx.recv()).await
            {
                assert!(
                    sid != id || delta.bytes.is_empty(),
                    "a stream delta arrived after the pop-out left the set"
                );
            }
        }

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("driver did not shut down")
            .unwrap();
    }

    /// A Channel that is both selected and popped out is polled once: its bytes
    /// reach the GUI exactly once.
    #[tokio::test]
    async fn a_selected_and_popped_out_channel_gets_each_byte_once() {
        let (cmd_tx, mut upd_rx, id, port, handle) = popout_driver().await;
        cmd_tx.send(UiCommand::Select(Some(id))).await.unwrap();
        cmd_tx.send(UiCommand::SetPopouts(vec![id])).await.unwrap();
        cmd_tx.send(UiCommand::Start(id)).await.unwrap();
        wait_started(&mut upd_rx, id).await;

        let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client
            .send_to(b"0123456789", ("127.0.0.1", port))
            .await
            .unwrap();
        let mut received: Vec<u8> = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(UiUpdate::StreamDelta(sid, delta))) =
                tokio::time::timeout(Duration::from_millis(100), upd_rx.recv()).await
            {
                if sid == id {
                    received.extend_from_slice(&delta.bytes);
                }
            }
        }
        assert_eq!(received, b"0123456789");

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    /// The set holds only Channels that exist, and a removed Channel leaves it.
    #[tokio::test]
    async fn the_popout_set_drops_unknown_and_removed_channels() {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let (_cmd_tx, cmd_rx) = command_lanes(4);
        let (upd_tx, _upd_rx) = update_lanes(64);
        let mut driver = Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {}));
        driver
            .handle(UiCommand::AddChannel(Box::new(udp_config(free_udp_port()))))
            .await;
        let id = driver.channels[0];
        let unknown = ChannelId::new();
        driver
            .handle(UiCommand::SetPopouts(vec![id, unknown]))
            .await;
        assert_eq!(driver.popouts, HashSet::from([id]));
        driver.handle(UiCommand::RemoveChannel(id)).await;
        driver.pump().await;
        assert!(driver.popouts.is_empty());
        driver.handle(UiCommand::SetPopouts(vec![id])).await;
        assert!(driver.popouts.is_empty());
    }

    /// The driver's record of Stops holds only registered Channels: a Stop
    /// for an unknown id is not kept, and a removed Channel's entry goes.
    #[tokio::test]
    async fn the_stop_record_holds_only_registered_channels() {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let (_cmd_tx, cmd_rx) = command_lanes(4);
        let (upd_tx, _upd_rx) = update_lanes(64);
        let mut driver = Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {}));
        driver
            .handle(UiCommand::AddChannel(Box::new(udp_config(free_udp_port()))))
            .await;
        let id = driver.channels[0];
        let unknown = ChannelId::new();
        driver.handle(UiCommand::Stop(unknown)).await;
        driver.handle(UiCommand::Stop(id)).await;
        assert_eq!(driver.stopped_at.keys().collect::<Vec<_>>(), vec![&id]);
        driver.handle(UiCommand::RemoveChannel(id)).await;
        driver.pump().await;
        assert!(driver.stopped_at.is_empty());
    }

    /// The driver translates commands into runtime calls, forwards lifecycle events,
    /// and pushes snapshots — end to end over a loopback UDP channel.
    #[tokio::test]
    async fn driver_adds_starts_reports_and_snapshots_a_channel() {
        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut upd_rx) = update_lanes(64);

        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let driver = Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {}));
        let handle = tokio::spawn(driver.run());

        // Helper: await the next update of interest within a timeout.
        async fn next(rx: &mut UpdateReceiver) -> UiUpdate {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("driver update timed out")
                .expect("update stream closed")
        }

        let port = free_udp_port();
        cmd_tx
            .send(UiCommand::AddChannel(Box::new(udp_config(port))))
            .await
            .unwrap();

        // The driver mints the id and reports it, with connection details.
        let id = loop {
            if let UiUpdate::ChannelAdded(id, name, details, _) = next(&mut upd_rx).await {
                assert_eq!(name, "UDP_Channel");
                assert!(
                    details.contains("UDP"),
                    "details name the interface: {details}"
                );
                break id;
            }
        };

        cmd_tx.send(UiCommand::Start(id)).await.unwrap();
        // Select the channel so the driver polls a *full* snapshot for it (others
        // get cheap stats only).
        cmd_tx.send(UiCommand::Select(Some(id))).await.unwrap();

        // Lifecycle event is forwarded; the small snapshot and the incremental
        // stream delta both arrive for the selected channel.
        let mut started = false;
        let mut got_snapshot = false;
        let mut got_stream = false;
        // Send a datagram so the stream delta has content.
        let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !(started && got_snapshot && got_stream) {
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "did not observe start + snapshot + stream \
                     (started={started}, snap={got_snapshot}, stream={got_stream})"
                );
            }
            // Keep poking the channel so a datagram arrives after Start.
            let _ = client.send_to(b"hi", ("127.0.0.1", port)).await;
            match tokio::time::timeout(Duration::from_millis(250), upd_rx.recv()).await {
                Ok(Some(UiUpdate::Event(RuntimeEvent::ChannelStarted(eid)))) if eid == id => {
                    started = true;
                }
                Ok(Some(UiUpdate::Snapshot(sid, _))) if sid == id => got_snapshot = true,
                // The scrollback bytes ride the incremental delta, not the snapshot.
                Ok(Some(UiUpdate::StreamDelta(sid, delta))) if sid == id => {
                    // A new generation is forwarded even before its first byte so
                    // the GUI can clear stale data from a previous run promptly.
                    got_stream |= !delta.bytes.is_empty();
                }
                Ok(Some(_)) => {}
                Ok(None) => panic!("update stream closed early"),
                Err(_) => {} // tick again
            }
        }

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("driver did not shut down")
            .unwrap();
    }

    /// A Start that can't bind (two channels on one UDP port) reports the reason
    /// to the UI instead of leaving the channel Faulted with no explanation.
    #[tokio::test]
    async fn starting_two_channels_on_one_udp_port_reports_the_conflict() {
        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut upd_rx) = update_lanes(64);
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let driver = Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {}));
        let handle = tokio::spawn(driver.run());

        async fn next(rx: &mut UpdateReceiver) -> UiUpdate {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("driver update timed out")
                .expect("update stream closed")
        }

        let port = free_udp_port();

        // First channel binds the port and starts.
        cmd_tx
            .send(UiCommand::AddChannel(Box::new(udp_config(port))))
            .await
            .unwrap();
        let id1 = loop {
            if let UiUpdate::ChannelAdded(id, ..) = next(&mut upd_rx).await {
                break id;
            }
        };
        cmd_tx.send(UiCommand::Start(id1)).await.unwrap();
        loop {
            if let UiUpdate::Event(RuntimeEvent::ChannelStarted(e)) = next(&mut upd_rx).await {
                if e == id1 {
                    break;
                }
            }
        }

        // Second channel on the same port can't bind — the driver says why.
        cmd_tx
            .send(UiCommand::AddChannel(Box::new(udp_config(port))))
            .await
            .unwrap();
        let id2 = loop {
            if let UiUpdate::ChannelAdded(id, ..) = next(&mut upd_rx).await {
                if id != id1 {
                    break id;
                }
            }
        };
        cmd_tx.send(UiCommand::Start(id2)).await.unwrap();
        let reason = loop {
            if let UiUpdate::ChannelError(e, msg) = next(&mut upd_rx).await {
                if e == id2 {
                    break msg;
                }
            }
        };
        assert!(!reason.is_empty(), "the bind conflict reason is reported");

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    /// A unique temp profile path per call (parallel tests must not collide).
    fn temp_profile_path() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "listener-bridge-profile-{}-{n}.toml",
            std::process::id()
        ))
    }

    /// A channel that could not load is listed, written back unchanged by a
    /// save, and left out of the next save once removed (§71). Before, the
    /// first save after the load dropped it from the file.
    #[tokio::test]
    async fn a_channel_that_could_not_load_is_kept_until_removed() {
        async fn next(rx: &mut UpdateReceiver) -> UiUpdate {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("driver update timed out")
                .expect("update stream closed")
        }
        async fn save(cmd_tx: &CommandSender, rx: &mut UpdateReceiver) -> Profile {
            let path = temp_profile_path();
            cmd_tx
                .send(UiCommand::SaveProfile(path.clone()))
                .await
                .unwrap();
            loop {
                match next(rx).await {
                    UiUpdate::ProfileSaved(_) => break,
                    // The load's own notice of the channel it skipped.
                    UiUpdate::ProfileError(e) if e.starts_with("Loaded") => {}
                    UiUpdate::ProfileError(e) => panic!("save errored: {e}"),
                    _ => {}
                }
            }
            let saved = Profile::load(&path).unwrap();
            let _ = std::fs::remove_file(&path);
            saved
        }

        let mut good = udp_config(free_udp_port());
        good.name = crate::core::ChannelName::new("Good");
        let mut bad = udp_config(free_udp_port());
        bad.name = crate::core::ChannelName::new("Bad");
        bad.retention = crate::config::RetentionConfig::default(); // unbounded: invalid
        let mut profile = Profile::new("kept");
        profile.channels = vec![good, bad.clone()];
        let path = temp_profile_path();
        profile.save(&path).unwrap();

        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut upd_rx) = update_lanes(64);
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let handle =
            tokio::spawn(Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {})).run());
        cmd_tx
            .send(UiCommand::LoadProfile(path.clone()))
            .await
            .unwrap();
        let kept_id = loop {
            if let UiUpdate::KeptChannels(kept) = next(&mut upd_rx).await {
                assert_eq!(kept.len(), 1);
                assert_eq!(kept[0].0, "Bad");
                break kept[0].2;
            }
        };
        let saved = save(&cmd_tx, &mut upd_rx).await;
        assert_eq!(
            saved.channels.len(),
            2,
            "the save writes the kept channel back"
        );
        assert!(saved.channels.contains(&bad), "unchanged");

        cmd_tx.send(UiCommand::ForgetKept(kept_id)).await.unwrap();
        loop {
            if let UiUpdate::KeptChannels(kept) = next(&mut upd_rx).await {
                assert!(kept.is_empty());
                break;
            }
        }
        let saved = save(&cmd_tx, &mut upd_rx).await;
        assert_eq!(saved.channels.len(), 1, "a removed channel is left out");

        let _ = std::fs::remove_file(&path);
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    /// Save the workspace through the driver, then load it into a fresh driver: the
    /// channels reappear (ChannelAdded), and the load reports the profile name. The
    /// round-trip proves SaveProfile/LoadProfile are wired end to end.
    #[tokio::test]
    async fn save_then_load_round_trips_the_workspace_through_the_driver() {
        async fn next(rx: &mut UpdateReceiver) -> UiUpdate {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("driver update timed out")
                .expect("update stream closed")
        }

        let path = temp_profile_path();

        // First driver: add two channels, then save.
        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut upd_rx) = update_lanes(64);
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let handle =
            tokio::spawn(Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {})).run());

        // Distinct names (§6, ADR-014) — the GUI auto-suffixes on add, but this test
        // sends raw AddChannel, so name them so neither is skipped as a duplicate on load.
        let mut c1 = udp_config(free_udp_port());
        c1.name = crate::core::ChannelName::new("Chan_A");
        let mut c2 = udp_config(free_udp_port());
        c2.name = crate::core::ChannelName::new("Chan_B");
        cmd_tx
            .send(UiCommand::AddChannel(Box::new(c1)))
            .await
            .unwrap();
        cmd_tx
            .send(UiCommand::AddChannel(Box::new(c2)))
            .await
            .unwrap();
        // Drain the two ChannelAdded acks, keeping the first channel's id + config.
        let mut added = 0;
        let mut first: Option<(ChannelId, ChannelConfig)> = None;
        while added < 2 {
            if let UiUpdate::ChannelAdded(cid, _, _, config) = next(&mut upd_rx).await {
                first.get_or_insert((cid, *config));
                added += 1;
            }
        }
        // Set a non-default scroll buffer + Raw recording settings on the first channel
        // (the live-config commands) so we can prove they survive save→load.
        let (first_id, first_config) = first.unwrap();
        let mut retention = first_config.retention.clone();
        retention.byte_limit = Some(32 * 1024);
        cmd_tx
            .send(UiCommand::SetViewConfig(
                first_id,
                Box::new(first_config.display.clone()),
                Box::new(retention),
            ))
            .await
            .unwrap();
        let mut raw = first_config.raw_recording.clone();
        raw.destination = Some(std::path::PathBuf::from("rec.raw"));
        raw.enabled = true; // "Record on start"
        cmd_tx
            .send(UiCommand::SetRawRecordingConfig(first_id, Box::new(raw)))
            .await
            .unwrap();
        cmd_tx
            .send(UiCommand::SaveProfile(path.clone()))
            .await
            .unwrap();
        let saved = loop {
            match next(&mut upd_rx).await {
                UiUpdate::ProfileSaved(p) => break p,
                UiUpdate::ProfileError(e) => panic!("save errored: {e}"),
                _ => {}
            }
        };
        assert_eq!(saved, path);
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;

        // Second, fresh driver: load the saved profile; the channels come back.
        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut upd_rx) = update_lanes(64);
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let handle =
            tokio::spawn(Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {})).run());

        cmd_tx
            .send(UiCommand::LoadProfile(path.clone()))
            .await
            .unwrap();
        let mut loaded_channels = 0;
        let mut saw_scroll_buffer = false;
        let mut saw_raw_recording = false;
        let name = loop {
            match next(&mut upd_rx).await {
                UiUpdate::ChannelAdded(_, _, _, config) => {
                    loaded_channels += 1;
                    if config.retention.byte_limit == Some(32 * 1024) {
                        saw_scroll_buffer = true;
                    }
                    if config.raw_recording.enabled
                        && config.raw_recording.destination
                            == Some(std::path::PathBuf::from("rec.raw"))
                    {
                        saw_raw_recording = true;
                    }
                }
                UiUpdate::ProfileLoaded(name) => break name,
                UiUpdate::ProfileError(e) => panic!("load errored: {e}"),
                _ => {}
            }
        };
        assert_eq!(loaded_channels, 2, "both saved channels were re-registered");
        assert!(
            saw_scroll_buffer,
            "the per-channel scroll buffer (retention.byte_limit) survived save→load"
        );
        assert!(
            saw_raw_recording,
            "Raw recording settings (incl. \"record on start\") survived save→load"
        );
        assert_eq!(name, path.file_stem().unwrap().to_str().unwrap());

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        let _ = std::fs::remove_file(&path);
    }

    /// A profile with one UDP channel that records on start to `recordings`.
    fn resume_profile(recordings: &std::path::Path) -> std::path::PathBuf {
        let mut config = udp_config(free_udp_port());
        config.raw_recording.enabled = true;
        config.raw_recording.destination = Some(recordings.to_path_buf());
        config.raw_recording.file_rotation = crate::record::FileRotationPolicy::Daily;
        let mut profile = Profile::new("Logging");
        profile.channels.push(config);
        let path = temp_profile_path();
        profile.save(&path).unwrap();
        path
    }

    #[test]
    fn p1_resume_checks_armed_destination() {
        use crate::config::{MatchAction, MatchCondition, MatchRule, RecordControl, RecordTarget};
        let folder = temp_profile_path().with_extension("absent");
        let path = resume_profile(&folder);
        let (mut profile, _) = Profile::load_with_warnings(&path).unwrap();
        let c = &mut profile.channels[0];
        c.raw_recording.enabled = false;
        c.match_rules.push(MatchRule {
            name: "arm".into(),
            enabled: true,
            condition: MatchCondition::Idle { timeout_ms: 500 },
            actions: vec![MatchAction::Record {
                target: RecordTarget::Raw,
                control: RecordControl::Begin,
            }],
        });
        profile.save(&path).unwrap();
        assert!(resume_check(&path).unwrap_err().contains("marker"));
        assert!(!folder.exists());
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn p1_changed_destination_prevents_device_open() {
        let dir = temp_profile_path().with_extension("recheck");
        std::fs::create_dir_all(&dir).unwrap();
        let path = resume_profile(&dir);
        crate::record::segments::marker_id(&dir, true).unwrap();
        let (profile, _, pins) = resume_check(&path).unwrap();
        let mut listener = Listener::with_default_capacities();
        let config = profile.check_channels().pop().unwrap().unwrap();
        let expected = pins[config.get().name.as_str()].clone();
        let id = listener.add_channel(config);
        listener.pin_resume_destinations(id, expected);
        std::fs::remove_file(dir.join(crate::record::DESTINATION_MARKER)).unwrap();
        crate::record::segments::marker_id(&dir, true).unwrap();
        assert_ne!(pins, resume_check(&path).unwrap().2);
        assert!(matches!(
            listener.start(id).await,
            Err(crate::runtime::listener::OrchestratorError::DestinationChanged(_))
        ));
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_profile_resumes_only_where_its_recordings_went_before() {
        // ADR-045: a missing profile, or a recording folder without its marker —
        // perhaps a mount point whose drive is not there — means nothing starts.
        let recordings = temp_profile_path().with_extension("rec");
        let path = resume_profile(&recordings);
        let refused = resume_check(&path).unwrap_err();
        assert!(
            refused.contains("has no .wiredata-destination marker"),
            "{refused}"
        );

        std::fs::create_dir_all(&recordings).unwrap();
        crate::record::segments::marker_id(&recordings, true).unwrap();
        assert_eq!(resume_check(&path).unwrap().0.name, "Logging");

        let _ = std::fs::remove_file(&path);
        assert!(resume_check(&path)
            .unwrap_err()
            .contains("is no longer there"));
        let _ = std::fs::remove_dir_all(&recordings);
    }

    #[test]
    fn a_profile_that_cannot_resume_says_why_in_words() {
        let mut profile = Profile::new("Dupes");
        for _ in 0..2 {
            let mut config = udp_config(free_udp_port());
            config.name = crate::core::ChannelName::new("Dup");
            profile.channels.push(config);
        }
        let path = temp_profile_path();
        profile.save(&path).unwrap();

        let refused = resume_check(&path).unwrap_err();
        let reasons: Vec<&str> = refused
            .lines()
            .filter(|line| line.starts_with("\"Dup\": "))
            .collect();
        assert_eq!(reasons.len(), 2, "one line per Channel: {refused}");
        for reason in reasons {
            assert!(reason.contains("names must be unique"), "{refused}");
            assert!(!reason.contains("DuplicateChannelName"), "{refused}");
        }

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn resume_loads_the_profile_and_starts_its_channels() {
        async fn next(rx: &mut UpdateReceiver) -> UiUpdate {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("driver update timed out")
                .expect("update stream closed")
        }
        let recordings = temp_profile_path().with_extension("rec");
        std::fs::create_dir_all(&recordings).unwrap();
        crate::record::segments::marker_id(&recordings, true).unwrap();
        let path = resume_profile(&recordings);

        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut upd_rx) = update_lanes(64);
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let handle =
            tokio::spawn(Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {})).run());
        cmd_tx.send(UiCommand::Resume(path.clone())).await.unwrap();

        // The started event rides the periodic lane, so it may arrive after
        // the structural `Resumed`.
        let (mut added, mut started, mut resumed) = (false, false, false);
        while !(added && started && resumed) {
            match next(&mut upd_rx).await {
                UiUpdate::ChannelAdded(..) => added = true,
                UiUpdate::Event(RuntimeEvent::ChannelStarted(_)) => started = true,
                UiUpdate::Resumed(name, _) => {
                    assert_eq!(name, "Logging");
                    resumed = true;
                }
                _ => {}
            }
        }

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&recordings);
    }

    /// A LoadProfile of a missing/invalid file reports ProfileError and leaves the
    /// existing workspace untouched (no channels removed).
    #[tokio::test]
    async fn loading_a_missing_profile_errors_without_touching_the_workspace() {
        async fn next(rx: &mut UpdateReceiver) -> UiUpdate {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("driver update timed out")
                .expect("update stream closed")
        }

        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut upd_rx) = update_lanes(64);
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let handle =
            tokio::spawn(Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {})).run());

        cmd_tx
            .send(UiCommand::AddChannel(Box::new(udp_config(free_udp_port()))))
            .await
            .unwrap();
        loop {
            if let UiUpdate::ChannelAdded(..) = next(&mut upd_rx).await {
                break;
            }
        }

        let missing = std::env::temp_dir().join("listener-no-such-profile.toml");
        let _ = std::fs::remove_file(&missing);
        cmd_tx.send(UiCommand::LoadProfile(missing)).await.unwrap();

        // We get a ProfileError, and crucially no ChannelRemoved beforehand.
        loop {
            match next(&mut upd_rx).await {
                UiUpdate::ProfileError(_) => break,
                UiUpdate::ChannelRemoved(_) => {
                    panic!("a failed load must not tear down the workspace")
                }
                _ => {}
            }
        }

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    /// A hand-edited profile with duplicate channel names loads the valid channels and
    /// skips the duplicates (§71, ADR-014) — the GUI load path validates like the CLI,
    /// rather than registering every channel blindly.
    #[tokio::test]
    async fn loading_a_profile_with_duplicate_names_skips_them_and_loads_the_rest() {
        async fn next(rx: &mut UpdateReceiver) -> UiUpdate {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("driver update timed out")
                .expect("update stream closed")
        }

        // Build a profile: two channels share a name (both invalid), one is unique.
        let mut profile = Profile::new("dupes");
        let mut a = udp_config(free_udp_port());
        a.name = crate::core::ChannelName::new("Dup");
        let mut b = udp_config(free_udp_port());
        b.name = crate::core::ChannelName::new("Dup");
        let mut c = udp_config(free_udp_port());
        c.name = crate::core::ChannelName::new("Unique");
        profile.channels = vec![a, b, c];
        let path = std::env::temp_dir().join(format!("listener-dup-{}.toml", uuid::Uuid::new_v4()));
        profile.save(&path).unwrap();

        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut upd_rx) = update_lanes(64);
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let handle =
            tokio::spawn(Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {})).run());

        cmd_tx
            .send(UiCommand::LoadProfile(path.clone()))
            .await
            .unwrap();

        // Fold every update into the GUI state, as the app does: what the user
        // reads is the status line the updates leave behind, not any one update.
        let mut state = crate::gui::state::AppState::default();
        let mut added = Vec::new();
        loop {
            let update = next(&mut upd_rx).await;
            let loaded = matches!(update, UiUpdate::ProfileLoaded(_));
            if let UiUpdate::ChannelAdded(_, name, _, _) = &update {
                added.push(name.clone());
            }
            state.apply(update);
            if loaded {
                break;
            }
        }
        // The load's updates are queued together, so any that followed
        // ProfileLoaded are already here.
        while let Ok(update) = upd_rx.try_recv() {
            state.apply(update);
        }
        // Only the uniquely-named channel registered; both duplicates were skipped.
        assert_eq!(added, vec!["Unique".to_string()]);
        let status = state.workspace_status().unwrap_or_default();
        assert!(status.contains("“dupes”"), "names the profile: {status}");
        // Each skipped Channel on its own line, its reason in words rather than
        // Rust's debug form.
        let reasons: Vec<&str> = status
            .lines()
            .filter(|line| line.starts_with("\"Dup\": "))
            .collect();
        assert_eq!(reasons.len(), 2, "{status}");
        for reason in reasons {
            assert!(reason.contains("names must be unique"), "{status}");
            assert!(!reason.contains("DuplicateChannelName"), "{status}");
        }

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        let _ = std::fs::remove_file(&path);
    }

    /// Holds profile file work on its blocking thread until released, as a
    /// hung network share would.
    struct FileGate {
        open: std::sync::Mutex<bool>,
        changed: std::sync::Condvar,
    }

    impl FileGate {
        /// A closed gate, and a guard that opens it when dropped, so a failing
        /// test leaves no thread behind to hold up the runtime's shutdown.
        fn closed() -> (std::sync::Arc<Self>, ReleaseOnDrop) {
            let gate = std::sync::Arc::new(Self {
                open: std::sync::Mutex::new(false),
                changed: std::sync::Condvar::new(),
            });
            let guard = ReleaseOnDrop(gate.clone());
            (gate, guard)
        }

        fn hook(self: &std::sync::Arc<Self>) -> FileHook {
            let gate = self.clone();
            Some(std::sync::Arc::new(move || {
                let mut open = gate.open.lock().unwrap();
                while !*open {
                    open = gate.changed.wait(open).unwrap();
                }
            }))
        }

        fn release(&self) {
            *self.open.lock().unwrap() = true;
            self.changed.notify_all();
        }
    }

    struct ReleaseOnDrop(std::sync::Arc<FileGate>);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    /// Wait for three status updates, failing if they stop coming or if any
    /// profile result arrives: the file work is being held.
    async fn three_polls_while_held(upd_rx: &mut UpdateReceiver) {
        let waiting = async {
            let mut polls = 0;
            while polls < 3 {
                match upd_rx.recv().await.expect("the driver keeps running") {
                    UiUpdate::Stats(..) | UiUpdate::Snapshot(..) => polls += 1,
                    UiUpdate::ProfileSaved(_)
                    | UiUpdate::ProfileLoaded(_)
                    | UiUpdate::ProfileError(_) => {
                        panic!("the file work finished while held")
                    }
                    _ => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("status stopped updating while the file work was held");
    }

    /// A driver with `file_hook` installed and one Channel added.
    async fn driver_with_file_hook(
        file_hook: FileHook,
    ) -> (
        CommandSender,
        UpdateReceiver,
        ChannelId,
        tokio::task::JoinHandle<()>,
    ) {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut upd_rx) = update_lanes(4096);
        let mut driver = Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {}));
        driver.file_hook = file_hook;
        let handle = tokio::spawn(driver.run());
        cmd_tx
            .send(UiCommand::AddChannel(Box::new(udp_config(free_udp_port()))))
            .await
            .unwrap();
        let id = loop {
            if let Some(UiUpdate::ChannelAdded(id, ..)) = upd_rx.recv().await {
                break id;
            }
        };
        (cmd_tx, upd_rx, id, handle)
    }

    #[tokio::test]
    async fn p1b_new_fences_pending_profile_work() {
        let recordings = temp_profile_path().with_extension("rec");
        std::fs::create_dir_all(&recordings).unwrap();
        crate::record::segments::marker_id(&recordings, true).unwrap();
        let path = resume_profile(&recordings);
        for request in [
            UiCommand::LoadProfile(path.clone()),
            UiCommand::Resume(path.clone()),
            UiCommand::LoadProfile(temp_profile_path()),
        ] {
            let mut listener = Listener::with_default_capacities();
            let events = listener.take_events().unwrap();
            let (_tx, commands) = command_lanes(8);
            let (updates, mut rx) = update_lanes(64);
            let mut d = Driver::new(listener, events, commands, updates, Box::new(|| {}));
            let (gate, _release) = FileGate::closed();
            d.file_hook = gate.hook();
            d.handle(request).await;
            d.pump().await;
            assert!(d.profile_running);
            d.handle(UiCommand::NewProfile).await;
            d.pump().await;
            d.handle(UiCommand::AddChannel(Box::new(udp_config(free_udp_port()))))
                .await;
            let added = d.channels.clone();
            assert_eq!(added.len(), 1);
            gate.release();
            let done = tokio::time::timeout(Duration::from_secs(5), d.done_rx.recv())
                .await
                .unwrap()
                .unwrap();
            d.on_done(done);
            d.pump().await;
            assert_eq!(d.channels, added);
            assert!(d.steps.is_empty());
            assert!(!read_all(&mut rx).iter().any(|u| matches!(
                u,
                UiUpdate::ProfileLoaded(_) | UiUpdate::ProfileError(_) | UiUpdate::Resumed(..)
            )));
        }
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(recordings.join(".wiredata-destination"));
        let _ = std::fs::remove_dir(recordings);
    }

    #[tokio::test]
    async fn p1b_save_between_replacements_cannot_capture_the_wrong_workspace() {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let (_tx, commands) = command_lanes(8);
        let (updates, mut rx) = update_lanes(64);
        let mut d = Driver::new(listener, events, commands, updates, Box::new(|| {}));
        let first = temp_profile_path();
        let second = temp_profile_path();
        let save = temp_profile_path();
        d.handle(UiCommand::LoadProfile(first)).await;
        d.handle(UiCommand::SaveProfile(save.clone())).await;
        d.handle(UiCommand::LoadProfile(second)).await;
        assert!(read_all(&mut rx)
            .iter()
            .any(|u| matches!(u, UiUpdate::WorkspaceNotice(_))));
        assert_eq!(d.profile_work.len(), 1);
        assert!(!save.exists());
    }

    #[tokio::test]
    async fn p1b_add_during_read_is_explicitly_refused() {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let (_tx, commands) = command_lanes(8);
        let (updates, mut rx) = update_lanes(64);
        let mut d = Driver::new(listener, events, commands, updates, Box::new(|| {}));
        d.handle(UiCommand::LoadProfile(temp_profile_path())).await;
        d.handle(UiCommand::AddChannel(Box::new(udp_config(free_udp_port()))))
            .await;
        assert!(d.channels.is_empty());
        assert!(read_all(&mut rx)
            .iter()
            .any(|u| matches!(u, UiUpdate::WorkspaceNotice(_))));
    }

    #[tokio::test]
    async fn p1b_retained_removal_is_idempotent_across_profiles() {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let (_tx, commands) = command_lanes(8);
        let (updates, _rx) = update_lanes(64);
        let mut d = Driver::new(listener, events, commands, updates, Box::new(|| {}));
        let mut p = Profile::new("kept");
        let mut a = udp_config(free_udp_port());
        a.retention = crate::config::RetentionConfig::default();
        let mut b = udp_config(free_udp_port());
        b.name = a.name.clone();
        b.retention = crate::config::RetentionConfig::default();
        p.channels = vec![a, b.clone()];
        d.owner = Some(d.updates.outcome(None));
        d.register_profile(p.clone(), &[]);
        assert_eq!(d.kept.len(), 2);
        let id = d.kept_list()[0].2;
        for _ in 0..2 {
            d.handle(UiCommand::ForgetKept(id)).await;
        }
        assert_eq!(d.kept.len(), 1);
        let mut saved = Profile::new("kept");
        saved.kept = d.saving_form().kept;
        let file = temp_profile_path();
        saved.save(&file).unwrap();
        assert_eq!(Profile::load(&file).unwrap().channels, vec![b]);
        let _ = std::fs::remove_file(file);
        d.new_profile();
        d.pump().await;
        d.register_profile(p, &[]);
        d.handle(UiCommand::ForgetKept(id)).await;
        assert_eq!(d.kept.len(), 2);
    }

    /// Profile file work that never returns leaves the loop free: status keeps
    /// updating and Shutdown is served and completes. These run in real time:
    /// Tokio's paused clock does not advance while a blocking task is running.
    #[tokio::test]
    async fn a_profile_save_that_never_completes_does_not_stop_status_or_shutdown() {
        let (gate, _release) = FileGate::closed();
        let (cmd_tx, mut upd_rx, _id, handle) = driver_with_file_hook(gate.hook()).await;
        cmd_tx
            .send(UiCommand::SaveProfile(temp_profile_path()))
            .await
            .unwrap();

        three_polls_while_held(&mut upd_rx).await;
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("Shutdown waited for the file work")
            .unwrap();
    }

    /// A profile command issued while one is outstanding waits behind it: a
    /// load queued behind a save of the same file finds the file the save wrote.
    #[tokio::test]
    async fn a_second_profile_command_waits_behind_the_first() {
        let (gate, _release) = FileGate::closed();
        let (cmd_tx, mut upd_rx, _id, handle) = driver_with_file_hook(gate.hook()).await;
        let path = temp_profile_path();
        cmd_tx
            .send(UiCommand::SaveProfile(path.clone()))
            .await
            .unwrap();
        cmd_tx
            .send(UiCommand::LoadProfile(path.clone()))
            .await
            .unwrap();
        // Neither has finished while the first is held.
        three_polls_while_held(&mut upd_rx).await;
        gate.release();
        let mut order = Vec::new();
        while order.len() < 2 {
            match upd_rx.recv().await.expect("the driver keeps running") {
                UiUpdate::ProfileSaved(_) => order.push("saved"),
                UiUpdate::ProfileLoaded(_) => order.push("loaded"),
                UiUpdate::ProfileError(why) => panic!("profile work failed: {why}"),
                _ => {}
            }
        }
        assert_eq!(order, ["saved", "loaded"]);
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
        let _ = std::fs::remove_file(path);
    }

    /// The fake time a poll visit takes in the rotation tests.
    const VISIT: Duration = Duration::from_millis(300);

    /// Run one round over `ids`, each visit taking [`VISIT`] of paused time;
    /// returns the Channels visited.
    async fn run_round(
        rotation: &mut PollRotation,
        ids: &[ChannelId],
        limit: Duration,
    ) -> Vec<ChannelId> {
        let began = tokio::time::Instant::now();
        rotation.begin(ids.len());
        let mut visited = Vec::new();
        while let Some(id) = rotation.next_in_round(ids, began, limit) {
            tokio::time::sleep(VISIT).await;
            visited.push(id);
        }
        visited
    }

    /// With Channels that each take a full request wait, a round ends at the
    /// round limit and the next one starts with the Channels the first left.
    #[tokio::test(start_paused = true)]
    async fn a_poll_round_ends_at_its_limit_and_the_next_starts_where_it_stopped() {
        let ids: Vec<ChannelId> = (0..5).map(|_| ChannelId::new()).collect();
        let mut rotation = PollRotation::default();
        let began = tokio::time::Instant::now();

        let first = run_round(&mut rotation, &ids, POLL_ROUND_LIMIT).await;
        assert_eq!(first, ids[0..2], "two waits fit in the round limit");
        assert!(began.elapsed() <= POLL_ROUND_LIMIT + VISIT);

        let second = run_round(&mut rotation, &ids, POLL_ROUND_LIMIT).await;
        assert_eq!(
            second,
            ids[2..4],
            "the next round starts where this one stopped"
        );
        let third = run_round(&mut rotation, &ids, POLL_ROUND_LIMIT).await;
        assert_eq!(third, [ids[4], ids[0]], "and wraps around the list");
    }

    /// A round over Channels that all answer promptly visits every one, and the
    /// next starts again at the head of the list.
    #[tokio::test(start_paused = true)]
    async fn a_poll_round_over_prompt_channels_visits_them_all() {
        let ids: Vec<ChannelId> = (0..3).map(|_| ChannelId::new()).collect();
        let mut rotation = PollRotation::default();
        // The limit is never reached when nothing takes time.
        let began = tokio::time::Instant::now();
        rotation.begin(ids.len());
        let mut visited = Vec::new();
        while let Some(id) = rotation.next_in_round(&ids, began, POLL_ROUND_LIMIT) {
            visited.push(id);
        }
        assert_eq!(visited, ids);
        rotation.begin(ids.len());
        assert_eq!(
            rotation.next_in_round(&ids, began, POLL_ROUND_LIMIT),
            Some(ids[0])
        );
    }

    /// A round visits at least one Channel, whatever the limit, and no round
    /// is run for an empty list.
    #[tokio::test(start_paused = true)]
    async fn a_poll_round_always_makes_progress() {
        let ids: Vec<ChannelId> = (0..3).map(|_| ChannelId::new()).collect();
        let mut rotation = PollRotation::default();
        let visited = run_round(&mut rotation, &ids, Duration::ZERO).await;
        assert_eq!(visited, ids[0..1]);
        let visited = run_round(&mut rotation, &ids, Duration::ZERO).await;
        assert_eq!(visited, ids[1..2]);
        assert!(run_round(&mut rotation, &[], POLL_ROUND_LIMIT)
            .await
            .is_empty());
    }

    /// Dropping the command sender ends the driver (the App closed).
    #[tokio::test]
    async fn dropping_the_command_sender_stops_the_driver() {
        let (cmd_tx, cmd_rx) = command_lanes(4);
        let (upd_tx, _upd_rx) = update_lanes(16);
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let driver = Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {}));
        let handle = tokio::spawn(driver.run());

        drop(cmd_tx); // the App is gone
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("driver did not stop when the command channel closed")
            .unwrap();
    }

    /// `CommitAndStart` recovers a Faulted channel through the driver in one command:
    /// no client-side Stop choreography, and the GUI sees the channel come up. Drives
    /// the channel to Faulted with a bad bind, then commits a good config + starts.
    #[tokio::test]
    async fn commit_and_start_recovers_a_faulted_channel_through_the_driver() {
        async fn next(rx: &mut UpdateReceiver) -> UiUpdate {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("driver update timed out")
                .expect("update stream closed")
        }

        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut upd_rx) = update_lanes(64);
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let handle =
            tokio::spawn(Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {})).run());

        // A channel whose bind address is invalid → Start faults it.
        let mut bad = udp_config(free_udp_port());
        if let InterfaceConfig::Udp(udp) = &mut bad.interface {
            udp.bind_address = UNBINDABLE.to_string();
        }
        cmd_tx
            .send(UiCommand::AddChannel(Box::new(bad)))
            .await
            .unwrap();
        let id = loop {
            if let UiUpdate::ChannelAdded(id, ..) = next(&mut upd_rx).await {
                break id;
            }
        };
        cmd_tx.send(UiCommand::Start(id)).await.unwrap();
        // Observe the fault (forwarded as an Event).
        loop {
            if let UiUpdate::Event(RuntimeEvent::ChannelFaulted(fid)) = next(&mut upd_rx).await {
                assert_eq!(fid, id);
                break;
            }
        }

        // One CommitAndStart with a good config recovers and starts — no manual Stop.
        cmd_tx
            .send(UiCommand::CommitAndStart {
                id,
                config: Some(Box::new(udp_config(free_udp_port()))),
                start: true,
            })
            .await
            .unwrap();
        // We see the reconfigure echo and a ChannelStarted (the recovery worked).
        let mut reconfigured = false;
        let mut started = false;
        while !(reconfigured && started) {
            match next(&mut upd_rx).await {
                UiUpdate::ChannelReconfigured(rid, ..) if rid == id => reconfigured = true,
                UiUpdate::Event(RuntimeEvent::ChannelStarted(sid)) if sid == id => started = true,
                UiUpdate::ChannelError(eid, msg) if eid == id => {
                    panic!("commit_and_start should have recovered the channel, got: {msg}")
                }
                _ => {}
            }
        }

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    /// §67: the driver says a profile is unsaved exactly when a Save would
    /// write something other than the profile as last loaded or saved, so an
    /// edit undone by hand clears it, and New and Load start saved. It says
    /// so when that changes, and an idle workspace sends nothing.
    #[tokio::test]
    async fn unsaved_means_a_save_would_write_something_new() {
        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut rx) = update_lanes(256);
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let handle =
            tokio::spawn(Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {})).run());

        /// What the window was last told, as it folds every update.
        struct Told {
            unsaved: Option<bool>,
        }
        impl Told {
            fn take(&mut self, update: &UiUpdate) {
                match update {
                    UiUpdate::Unsaved(said) => self.unsaved = Some(*said),
                    UiUpdate::ProfileError(why) => panic!("{why}"),
                    _ => {}
                }
            }
            /// The flag once several poll rounds pass with nothing new.
            async fn settled(&mut self, rx: &mut UpdateReceiver) -> bool {
                let end = tokio::time::Instant::now() + SNAPSHOT_INTERVAL * 5;
                while let Ok(Some(update)) = tokio::time::timeout_at(end, rx.recv()).await {
                    self.take(&update);
                }
                self.unsaved.expect("the driver said whether it is unsaved")
            }
            async fn added(&mut self, rx: &mut UpdateReceiver) -> ChannelId {
                loop {
                    let update = rx.recv().await.expect("the driver keeps running");
                    self.take(&update);
                    if let UiUpdate::ChannelAdded(id, ..) = update {
                        return id;
                    }
                }
            }
        }
        let mut told = Told { unsaved: None };

        assert!(!told.settled(&mut rx).await, "an empty workspace at launch");
        let mut config = udp_config(free_udp_port());
        config.name = ChannelName::new("A");
        cmd_tx
            .send(UiCommand::AddChannel(Box::new(config.clone())))
            .await
            .unwrap();
        let id = told.added(&mut rx).await;
        assert!(told.settled(&mut rx).await, "an added channel");

        let path = temp_profile_path();
        cmd_tx
            .send(UiCommand::SaveProfile(path.clone()))
            .await
            .unwrap();
        assert!(!told.settled(&mut rx).await, "saved");

        // A rename, and the same rename undone.
        for (name, unsaved) in [("B", true), ("A", false)] {
            cmd_tx
                .send(UiCommand::Rename(id, ChannelName::new(name)))
                .await
                .unwrap();
            assert_eq!(told.settled(&mut rx).await, unsaved, "renamed {name}");
        }

        // A commit of other settings.
        let mut moved = config.clone();
        if let InterfaceConfig::Udp(udp) = &mut moved.interface {
            udp.port = free_udp_port();
        }
        cmd_tx
            .send(UiCommand::CommitAndStart {
                id,
                config: Some(Box::new(moved)),
                start: false,
            })
            .await
            .unwrap();
        assert!(told.settled(&mut rx).await, "a committed port");

        cmd_tx.send(UiCommand::NewProfile).await.unwrap();
        assert!(!told.settled(&mut rx).await, "after New");

        cmd_tx
            .send(UiCommand::LoadProfile(path.clone()))
            .await
            .unwrap();
        let id = told.added(&mut rx).await;
        assert!(!told.settled(&mut rx).await, "a loaded profile");
        cmd_tx.send(UiCommand::RemoveChannel(id)).await.unwrap();
        assert!(told.settled(&mut rx).await, "a removed channel");

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        let _ = std::fs::remove_file(&path);
    }

    /// §6 and LL-3 through the window's path: a running channel's rename is
    /// refused, as is another channel's rename to a name in use, each with
    /// the kept name put back; Apply & Restart with a new name still lands,
    /// after its Stop.
    #[tokio::test]
    async fn the_window_renames_only_a_stopped_channel_to_a_free_name() {
        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut upd_rx) = update_lanes(64);
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let handle =
            tokio::spawn(Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {})).run());
        async fn next(rx: &mut UpdateReceiver) -> UiUpdate {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("driver update timed out")
                .expect("update stream closed")
        }
        let add = |name: &str| {
            let mut config = udp_config(free_udp_port());
            config.name = ChannelName::new(name);
            config
        };
        let (a, b) = (add("A"), add("B"));
        let mut ids = Vec::new();
        for config in [a.clone(), b] {
            cmd_tx
                .send(UiCommand::AddChannel(Box::new(config)))
                .await
                .unwrap();
            ids.push(loop {
                if let UiUpdate::ChannelAdded(id, ..) = next(&mut upd_rx).await {
                    break id;
                }
            });
        }
        let (a_id, b_id) = (ids[0], ids[1]);
        cmd_tx
            .send(UiCommand::CommitAndStart {
                id: a_id,
                config: Some(Box::new(a)),
                start: true,
            })
            .await
            .unwrap();
        loop {
            if let UiUpdate::Event(RuntimeEvent::ChannelStarted(id)) = next(&mut upd_rx).await {
                if id == a_id {
                    break;
                }
            }
        }
        let refused = async |rx: &mut UpdateReceiver, want: ChannelId| loop {
            if let UiUpdate::RenameRefused(id, kept, why) = next(rx).await {
                if id == want {
                    break (kept, why);
                }
            }
        };
        cmd_tx
            .send(UiCommand::Rename(a_id, ChannelName::new("A1")))
            .await
            .unwrap();
        let (kept, why) = refused(&mut upd_rx, a_id).await;
        assert_eq!(kept, "A");
        assert!(why.contains("only while it is stopped"), "{why}");
        cmd_tx
            .send(UiCommand::Rename(b_id, ChannelName::new("A")))
            .await
            .unwrap();
        assert_eq!(refused(&mut upd_rx, b_id).await.0, "B");

        // A start carrying the refused name, as the Name box once kept it,
        // is refused too: the channel keeps its name and does not start.
        let mut taken = add("A");
        taken.name = ChannelName::new("A");
        cmd_tx
            .send(UiCommand::CommitAndStart {
                id: b_id,
                config: Some(Box::new(taken)),
                start: true,
            })
            .await
            .unwrap();
        loop {
            match next(&mut upd_rx).await {
                UiUpdate::ChannelError(id, _) if id == b_id => break,
                UiUpdate::Event(RuntimeEvent::ChannelStarted(id)) if id == b_id => {
                    panic!("a start under a taken name must be refused")
                }
                UiUpdate::ChannelReconfigured(id, ..) if id == b_id => {
                    panic!("a taken name must not be committed")
                }
                _ => {}
            }
        }

        // Apply & Restart stops the channel before its commit lands, so a
        // new name goes through it.
        let mut renamed = add("A2");
        renamed.name = ChannelName::new("A2");
        cmd_tx
            .send(UiCommand::CommitAndStart {
                id: a_id,
                config: Some(Box::new(renamed)),
                start: true,
            })
            .await
            .unwrap();
        loop {
            match next(&mut upd_rx).await {
                UiUpdate::ChannelReconfigured(id, _, config) if id == a_id => {
                    assert_eq!(config.name.as_str(), "A2");
                    break;
                }
                UiUpdate::ChannelError(id, why) if id == a_id => panic!("{why}"),
                _ => {}
            }
        }

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    /// LP-1: the rule editor's "+ Add rule" makes an empty pattern, which the
    /// check refuses. Committing it must change nothing: no stop, no restart,
    /// the reasons on the Channel, and the stored config still the old one.
    #[tokio::test]
    async fn a_commit_that_fails_the_check_queues_nothing() {
        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut upd_rx) = update_lanes(64);
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let driver = Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {}));
        let handle = tokio::spawn(driver.run());
        async fn next(rx: &mut UpdateReceiver) -> UiUpdate {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("driver update timed out")
                .expect("update stream closed")
        }

        let good = udp_config(free_udp_port());
        cmd_tx
            .send(UiCommand::AddChannel(Box::new(good.clone())))
            .await
            .unwrap();
        let id = loop {
            if let UiUpdate::ChannelAdded(id, ..) = next(&mut upd_rx).await {
                break id;
            }
        };
        let mut bad = good.clone();
        bad.match_rules.push(crate::config::MatchRule {
            name: "new rule".into(),
            enabled: true,
            condition: crate::config::MatchCondition::BytePattern {
                pattern: Vec::new(),
            },
            actions: Vec::new(),
        });
        cmd_tx
            .send(UiCommand::CommitAndStart {
                id,
                config: Some(Box::new(bad)),
                start: true,
            })
            .await
            .unwrap();
        loop {
            match next(&mut upd_rx).await {
                UiUpdate::ChannelError(eid, msg) if eid == id => {
                    assert!(msg.contains("pattern is empty"), "{msg}");
                    break;
                }
                UiUpdate::ChannelReconfigured(rid, ..) if rid == id => {
                    panic!("an invalid config was committed")
                }
                UiUpdate::Event(RuntimeEvent::ChannelStarted(sid)) if sid == id => {
                    panic!("a refused commit still started the channel")
                }
                _ => {}
            }
        }
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    #[test]
    fn one_time_results_survive_a_full_periodic_lane() {
        let (tx, mut rx) = update_lanes(1);
        let id = ChannelId::new();
        let telemetry = || UiUpdate::ControlLines(id, SerialControlLines::default());
        assert!(tx.send_test(telemetry()), "the first periodic update fits");
        assert!(
            !tx.send_test(telemetry()),
            "a periodic update past capacity is dropped"
        );

        let config = udp_config(10110);
        assert!(tx.send_test(UiUpdate::ChannelAdded(
            id,
            "A".into(),
            "details".into(),
            Box::new(config.clone())
        )));
        assert!(tx.send_test(UiUpdate::ChannelReconfigured(
            id,
            "details".into(),
            Box::new(config)
        )));
        assert!(tx.send_test(UiUpdate::ChannelRenamed(id, "B".into())));
        assert!(tx.send_test(UiUpdate::ChannelRemoved(id)));
        assert!(tx.send_test(UiUpdate::ProfileError("x".into())));

        let mut kinds = Vec::new();
        while let Ok(update) = rx.try_recv() {
            kinds.push(match update {
                UiUpdate::ChannelAdded(..) => "added",
                UiUpdate::ChannelReconfigured(..) => "reconfigured",
                UiUpdate::ChannelRenamed(..) => "renamed",
                UiUpdate::ChannelRemoved(_) => "removed",
                UiUpdate::ProfileError(_) => "error",
                UiUpdate::ControlLines(..) => "telemetry",
                other => panic!("unexpected {other:?}"),
            });
        }
        // Every one-time result arrives, in the order sent, before the one
        // periodic update that fit.
        assert_eq!(
            kinds,
            [
                "added",
                "reconfigured",
                "renamed",
                "removed",
                "error",
                "telemetry"
            ]
        );
    }

    #[test]
    fn the_reliable_lane_is_applied_before_the_periodic_lane() {
        let (tx, mut rx) = update_lanes(8);
        let id = ChannelId::new();
        // Telemetry is queued first, yet must not be applied ahead of the
        // ChannelAdded it refers to.
        assert!(tx.send_test(UiUpdate::ControlLines(id, SerialControlLines::default())));
        assert!(tx.send_test(UiUpdate::ChannelAdded(
            id,
            "A".into(),
            "details".into(),
            Box::new(udp_config(10110))
        )));
        assert!(matches!(rx.try_recv(), Ok(UiUpdate::ChannelAdded(..))));
        assert!(matches!(rx.try_recv(), Ok(UiUpdate::ControlLines(..))));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn waiting_for_an_update_also_prefers_the_reliable_lane() {
        let (tx, mut rx) = update_lanes(8);
        let id = ChannelId::new();
        assert!(tx.send_test(UiUpdate::ControlLines(id, SerialControlLines::default())));
        assert!(tx.send_test(UiUpdate::ChannelRemoved(id)));
        assert!(matches!(rx.recv().await, Some(UiUpdate::ChannelRemoved(_))));
        assert!(matches!(rx.recv().await, Some(UiUpdate::ControlLines(..))));
        drop(tx);
        assert!(rx.recv().await.is_none());
    }

    fn running_stats(id: ChannelId) -> UiUpdate {
        use crate::runtime::{ChannelActivity, ChannelStats, ChunkShape, DurationHistogram};
        use crate::runtime::{Provenance, QueueDepth, TransportHealth};
        UiUpdate::Stats(
            id,
            Box::new(ChannelStats {
                provenance: Provenance::Fresh,
                state: ChannelState::Running,
                reconnect_pending: false,
                reconnect: None,
                activity: ChannelActivity {
                    last_data_at: None,
                    bytes_per_sec: 0.0,
                    total_bytes: 0,
                },
                event_count: 0,
                warning_count: 0,
                error_count: 0,
                raw_recording: None,
                display_recording: None,
                display_paused: false,
                match_boundary_saves: 0,
                match_limit_hits: 0,
                ingest_delay: DurationHistogram::default(),
                recent_ingest_delay: DurationHistogram::default(),
                ingest_processing: DurationHistogram::default(),
                recent_ingest_processing: DurationHistogram::default(),
                chunk_shape: ChunkShape::default(),
                transport_health: TransportHealth::default(),
                ingest_queue: QueueDepth::default(),
                raw_recording_queue: None,
                incomplete_recording_evidence: false,
                raw_recording_status: None,
                display_recording_status: None,
            }),
        )
    }

    #[test]
    fn running_stats_queued_before_a_stop_leave_the_model_stopped() {
        use crate::gui::state::{AppState, ChannelStatus};
        let (tx, mut rx) = update_lanes(8);
        let mut state = AppState::default();
        let id = ChannelId::new();
        assert!(tx.send_test(UiUpdate::ChannelAdded(
            id,
            "A".into(),
            "details".into(),
            Box::new(udp_config(10110))
        )));
        assert!(tx.send_test(running_stats(id)));
        assert!(tx.send_test(UiUpdate::Event(RuntimeEvent::ChannelStopped(id))));
        while let Ok(update) = rx.try_recv() {
            state.apply(update);
        }
        assert_eq!(state.channel(id).unwrap().status, ChannelStatus::Stopped);
    }

    #[test]
    fn the_reliable_lane_receives_no_runtime_events() {
        let (tx, mut rx) = update_lanes(1);
        let id = ChannelId::new();
        let events = [
            RuntimeEvent::ChannelStarted(id),
            RuntimeEvent::ChannelStopped(id),
            RuntimeEvent::ChannelFaulted(id),
            RuntimeEvent::RecordingFaulted(id, crate::core::RecordingTap::Raw),
            RuntimeEvent::RecordingStarted(id, crate::core::RecordingTap::Raw),
            RuntimeEvent::ChannelReconnecting(id, 1),
            RuntimeEvent::ChannelReconnected(id),
        ];
        for event in events {
            assert!(UiUpdate::Event(event.clone()).is_periodic(), "{event:?}");
            // Only the first fits the one-slot periodic lane; none may reach
            // the unbounded lane, so the rest are dropped.
            tx.send_test(UiUpdate::Event(event));
        }
        let mut received = 0;
        while rx.try_recv().is_ok() {
            received += 1;
        }
        assert_eq!(received, 1, "events never ride the reliable lane");
    }

    #[test]
    fn a_full_periodic_queue_drops_events_and_telemetry_but_not_structural_results() {
        let (tx, mut rx) = update_lanes(1);
        let id = ChannelId::new();
        assert!(tx.send_test(running_stats(id)));
        assert!(!tx.send_test(running_stats(id)), "telemetry is dropped");
        assert!(
            !tx.send_test(UiUpdate::Event(RuntimeEvent::ChannelStopped(id))),
            "an event is dropped"
        );
        assert!(tx.send_test(UiUpdate::ChannelRemoved(id)));
        assert!(tx.send_test(UiUpdate::ChannelError(id, "x".into())));
        assert!(matches!(rx.try_recv(), Ok(UiUpdate::ChannelRemoved(_))));
        assert!(matches!(rx.try_recv(), Ok(UiUpdate::ChannelError(..))));
        assert!(matches!(rx.try_recv(), Ok(UiUpdate::Stats(..))));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn stale_telemetry_for_a_removed_channel_is_ignored_and_ids_are_not_reused() {
        use crate::gui::state::AppState;
        let mut state = AppState::default();
        let id = ChannelId::new();
        let added =
            |id| UiUpdate::ChannelAdded(id, "A".into(), "d".into(), Box::new(udp_config(10110)));
        state.apply(added(id));
        state.apply(UiUpdate::ChannelRemoved(id));
        // Telemetry queued before the removal is applied after it.
        state.apply(UiUpdate::ControlLines(id, SerialControlLines::default()));
        assert!(state.channel_ids().is_empty());
        // A channel added again is a different id, so the stale update above
        // can never land on it.
        let again = ChannelId::new();
        assert_ne!(id, again);
        state.apply(added(again));
        assert_eq!(state.channel_ids(), vec![again]);
    }

    /// A channel that leaves retention unset is registered with the profile's
    /// default, and a channel with its own value keeps it.
    #[tokio::test]
    async fn registering_a_profile_applies_its_defaults_to_the_channels() {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let (_cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, mut upd_rx) = update_lanes(64);
        let mut driver = Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {}));

        let mut inherits = udp_config(free_udp_port());
        inherits.name = ChannelName::new("Inherits");
        inherits.retention = crate::config::RetentionConfig::default();
        let mut own = udp_config(free_udp_port());
        own.name = ChannelName::new("Own");
        own.retention = crate::config::RetentionConfig::with_byte_limit(1_000);
        let mut profile = Profile::new("defaults");
        profile.channels = vec![inherits, own];
        profile.defaults.retention = Some(crate::config::RetentionConfig::with_byte_limit(4_096));

        // As a Load does it: its command owns what it sends.
        driver.owner = Some(driver.updates.outcome(None));
        let ids = driver.register_profile(profile, &[]);
        let limit = |id| driver.listener.config(id).unwrap().retention.byte_limit;
        assert_eq!(limit(ids[0]), Some(4_096));
        assert_eq!(limit(ids[1]), Some(1_000));
        // The GUI's copy of the config says the same, so a Save writes it.
        let mut echoed = Vec::new();
        while let Ok(update) = upd_rx.try_recv() {
            if let UiUpdate::ChannelAdded(_, _, _, config) = update {
                echoed.push(config.retention.byte_limit);
            }
        }
        assert_eq!(echoed, vec![Some(4_096), Some(1_000)]);
    }

    // ---- Linemon's hidden Channel (spec §50.3) ----

    fn udp_port_of(config: &ChannelConfig) -> u16 {
        match &config.interface {
            InterfaceConfig::Udp(udp) => udp.port,
            InterfaceConfig::Serial(_) => unreachable!("these tests use UDP"),
        }
    }

    /// A driver that is stepped by hand, not run, so a test can look between
    /// steps. Every interface open takes `open_takes`.
    fn stepped_driver(open_takes: Duration) -> Driver {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        listener.delay_opens_for_test(open_takes);
        let (_cmd_tx, cmd_rx) = command_lanes(8);
        let (upd_tx, _upd_rx) = update_lanes(256);
        Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {}))
    }

    /// Land the step running off the loop, then run what that unblocks.
    async fn land_one_step(driver: &mut Driver) {
        let done = driver.done_rx.recv().await.expect("a step is running");
        driver.on_done(done);
        driver.pump().await;
    }

    async fn open_linemon(driver: &mut Driver, port: u16) {
        driver
            .handle(UiCommand::LinemonOpen(
                uuid::Uuid::new_v4(),
                Box::new(udp_config(port)),
            ))
            .await;
        driver.pump().await;
    }

    /// Three opens while the first is in flight leave one waiting request, the
    /// newest, and the earlier two are never committed.
    #[tokio::test(start_paused = true)]
    async fn rapid_linemon_opens_keep_only_the_newest_waiting() {
        let mut driver = stepped_driver(Duration::from_secs(10));
        let ports: Vec<u16> = (0..4).map(|_| free_udp_port()).collect();
        open_linemon(&mut driver, ports[0]).await;
        let id = driver.linemon.as_ref().expect("registered").id;
        assert!(driver.steps[&id].running(), "the first open is in flight");

        for port in &ports[1..] {
            open_linemon(&mut driver, *port).await;
            assert!(
                driver.steps[&id].queue.is_empty(),
                "a request waits beside the queue, never in it"
            );
            let waiting = driver.linemon.as_ref().and_then(|l| l.waiting.as_ref());
            let Some(LinemonRequest::Open(_, config)) = waiting else {
                panic!("the newest open waits");
            };
            assert_eq!(udp_port_of(config), *port);
        }
        assert_eq!(udp_port_of(driver.listener.config(id).unwrap()), ports[0]);

        // The first open lands; the waiting request stops it, then commits.
        land_one_step(&mut driver).await;
        assert_eq!(driver.listener.state(id), Some(ChannelState::Stopping));
        land_one_step(&mut driver).await;
        assert_eq!(
            udp_port_of(driver.listener.config(id).unwrap()),
            ports[3],
            "only the newest config was applied"
        );
        land_one_step(&mut driver).await;
        assert_eq!(driver.listener.state(id), Some(ChannelState::Running));
        assert!(driver.linemon.as_ref().unwrap().waiting.is_none());
        assert!(driver.steps.is_empty());
        driver.listener.shutdown().await;
    }

    /// A close that arrives during an open replaces the waiting open.
    #[tokio::test(start_paused = true)]
    async fn a_linemon_close_wins_over_an_older_waiting_open() {
        let mut driver = stepped_driver(Duration::from_secs(10));
        open_linemon(&mut driver, free_udp_port()).await;
        let id = driver.linemon.as_ref().unwrap().id;
        open_linemon(&mut driver, free_udp_port()).await;
        driver.handle(UiCommand::LinemonClose).await;
        driver.pump().await;
        assert!(matches!(
            driver.linemon.as_ref().unwrap().waiting,
            Some(LinemonRequest::Close)
        ));
        land_one_step(&mut driver).await;
        land_one_step(&mut driver).await;
        assert_eq!(driver.listener.state(id), Some(ChannelState::Stopped));
        assert!(driver.steps.is_empty());
    }

    /// The hidden Channel is registered under its own name, whatever the
    /// config carried, and with no recording.
    #[tokio::test]
    async fn the_hidden_channel_is_named_linemon_and_never_records() {
        let mut driver = stepped_driver(Duration::ZERO);
        let mut config = udp_config(free_udp_port());
        config.name = ChannelName::new("UDP_Channel");
        config.raw_recording.enabled = true;
        config.display_recording.enabled = true;
        driver
            .handle(UiCommand::LinemonOpen(
                uuid::Uuid::new_v4(),
                Box::new(config),
            ))
            .await;
        let id = driver.linemon.as_ref().unwrap().id;
        let stored = driver.listener.config(id).unwrap();
        assert_eq!(stored.name.as_str(), "Linemon");
        assert!(!stored.raw_recording.enabled && !stored.display_recording.enabled);
        assert!(driver.channels.is_empty(), "not in the user's Channels");
    }

    /// A driver run as the GUI runs it.
    fn run_driver() -> (CommandSender, UpdateReceiver, tokio::task::JoinHandle<()>) {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let (cmd_tx, cmd_rx) = command_lanes(16);
        let (upd_tx, upd_rx) = update_lanes(4096);
        let handle =
            tokio::spawn(Driver::new(listener, events, cmd_rx, upd_tx, Box::new(|| {})).run());
        (cmd_tx, upd_rx, handle)
    }

    async fn next_update(rx: &mut UpdateReceiver, wait: Duration) -> Option<UiUpdate> {
        tokio::time::timeout(wait, rx.recv()).await.ok().flatten()
    }

    /// The Channel an ordinary (non-Linemon) update is about, if it is about one.
    fn ordinary_channel(update: &UiUpdate) -> Option<ChannelId> {
        match update {
            UiUpdate::ChannelAdded(id, ..)
            | UiUpdate::ChannelReconfigured(id, ..)
            | UiUpdate::ChannelRenamed(id, _)
            | UiUpdate::RenameRefused(id, ..)
            | UiUpdate::ChannelRemoved(id)
            | UiUpdate::ChannelError(id, _)
            | UiUpdate::Snapshot(id, _)
            | UiUpdate::Stats(id, _)
            | UiUpdate::ControlLines(id, _)
            | UiUpdate::StreamDelta(id, _) => Some(*id),
            UiUpdate::Event(event) => Some(event_channel(event)),
            _ => None,
        }
    }

    /// Wait until a Linemon snapshot says Running, and return the datagram
    /// target's port for convenience. Panics after five seconds, or on a
    /// Linemon error.
    async fn until_linemon_running(rx: &mut UpdateReceiver) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            match next_update(rx, Duration::from_millis(250)).await {
                Some(UiUpdate::Linemon(_, LinemonUpdate::Snapshot(snap)))
                    if snap.state == ChannelState::Running =>
                {
                    return;
                }
                Some(UiUpdate::Linemon(_, LinemonUpdate::Error(why))) => {
                    panic!("Linemon did not open: {why}")
                }
                _ => {}
            }
        }
        panic!("Linemon did not reach Running");
    }

    /// Send datagrams to `port` until a Linemon stream update carries bytes.
    async fn until_linemon_bytes(rx: &mut UpdateReceiver, port: u16) -> Vec<u8> {
        let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let _ = client.send_to(b"linemon", ("127.0.0.1", port)).await;
            if let Some(UiUpdate::Linemon(_, LinemonUpdate::Stream(delta))) =
                next_update(rx, Duration::from_millis(250)).await
            {
                if !delta.bytes.is_empty() {
                    return delta.bytes.to_vec();
                }
            }
        }
        panic!("no Linemon stream bytes arrived on port {port}");
    }

    fn port_is_free(port: u16) -> bool {
        std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok()
    }

    /// Linemon's stream and snapshot reach the GUI as Linemon updates; no
    /// ordinary update is about its Channel; and a saved profile, Stop all and
    /// New leave it alone.
    #[tokio::test]
    async fn linemon_updates_stay_apart_from_the_workspace() {
        let (cmd_tx, mut rx, handle) = run_driver();
        cmd_tx
            .send(UiCommand::AddChannel(Box::new(udp_config(free_udp_port()))))
            .await
            .unwrap();
        let user = loop {
            if let Some(UiUpdate::ChannelAdded(id, ..)) =
                next_update(&mut rx, Duration::from_secs(5)).await
            {
                break id;
            }
        };

        let port = free_udp_port();
        cmd_tx
            .send(UiCommand::LinemonOpen(
                uuid::Uuid::new_v4(),
                Box::new(udp_config(port)),
            ))
            .await
            .unwrap();
        let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (mut snapshot, mut stream) = (false, false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !(snapshot && stream) {
            assert!(tokio::time::Instant::now() < deadline, "no Linemon updates");
            let _ = client.send_to(b"hello", ("127.0.0.1", port)).await;
            let Some(update) = next_update(&mut rx, Duration::from_millis(250)).await else {
                continue;
            };
            match &update {
                UiUpdate::Linemon(_, LinemonUpdate::Snapshot(_)) => snapshot = true,
                UiUpdate::Linemon(_, LinemonUpdate::Stream(delta)) => {
                    stream |= !delta.bytes.is_empty();
                }
                UiUpdate::Linemon(_, LinemonUpdate::Error(why)) => panic!("{why}"),
                other => assert!(
                    ordinary_channel(other).is_none_or(|id| id == user),
                    "an ordinary update is about the hidden Channel: {other:?}"
                ),
            }
        }

        // Save: the profile holds the user's Channel and not Linemon's.
        let path = temp_profile_path();
        cmd_tx
            .send(UiCommand::SaveProfile(path.clone()))
            .await
            .unwrap();
        loop {
            match next_update(&mut rx, Duration::from_secs(5)).await {
                Some(UiUpdate::ProfileSaved(_)) => break,
                Some(UiUpdate::ProfileError(why)) => panic!("{why}"),
                Some(other) => assert!(ordinary_channel(&other).is_none_or(|id| id == user)),
                None => panic!("no save result"),
            }
        }
        let (saved, _) = Profile::load_with_warnings(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(saved.channels.len(), 1);
        assert_eq!(saved.channels[0].name.as_str(), "UDP_Channel");

        // Stop all and New tear down the workspace; Linemon keeps running.
        cmd_tx.send(UiCommand::StopAll).await.unwrap();
        cmd_tx.send(UiCommand::NewProfile).await.unwrap();
        loop {
            match next_update(&mut rx, Duration::from_secs(5)).await {
                Some(UiUpdate::ChannelRemoved(id)) => {
                    assert_eq!(id, user);
                    break;
                }
                Some(UiUpdate::Linemon(_, LinemonUpdate::Snapshot(snap))) => {
                    assert_eq!(snap.state, ChannelState::Running);
                }
                Some(_) => {}
                None => panic!("no removal"),
            }
        }
        until_linemon_running(&mut rx).await;
        assert!(!port_is_free(port), "Linemon still holds its port");

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    /// A second open with another config restarts the hidden Channel on it.
    #[tokio::test]
    async fn a_second_linemon_open_restarts_on_the_new_config() {
        let (cmd_tx, mut rx, handle) = run_driver();
        let (first, second) = (free_udp_port(), free_udp_port());
        cmd_tx
            .send(UiCommand::LinemonOpen(
                uuid::Uuid::new_v4(),
                Box::new(udp_config(first)),
            ))
            .await
            .unwrap();
        until_linemon_running(&mut rx).await;
        assert!(!port_is_free(first));

        cmd_tx
            .send(UiCommand::LinemonOpen(
                uuid::Uuid::new_v4(),
                Box::new(udp_config(second)),
            ))
            .await
            .unwrap();
        let bytes = until_linemon_bytes(&mut rx, second).await;
        assert!(bytes.ends_with(b"linemon"));
        assert!(port_is_free(first), "the old port was released");
        assert!(!port_is_free(second));

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    /// Close stops the hidden Channel and its updates, and keeps it registered
    /// so the next open reuses it.
    #[tokio::test]
    async fn closing_linemon_stops_the_channel_and_its_updates() {
        let (cmd_tx, mut rx, handle) = run_driver();
        let port = free_udp_port();
        cmd_tx
            .send(UiCommand::LinemonOpen(
                uuid::Uuid::new_v4(),
                Box::new(udp_config(port)),
            ))
            .await
            .unwrap();
        until_linemon_running(&mut rx).await;

        cmd_tx.send(UiCommand::LinemonClose).await.unwrap();
        // A reliable result is sent after the close was handled; what was
        // queued before it is old.
        cmd_tx.send(UiCommand::ListLocalAddresses).await.unwrap();
        loop {
            if let Some(UiUpdate::LocalAddresses(_)) =
                next_update(&mut rx, Duration::from_secs(5)).await
            {
                break;
            }
        }
        while rx.try_recv().is_ok() {}
        // Several poll rounds pass.
        tokio::time::sleep(Duration::from_millis(900)).await;
        if let Ok(update) = rx.try_recv() {
            panic!("an update arrived after the close: {update:?}");
        }
        assert!(port_is_free(port), "the port was released");

        // The same hidden Channel opens again.
        cmd_tx
            .send(UiCommand::LinemonOpen(
                uuid::Uuid::new_v4(),
                Box::new(udp_config(port)),
            ))
            .await
            .unwrap();
        until_linemon_running(&mut rx).await;

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    /// A port that cannot be opened comes back as a Linemon error, in the
    /// start path's own words and with no ordinary Channel error.
    #[tokio::test]
    async fn a_failed_linemon_open_is_a_linemon_error() {
        let (cmd_tx, mut rx, handle) = run_driver();
        let port = free_udp_port();
        let _held = std::net::UdpSocket::bind(("127.0.0.1", port)).unwrap();
        cmd_tx
            .send(UiCommand::LinemonOpen(
                uuid::Uuid::new_v4(),
                Box::new(udp_config(port)),
            ))
            .await
            .unwrap();
        let why = loop {
            match next_update(&mut rx, Duration::from_secs(5)).await {
                Some(UiUpdate::Linemon(_, LinemonUpdate::Error(why))) => break why,
                Some(UiUpdate::ChannelError(_, why)) => panic!("an ordinary error: {why}"),
                Some(_) => {}
                None => panic!("no error arrived"),
            }
        };
        assert!(why.contains("failed to bind interface"), "{why}");
        assert!(why.starts_with("failed"), "no Channel-name prefix: {why}");

        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    /// Shutdown stops the hidden Channel along with the rest.
    #[tokio::test]
    async fn shutdown_stops_linemons_channel() {
        let (cmd_tx, mut rx, handle) = run_driver();
        let port = free_udp_port();
        cmd_tx
            .send(UiCommand::LinemonOpen(
                uuid::Uuid::new_v4(),
                Box::new(udp_config(port)),
            ))
            .await
            .unwrap();
        until_linemon_running(&mut rx).await;
        assert!(!port_is_free(port));
        cmd_tx.send(UiCommand::Shutdown).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("the driver stopped")
            .unwrap();
        assert!(port_is_free(port), "Shutdown released the port");
    }

    #[test]
    fn linemon_stream_is_periodic_and_its_error_is_not() {
        let stream = UiUpdate::Linemon(
            uuid::Uuid::nil(),
            LinemonUpdate::Stream(Box::new(StreamDelta {
                generation: 1,
                base_offset: 0,
                bytes: std::sync::Arc::from(&[][..]),
                end_offset: 0,
                marks: Vec::new(),
            })),
        );
        assert!(stream.is_periodic());
        let error = UiUpdate::Linemon(uuid::Uuid::nil(), LinemonUpdate::Error("x".to_string()));
        assert!(!error.is_periodic());
    }
}
