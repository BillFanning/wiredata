//! Per-Channel stream pipeline (spec §102, §99.1, §108).
//!
//! One stage: each received chunk fans out, non-blocking, to the raw-recording
//! tap (§53), the stream scrollback (§87), per-view display recording (§54),
//! find/trigger evaluation (§50.2), and diagnostics. There is no extraction,
//! metadata, or decoding stage (ADR-010) — the bytes are never reframed.
//!
//! Acquisition priority (§5.9, §100): every edge here is non-blocking — the
//! scrollback ring drops oldest, a recorder faults on overflow. The only edge
//! permitted to stall the reader is the Transport→Pipeline channel (§97.1),
//! the bounded `tokio::sync::mpsc` that feeds [`run_channel`].

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::matchrule::{FiredRule, MatchRuleSet};
use super::release::{Anchor, Piece, Release, Released};
use super::snapshot::{MarkRender, TriggeredMatch, ViewMark};

use tokio::sync::mpsc::{Receiver, Sender};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::activity::ActivityMeter;
use super::snapshot::{
    ChannelSnapshot, ChannelStats, DiagnosticsSnapshot, PipelineRequest, QueueDepth,
    RecordingStatus, StreamDelta,
};
use super::telemetry::{
    ChunkShape, CounterAvailability, DurationHistogram, RecentDurationHistogram,
    SerialStallSummary, TransportHealth,
};
use crate::config::limits::{
    capacity_error, MAX_INGEST_CHUNKS, MAX_RECORDING_QUEUE_BYTES, MAX_UI_EVENTS,
};
use crate::config::{
    LimitError, MarkPosition, MarkTimestampStyle, MatchAction, MatchRule, RecordControl,
    RecordTarget, RetentionConfig,
};

use crate::core::{zda_sentence, ChannelId, ChunkTime, RecordingState, RecordingTap, RuntimeEvent};
use crate::diagnostics::{Diagnostic, DiagnosticLog, DiagnosticSeverity};
use crate::display::{
    AnnotationPlacement, DisplayView, RenderAnnotation, RenderedOutput, StreamRenderer,
};
use crate::record::file_rotation::next_period_start;
use crate::record::{
    local_time, start_recording, DisplaySegments, FileRotationPolicy, Finalized, OpenKind,
    OverwritePolicy, RawSegments, RecorderReport, Recording, SegmentPlan, StreamPos, Timings,
    DEFAULT_QUEUE_BUDGET,
};
use crate::transport::udp::SharedPortStatus;
use crate::transport::{ReceivedData, SerialStallState, TransportNotice, STALL_WARNING};
use wiredata_ui::format::{compact_duration, thousands};

use super::lifecycle::{Lane, Run};
use super::queue::DropOldestQueue;

/// Rebase the Mark annotations (absolute offsets) that fall on the bytes
/// `chunk_offset..chunk_offset + chunk_len` onto offsets within them, for a
/// render (§50.2). An annotation belongs to a span only if its byte is in
/// it: one on the byte just past a Stop cut is not in the stopped span.
fn render_annotations_for_chunk(
    marks: &[Anchor],
    chunk_offset: u64,
    chunk_len: usize,
) -> Vec<RenderAnnotation> {
    marks
        .iter()
        .filter_map(|m| {
            let within = m.offset.checked_sub(chunk_offset)? as usize;
            (within < chunk_len).then(|| RenderAnnotation {
                offset: within,
                placement: if m.before {
                    AnnotationPlacement::Before
                } else {
                    AnnotationPlacement::After
                },
                text: m.text.clone(),
            })
        })
        .collect()
}

/// How often a Notify rule that keeps firing writes a line again (ADR-108):
/// the first firing at once, then at most one line per interval, with how
/// many firings it did not write. A rule that matches every sentence fires
/// many times a second, and the event log is never pruned (talker ADR-069).
const NOTIFY_LOG_EVERY: Duration = Duration::from_secs(5 * 60);

/// A Notify rule's last line, for [`NOTIFY_LOG_EVERY`].
struct NotifyLog {
    /// The rule as its lines name it.
    label: String,
    severity: DiagnosticSeverity,
    /// When a line about it was last written.
    logged_at: Instant,
    /// Firings since that line that were not written.
    unlogged: u64,
}

/// "1 more time", "2 more times": a count of firings a Notify line did not
/// write.
/// Where this run's lines about datagrams the operating system dropped have
/// got to (ADR-111): the first rise at once, then at most one line per
/// [`NOTIFY_LOG_EVERY`] with the count since the last line.
#[derive(Default)]
struct KernelDropLog {
    /// This run's socket count as last reported.
    seen: u64,
    /// The count the last line brought the log up to.
    logged: u64,
    /// When that line was written; `None` before the first.
    logged_at: Option<Instant>,
    /// Whether this run has said that it cannot count them.
    uncountable_said: bool,
}

/// `count` datagrams, with `more` between them when given, and the noun
/// agreeing.
fn datagrams(count: u64, more: &str) -> String {
    let noun = if count == 1 { "datagram" } else { "datagrams" };
    format!("{} {more}{noun}", thousands(count))
}

fn more_times(count: u64) -> String {
    let times = if count == 1 { "time" } else { "times" };
    format!("{} more {times}", thousands(count))
}

/// How a diagnostic names a match rule: by its configured name, in quotes, so
/// two rules on one channel can be told apart; a rule with no name is just a
/// match rule.
fn rule_label(name: &str) -> String {
    if name.is_empty() {
        "match rule".to_owned()
    } else {
        format!("match rule '{name}'")
    }
}

/// The marker line a bare `Mark` writes into the Display Recording and the
/// view (§50.2), naming its rule as a Notify line does (ADR-086). Framed with
/// explicit newlines: the recorder appends verbatim (ADR-018), so the marker
/// provides its own line breaks.
fn mark_line(rule_name: &str, byte_offset: Option<u64>) -> String {
    let rule = if rule_name.is_empty() {
        String::new()
    } else {
        format!(" rule='{rule_name}'")
    };
    let offset = byte_offset
        .map(|n| format!(" offset={n}"))
        .unwrap_or_default();
    format!("\n\u{2039}MARK{rule}{offset}\u{203a}\n")
}

/// Which recordings a read's firings drive with a `Record` action placed in
/// the stream: Raw, then Display. Those recordings take the read's bytes when
/// the actions are applied.
fn held_taps(fired: &[FiredRule]) -> (bool, bool) {
    let (mut raw, mut display) = (false, false);
    for rule in fired.iter().filter(|rule| rule.match_offset.is_some()) {
        for action in rule.actions.iter() {
            if let MatchAction::Record { target, .. } = action {
                raw |= matches!(target, RecordTarget::Raw | RecordTarget::Both);
                display |= matches!(target, RecordTarget::Display | RecordTarget::Both);
            }
        }
    }
    (raw, display)
}

/// Bounded capacities for a Channel's fan-out edges (§99, §124), within the
/// limits (ADR-048). Built only by [`PipelineCapacities::new`] or `Default`, so
/// a pipeline never runs with a zero-sized queue or past its stated worst
/// case. Reads go through to the checked [`CapacityRequest`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PipelineCapacities(CapacityRequest);

/// Pipeline capacities as requested, before [`PipelineCapacities::new`] checks
/// them against the limits (ADR-048).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapacityRequest {
    /// The bounded Transport→Pipeline queue — the only edge that may stall the
    /// reader (§97.1, §99).
    pub ingest: usize,
    /// Stream scrollback (§87): how many of the most recent received bytes to
    /// keep for display. Byte-capped — there are no Message boundaries (§18).
    pub stream_display: usize,
    /// Each recording's queue to its recorder, in bytes (ADR-043).
    pub recording_queue_budget: usize,
    /// Per-type retained-diagnostic limits (§88): events, warnings, errors.
    /// Always set, because a recurring diagnostic (a flapping warning, a
    /// per-occurrence `Notify` rule) would otherwise grow the log — and the
    /// full-log snapshot clone (§137, 5 Hz) — for weeks (§124).
    pub event_retention: usize,
    pub warning_retention: usize,
    pub error_retention: usize,
    /// Runtime→UI event stream ([`RuntimeEvent`], §137).
    pub events: usize,
}

/// Default per-severity retained-diagnostic limit (§88): plenty of history for
/// review, small enough that the 5 Hz full-log snapshot clone stays cheap.
const DIAGNOSTIC_RETENTION: usize = 500;

impl Default for CapacityRequest {
    fn default() -> Self {
        Self {
            ingest: 256,
            stream_display: 128 * 1024,
            recording_queue_budget: DEFAULT_QUEUE_BUDGET,
            event_retention: DIAGNOSTIC_RETENTION,
            warning_retention: DIAGNOSTIC_RETENTION,
            error_retention: DIAGNOSTIC_RETENTION,
            events: 256,
        }
    }
}

impl std::ops::Deref for PipelineCapacities {
    type Target = CapacityRequest;

    fn deref(&self) -> &CapacityRequest {
        &self.0
    }
}

impl PipelineCapacities {
    /// Check `request` against the limits (ADR-048): every queue holds
    /// something and stays within its bound, and scrollback and diagnostics
    /// stay within the profile limits (§71). The first value out of bounds is
    /// the error.
    pub fn new(request: CapacityRequest) -> Result<Self, LimitError> {
        let retention = RetentionConfig {
            byte_limit: Some(request.stream_display),
            event_limit: Some(request.event_retention),
            warning_limit: Some(request.warning_retention),
            error_limit: Some(request.error_retention),
        };
        let first = retention
            .limit_errors()
            .into_iter()
            .chain(capacity_error(
                "receive queue",
                request.ingest,
                MAX_INGEST_CHUNKS,
            ))
            .chain(capacity_error(
                "recording queue",
                request.recording_queue_budget,
                MAX_RECORDING_QUEUE_BYTES,
            ))
            .chain(capacity_error("event queue", request.events, MAX_UI_EVENTS))
            .next();
        match first {
            Some(error) => Err(error),
            None => Ok(Self(request)),
        }
    }

    /// These capacities with a Channel's own retention in place of the
    /// defaults (§80), checked again.
    pub fn with_retention(self, retention: &RetentionConfig) -> Result<Self, LimitError> {
        Self::new(CapacityRequest {
            stream_display: retention.byte_limit.unwrap_or(self.stream_display),
            event_retention: retention.event_limit.unwrap_or(self.event_retention),
            warning_retention: retention.warning_limit.unwrap_or(self.warning_retention),
            error_retention: retention.error_limit.unwrap_or(self.error_retention),
            ..self.0
        })
    }
}

/// A handle to a Channel's Display pause state (§11). Cloneable and shareable
/// across the pipeline-task boundary: a UI/orchestrator holds a clone and flips
/// pause/resume without a command channel into the pipeline.
#[derive(Clone, Debug)]
pub struct DisplayPause {
    paused: Arc<AtomicBool>,
}

impl DisplayPause {
    fn new_active() -> Self {
        Self {
            paused: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Pause the Display: it stops accumulating new stream bytes. Reception and
    /// recording are unaffected (§50).
    pub fn pause(&self) {
        self.paused.store(true, Ordering::Relaxed);
    }

    pub fn resume(&self) {
        self.paused.store(false, Ordering::Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }
}

/// The Display Recording's state: its **streaming** renderer (per-recording
/// state so the `.disp` is the exact rendered stream, ADR-018) plus the
/// display-recording handle (§54). Recording runs regardless of pause (§58).
struct ViewRecorder {
    renderer: StreamRenderer,
    recording: Recording<RenderedOutput>,
}

/// A detached recorder stop's outcome: the arguments
/// [`ChannelPipeline::note_recording_stop`] needs to report it honestly —
/// `(tap, how it ended, announce_clean, generation, episodes_already_counted)`.
type RetiredRecording = (RecordingTap, Finalized, bool, Arc<()>, u64);

#[derive(Clone, Copy, PartialEq, Eq)]
enum BeginOrigin {
    User,
    Automatic,
}

/// One Channel's stream pipeline (§102). Driven synchronously via
/// [`ChannelPipeline::ingest`]; [`run_channel`] is the async loop around it.
pub struct ChannelPipeline {
    channel_id: ChannelId,
    /// What the Channel's open reserved: the recorders' file calls and the
    /// destination checks run on its lanes, and hold it until they end.
    run: Run,
    /// The Channel's name, as diagnostics and the event log state it (§118).
    channel_name: String,
    /// Opaque identity for this pipeline run. Stream offsets restart at zero for
    /// every fresh pipeline, so the GUI needs an identity alongside the offset to
    /// reject stale deltas without confusing them with a restart.
    stream_generation: u64,
    /// The Channel's one Display View (§48): its pause state. The displayed
    /// content is the shared stream scrollback (§87), which holds the history.
    display_pause: DisplayPause,
    /// The Display Recording (§54), `None` when it is off.
    display_recorder: Option<ViewRecorder>,
    /// Retained diagnostics, count-limited per type (§88).
    diagnostics: DiagnosticLog,
    /// Last shared diagnostics snapshot and the log revision it was built from,
    /// so repeated polls of an unchanged log cost an `Arc` clone (§124).
    diagnostics_cache: Option<(u64, Arc<DiagnosticsSnapshot>)>,
    /// Raw Recording handle (§53). `None` when recording is off. A fault gaps
    /// it rather than ending it (§56.1).
    raw_recorder: Option<Recording<Arc<ReceivedData>>>,
    /// Queue high-water mark retained after a Raw recorder is finalized or
    /// restarted. The active handle owns the live counter; this preserves its
    /// run-level evidence after that handle is gone.
    raw_recording_queue_history: Option<QueueDepth>,
    /// The Raw tap's settings and the state around them (§53).
    raw: Tap<RawRecordingSettings>,
    /// The Display tap's, for a live Display begin (§54, ADR-012).
    display: Tap<DisplayRecordingSettings>,
    /// Per-Channel liveness facts (§91.1): rolling throughput + last-data time.
    activity: ActivityMeter,
    /// Post-read capture to pipeline-start delay, accumulated without retaining
    /// individual samples.
    ingest_delay: DurationHistogram,
    recent_ingest_delay: RecentDurationHistogram,
    /// Pipeline-start through completion of synchronous per-chunk work.
    ingest_processing: DurationHistogram,
    recent_ingest_processing: RecentDurationHistogram,
    /// Cumulative read-chunk sizes and post-read completion gaps for this run.
    chunk_shape: ChunkShape,
    last_read_completed_at: Option<Instant>,
    transport_health: TransportHealth,
    /// Reader-owned Serial stall truth. `None` for non-Serial transports.
    serial_stall_state: Option<SerialStallState>,
    events: Option<Sender<RuntimeEvent>>,
    /// Every recording fault and gap this run raises, counted whether or not
    /// its event reaches the queue (LC-2).
    recording_faults: super::channel::RecordingFaultTally,
    /// Every rule firing this run, counted by the rule's place in the list,
    /// for the CLI's summary (ADR-108).
    match_firings: super::channel::MatchFiringTally,
    /// The Notify lines this run has written, by the rule's place in the
    /// list, for [`NOTIFY_LOG_EVERY`] (ADR-108).
    notify_log: HashMap<usize, NotifyLog>,
    /// Datagrams the operating system dropped, over every run of the
    /// Channel, for the CLI's summary (ADR-111).
    kernel_drops: super::channel::KernelDropTally,
    /// This run's lines about those drops (ADR-111).
    kernel_drop_log: KernelDropLog,
    socket_drops: Option<crate::transport::udp::SocketDrops>,
    /// Compiled find/trigger rules (§50.2, §165); empty when none are configured.
    match_rules: MatchRuleSet,
    /// Whether this run has already noted a boundary split (§50.2). Only the
    /// first is noted; every split is still counted in `match_boundary_saves`.
    boundary_split_noted: bool,
    /// Bounded log of recent rule firings, surfaced in the snapshot (§165).
    recent_matches: DropOldestQueue<TriggeredMatch>,
    /// `Record` actions queued by rule evaluation, applied asynchronously by
    /// [`apply_pending_records`](Self::apply_pending_records) (file I/O is async).
    pending_record_controls: Vec<PendingRecord>,
    /// The read the queued `Record` actions fired in, when they fired in one.
    held_read: Option<HeldRead>,
    /// Bytes not yet given to the view and the Display recording, because
    /// they could still start a match that places something before it
    /// (§50.2, ADR-102).
    release: Release,
    // Only annotations whose bytes remain in the cross-read matcher carry.
    released_marks: Vec<Anchor>,
    /// Whether this read lets go of every held byte: it fired a Pause.
    release_now: bool,
    /// The view offset the next read's first byte gets, counting bytes still
    /// held: a byte's place in the view is fixed when it arrives.
    view_assigned: u64,
    /// The view's Mark annotations, oldest first, each with the view's end
    /// when it was placed, so a delta sends those placed since its cursor
    /// (ADR-102). Dropped with their bytes, and at most [`MAX_VIEW_MARKS`].
    view_marks: VecDeque<(u64, ViewMark)>,
    /// Whether the warning for a read cut off at the firing limit has been
    /// recorded this run; later ones are counted only.
    match_limit_noted: bool,
    /// Recorder stops detached from the acquisition loop (§56, and §142's
    /// never-block-the-producer rule): each task drains its recorder's
    /// accepted backlog and finalizes off the pipeline task, yielding the
    /// arguments for [`note_recording_stop`](Self::note_recording_stop).
    /// `run_channel` reaps completions between reads; `begin_*` and `finish`
    /// drain first, so a new file never opens while its predecessor is still
    /// closing and a channel stop still reports every outcome (§56.1).
    retiring: JoinSet<RetiredRecording>,
    closing_files: Vec<(PathBuf, tokio::task::AbortHandle)>,
    retirement_deadline: Option<tokio::time::Instant>,
    cancellation: CancellationToken,
    /// Set when [`finish`](Self::finish) gave up at the stop grace: the end of
    /// a recording may be missing, though the task itself ended.
    finalization_abandoned: bool,
    incomplete_recording_evidence: bool,
    /// Anchor for the `Idle` condition before any data has arrived (§50.2): idle is
    /// measured from the last data, or from this instant when none has arrived yet.
    created_at: Instant,
    /// The stream scrollback (§87): the most recent received bytes, verbatim.
    /// Trimmed from the front to `stream_cap` bytes.
    stream_buf: VecDeque<u8>,
    stream_cap: usize,
    /// Total bytes evicted from the front of `stream_buf` since Start. The absolute
    /// stream offset of `stream_buf[0]` is exactly this value, so a consumer holding
    /// an absolute cursor can ask for "bytes since N" and we can locate N in the ring
    /// (or tell it its cursor was evicted). `stream_dropped + stream_buf.len()` is the
    /// absolute end offset.
    stream_dropped: u64,
    /// Ingest queue occupancy (§99) reported by `run_channel` each loop turn: the most
    /// recent depth/capacity and the high-water mark since Start. Surfaced in
    /// `ChannelStats.ingest_queue` for stress testing — a rising `peak` is the first
    /// sign reception is outrunning the pipeline.
    ingest_depth: usize,
    ingest_peak: usize,
    ingest_capacity: usize,
}

/// One recording tap's settings and the state kept around them.
struct Tap<S> {
    /// The settings used to build the recording on demand (§50.2, lazy-create:
    /// nothing on disk until a `Begin` fires). `None` = no destination set, so
    /// a begin faults.
    settings: Option<S>,
    /// A begin with no destination leaves no recorder, so the recording state
    /// would otherwise read back as "off". This sticky flag makes it read
    /// `Faulted` instead (so the GUI shows ⚠, not ■). Cleared on a begin or a
    /// stop.
    begin_faulted: bool,
    generation: Arc<()>,
    episodes_seen: u64,
    automatic_begins_suppressed: u64,
    last_refusal: Option<(String, Instant)>,
    /// "Record on start" (§53, §54): when set, `run_channel` begins once at
    /// startup, through the same path as the live Record toggle, so a start
    /// failure (e.g. Refuse over an existing file) records a diagnostic and
    /// emits `RecordingFaulted` — it doesn't fail silently.
    auto_begin: bool,
    /// The running recording's destination as the disk check last saw it
    /// (§56.2): free space and the recording's size.
    disk: DiskWatch,
}

impl<S> Default for Tap<S> {
    fn default() -> Self {
        Self {
            settings: None,
            begin_faulted: false,
            generation: Arc::new(()),
            episodes_seen: 0,
            automatic_begins_suppressed: 0,
            last_refusal: None,
            auto_begin: false,
            disk: DiskWatch::default(),
        }
    }
}

/// A `Record` action queued for asynchronous application (§50.2).
struct PendingRecord {
    target: RecordTarget,
    control: RecordControl,
    /// Where in the stream the action takes effect: a Begin at its match's
    /// first byte and a Stop just past its match's last byte, so the trigger
    /// is recorded either way. `None` for an `Idle` firing, which acts
    /// between reads.
    at: Option<u64>,
}

/// A read that fired `Record` actions (§50.2). Its bytes are not offered to
/// the recorders those actions drive until the actions are applied, so that
/// recording begins and stops at the matches, not at the ends of the read.
struct HeldRead {
    data: Arc<ReceivedData>,
    /// Stream offset of the read's first byte.
    offset: u64,
    /// The stream just before the read, ending at `offset`: the start of a
    /// trigger that began in an earlier read.
    before: Vec<u8>,
    prior_marks: Vec<Anchor>,
    /// The pieces released with the read, with their Mark annotations, for
    /// the Display recording: bytes an earlier read held come first
    /// (ADR-102), each piece with its own read's arrival time.
    released: Vec<Released>,
    /// Whether the Raw recording waits for this read's actions.
    raw: bool,
    /// Whether the Display recording does.
    display: bool,
}

/// What a tap adds to the shared recording settings: its file extension and
/// the fields only it has.
pub trait TapExtra {
    /// The recording's file extension, with the dot.
    const EXT: &'static str;
}

/// The settings needed to build a recording when a `Record { Begin }` fires
/// (§50.2, §165) — destination, overwrite, rotation, queue budget and size cap,
/// packaged so they can be sent to the pipeline task (which runs on
/// its own async task and can't read the config directly). Built from the
/// channel's recording config, either at channel start or — for a live toggle —
/// read from the editor at click time (ADR-012). `X` is the tap's own part.
#[derive(Clone, Debug)]
pub struct RecordingSettings<X> {
    pub destination: PathBuf,
    pub channel_name: String,
    pub overwrite: OverwritePolicy,
    pub file_rotation: FileRotationPolicy,
    /// The recording queue's budget, in bytes (ADR-043).
    pub queue_budget: usize,
    /// The soft size cap per file, in bytes (§59).
    pub size_cap: u64,
    /// What only this tap has.
    pub extra: X,
}

impl<X: TapExtra> RecordingSettings<X> {
    fn plan(&self) -> SegmentPlan {
        SegmentPlan {
            destination: self.destination.clone(),
            channel: self.channel_name.clone(),
            ext: X::EXT.to_owned(),
            rotation: self.file_rotation,
            overwrite: self.overwrite,
            size_cap: Some(self.size_cap),
        }
    }
}

/// The Raw tap's own settings (§53).
#[derive(Clone, Debug)]
pub struct RawExtra {
    pub timestamps: bool,
}

impl TapExtra for RawExtra {
    const EXT: &'static str = ".raw";
}

/// The Display tap's own settings (§54, ADR-012/-013): the renderer — the
/// `.disp` records a *view's* rendered output, so the begin must know how that
/// view renders — and whether to mark gaps.
#[derive(Clone, Debug)]
pub struct DisplayExtra {
    pub renderer: DisplayView,
    /// Write a `‹GAP …›` line where the recording resumes after lost bytes.
    pub mark_gaps: bool,
}

impl TapExtra for DisplayExtra {
    const EXT: &'static str = ".disp";
}

/// The Raw recording's settings.
pub type RawRecordingSettings = RecordingSettings<RawExtra>;
/// The Display recording's settings.
pub type DisplayRecordingSettings = RecordingSettings<DisplayExtra>;

/// How long a begin waits for detached predecessor stops (see
/// `land_retiring_before_begin`).
const RETIRE_WAIT: Duration = Duration::from_secs(2);

/// Bound on the retained recent-match log (§165) — generous but constant (§124).
const RECENT_MATCHES_CAP: usize = 256;

/// How many Mark annotations the view keeps, as the window does.
const MAX_VIEW_MARKS: usize = 4096;
static NEXT_STREAM_GENERATION: AtomicU64 = AtomicU64::new(1);

impl ChannelPipeline {
    /// The pipeline of the run `run` reserved.
    pub fn new(channel_id: ChannelId, caps: PipelineCapacities, run: Run) -> Self {
        Self {
            channel_id,
            run,
            // A Channel without a configured name is named
            // by its UUID; `with_channel_name` replaces it.
            channel_name: channel_id.to_string(),
            stream_generation: NEXT_STREAM_GENERATION.fetch_add(1, Ordering::Relaxed),
            display_pause: DisplayPause::new_active(),
            display_recorder: None,
            diagnostics: DiagnosticLog::new(
                Some(caps.event_retention),
                Some(caps.warning_retention),
                Some(caps.error_retention),
            )
            .for_channel(channel_id.to_string(), channel_id),
            diagnostics_cache: None,
            raw_recorder: None,
            raw_recording_queue_history: None,
            raw: Tap::default(),
            display: Tap::default(),
            activity: ActivityMeter::new(),
            ingest_delay: DurationHistogram::default(),
            recent_ingest_delay: RecentDurationHistogram::default(),
            ingest_processing: DurationHistogram::default(),
            recent_ingest_processing: RecentDurationHistogram::default(),
            chunk_shape: ChunkShape::default(),
            last_read_completed_at: None,
            transport_health: TransportHealth::default(),
            serial_stall_state: None,
            events: None,
            recording_faults: super::channel::RecordingFaultTally::default(),
            match_firings: super::channel::MatchFiringTally::default(),
            notify_log: HashMap::new(),
            kernel_drops: super::channel::KernelDropTally::default(),
            kernel_drop_log: KernelDropLog::default(),
            socket_drops: None,
            match_rules: MatchRuleSet::compile(&[]),
            boundary_split_noted: false,
            recent_matches: DropOldestQueue::with_capacity(RECENT_MATCHES_CAP),
            pending_record_controls: Vec::new(),
            held_read: None,
            release: Release::default(),
            released_marks: Vec::new(),
            release_now: false,
            view_assigned: 0,
            view_marks: VecDeque::new(),
            match_limit_noted: false,
            retiring: JoinSet::new(),
            closing_files: Vec::new(),
            retirement_deadline: None,
            cancellation: CancellationToken::new(),
            finalization_abandoned: false,
            incomplete_recording_evidence: false,
            created_at: Instant::now(),
            stream_buf: VecDeque::new(),
            stream_cap: caps.stream_display,
            stream_dropped: 0,
            ingest_depth: 0,
            ingest_peak: 0,
            ingest_capacity: caps.ingest,
        }
    }

    /// Record the ingest queue's occupancy (§99), tracking the high-water mark — called
    /// by `run_channel` each loop turn with the live `Receiver` depth/capacity. The
    /// receiver lives in `run_channel`, not here, so it is pushed in rather than polled.
    pub fn record_ingest_depth(&mut self, current: usize, capacity: usize) {
        self.ingest_depth = current;
        self.ingest_capacity = capacity;
        self.ingest_peak = self.ingest_peak.max(current);
    }

    /// Name the Channel in diagnostics and the event log (§118). Call before the
    /// pipeline records anything.
    pub fn with_channel_name(mut self, name: impl Into<String>) -> Self {
        self.channel_name = name.into();
        self.diagnostics = self
            .diagnostics
            .for_channel(self.channel_name.clone(), self.channel_id);
        self
    }

    /// Attach compiled find/trigger rules (§50.2, §165). `BytePattern` rules are
    /// evaluated per chunk; `Idle` via a timer. Actions are presentation/control only.
    pub fn with_match_rules(mut self, rules: &[MatchRule]) -> Self {
        self.match_rules = MatchRuleSet::compile(rules);
        self
    }

    /// Seed the diagnostics log with the previous run's entries so a restarted Channel
    /// keeps its log across a stop/start within a session (§88). Bounded by the same
    /// per-severity caps. Call before the pipeline records anything new.
    pub fn with_prior_diagnostics(mut self, prior: Vec<Diagnostic>) -> Self {
        self.diagnostics.seed(prior);
        self
    }

    /// Provide the Raw recording settings (§50.2): the recorder is created only when a
    /// `Record { Begin }` action fires, so nothing is written before then.
    pub fn with_recording_settings(mut self, settings: RawRecordingSettings) -> Self {
        self.raw.settings = Some(settings);
        self
    }

    /// Provide the Display recording settings (§50.2/§54) — the Raw sibling: a
    /// match-triggered `Record { target: Display | Both, Begin }` lazily creates
    /// the `.disp` from these; nothing is written before a firing.
    pub fn with_display_recording_settings(mut self, settings: DisplayRecordingSettings) -> Self {
        self.display.settings = Some(settings);
        self
    }

    /// Mark "Record on start" (§53): `run_channel` begins recording once at startup,
    /// via the same path as the live toggle. Pair with `with_recording_settings`.
    pub fn with_auto_begin_recording(mut self) -> Self {
        self.raw.auto_begin = true;
        self
    }

    /// Whether "Record on start" was set (consumed by `run_channel` at startup).
    pub fn should_auto_begin_recording(&self) -> bool {
        self.raw.auto_begin
    }

    /// Mark "Record on start" for the Display recording (§54). Pair with
    /// `with_display_recording_settings`.
    pub fn with_auto_begin_display_recording(mut self) -> Self {
        self.display.auto_begin = true;
        self
    }

    /// Attach a Raw Recording handle (§53). The orchestrator creates it at Start
    /// (the file open is async and may fail per §55); the pipeline only feeds and
    /// finalizes it.
    pub fn with_raw_recorder(mut self, recorder: Recording<Arc<ReceivedData>>) -> Self {
        self.raw_recorder = Some(recorder);
        self
    }

    /// Attach a runtime event sender (§137). Events are advisory, so emission is
    /// non-blocking and drops on a full event channel — the authoritative record
    /// lives in recording/diagnostics, not the event stream.
    pub fn with_event_sender(mut self, events: Sender<RuntimeEvent>) -> Self {
        self.events = Some(events);
        self
    }

    /// Count a recording fault in the Channel's tally, then tell observers.
    /// The count does not depend on the event, which a full queue drops
    /// (LC-2).
    fn raise_recording_fault(&self, tap: RecordingTap) {
        self.recording_faults.note(tap);
        if let Some(events) = &self.events {
            let _ = events.try_send(RuntimeEvent::RecordingFaulted(self.channel_id, tap));
        }
    }

    /// Count this run's recording faults in the Channel's tally.
    pub(crate) fn with_recording_fault_tally(
        mut self,
        tally: super::channel::RecordingFaultTally,
    ) -> Self {
        self.recording_faults = tally;
        self
    }

    /// Count this run's rule firings in the Channel's tally.
    pub(crate) fn with_match_firing_tally(
        mut self,
        tally: super::channel::MatchFiringTally,
    ) -> Self {
        self.match_firings = tally;
        self
    }

    /// Count this run's dropped datagrams in the Channel's tally.
    pub(crate) fn with_kernel_drop_tally(mut self, tally: super::channel::KernelDropTally) -> Self {
        self.kernel_drops = tally;
        self
    }

    pub(crate) fn watch_socket_drops(&mut self, counter: crate::transport::udp::SocketDrops) {
        self.socket_drops = Some(counter);
    }

    fn reconcile_socket_drops(&mut self) {
        if let Some(counter) = &self.socket_drops {
            let total = counter.total();
            self.transport_health.udp_kernel_drops = CounterAvailability::Available(total);
            self.note_kernel_drops(total, Instant::now());
        }
    }

    /// Note this run's socket drop count, `total`, as Linux reported it at
    /// `now` (ADR-111): add what is new to the tally, and say so at once the
    /// first time, then at most once per [`NOTIFY_LOG_EVERY`].
    fn note_kernel_drops(&mut self, total: u64, now: Instant) {
        let log = &mut self.kernel_drop_log;
        let new = total.saturating_sub(log.seen);
        if new == 0 {
            return;
        }
        log.seen = total;
        self.kernel_drops.add(new);
        let line = match log.logged_at {
            None => format!(
                "the operating system dropped at least {} on channel {} because its receive \
                 buffer was full; Listener never received them",
                datagrams(total, ""),
                self.channel_name
            ),
            Some(at) if now.saturating_duration_since(at) >= NOTIFY_LOG_EVERY => {
                self.kernel_drop_line(total)
            }
            Some(_) => return,
        };
        let log = &mut self.kernel_drop_log;
        log.logged = total;
        log.logged_at = Some(now);
        self.diagnostics.record(Diagnostic::warning(line));
    }

    /// The line for the drops between the last line and `total` (ADR-111).
    fn kernel_drop_line(&self, total: u64) -> String {
        format!(
            "the operating system dropped at least {} on channel {} since the last line \
             about it, because its receive buffer was full",
            datagrams(total - self.kernel_drop_log.logged, "more "),
            self.channel_name
        )
    }

    /// At the stop, one line for drops not yet written (ADR-111), so the
    /// log's counts add up to the run's total.
    fn flush_kernel_drop_log(&mut self) {
        let log = &self.kernel_drop_log;
        if log.seen > log.logged {
            let line = self.kernel_drop_line(log.seen);
            self.kernel_drop_log.logged = self.kernel_drop_log.seen;
            self.diagnostics.record(Diagnostic::warning(line));
        }
    }

    /// Say once a run that this system cannot count the datagrams the
    /// operating system drops, and mark the tally (ADR-111).
    fn note_kernel_drops_uncountable(&mut self) {
        if std::mem::replace(&mut self.kernel_drop_log.uncountable_said, true) {
            return;
        }
        self.kernel_drops.note_uncountable();
        self.diagnostics.record(Diagnostic::event(format!(
            "Listener cannot count the datagrams the operating system drops on channel {} \
             on this system",
            self.channel_name
        )));
    }

    /// Whether a Notify line is due for the rule at `rank` firing at `now`,
    /// and how many firings since the last line it did not write: the first
    /// firing at once, then at most one line per [`NOTIFY_LOG_EVERY`]
    /// (ADR-108). `None` when the firing is only counted.
    fn notify_due(
        &mut self,
        rank: usize,
        label: String,
        severity: DiagnosticSeverity,
        now: Instant,
    ) -> Option<u64> {
        match self.notify_log.get_mut(&rank) {
            Some(log) => {
                if now.saturating_duration_since(log.logged_at) < NOTIFY_LOG_EVERY {
                    log.unlogged += 1;
                    return None;
                }
                let unlogged = log.unlogged;
                log.logged_at = now;
                log.unlogged = 0;
                Some(unlogged)
            }
            None => {
                self.notify_log.insert(
                    rank,
                    NotifyLog {
                        label,
                        severity,
                        logged_at: now,
                        unlogged: 0,
                    },
                );
                Some(0)
            }
        }
    }

    /// At the stop, one line for each rule with firings not yet written
    /// (ADR-108), so the log's counts add up to every firing.
    fn flush_notify_log(&mut self) {
        let mut pending: Vec<(usize, Diagnostic)> = self
            .notify_log
            .iter_mut()
            .filter(|(_, log)| log.unlogged > 0)
            .map(|(rank, log)| {
                let line = Diagnostic::new(
                    log.severity,
                    format!(
                        "{} fired {} on channel {} since the last line about it",
                        log.label,
                        more_times(log.unlogged),
                        self.channel_name
                    ),
                );
                log.unlogged = 0;
                (*rank, line)
            })
            .collect();
        pending.sort_by_key(|(rank, _)| *rank);
        for (_, line) in pending {
            self.diagnostics.record(line);
        }
    }

    /// Attach the Serial reader's per-run authoritative stall state.
    pub(crate) fn with_serial_stall_state(mut self, state: SerialStallState) -> Self {
        self.serial_stall_state = Some(state);
        self
    }

    /// Process one received chunk through the pipeline (§102).
    ///
    /// Distribution order follows §99.1: the raw recorder is offered the chunk
    /// first with a non-blocking enqueue, then the stream scrollback, display
    /// recording, and find/trigger evaluation. Every edge is non-blocking.
    pub fn ingest(&mut self, data: ReceivedData) {
        let ingest_started = Instant::now();
        let ingest_delay = ingest_started.saturating_duration_since(data.received_at.monotonic);
        self.ingest_delay.record(ingest_delay);
        self.recent_ingest_delay
            .record_at(ingest_started, ingest_delay);
        self.transport_health
            .arrival_timestamps
            .record(data.received_at.wall_clock_source);
        self.chunk_shape.sizes.record(data.payload.len());
        if let Some(previous) = self
            .last_read_completed_at
            .replace(data.received_at.monotonic)
        {
            self.chunk_shape.inter_read_gaps.record(
                data.received_at
                    .monotonic
                    .saturating_duration_since(previous),
            );
        }
        let data = Arc::new(data);
        // The chunk's start offset in the stream (total bytes before it) — the
        // anchor for find/trigger firings (§50.2: byte offsets, not numbers).
        let chunk_offset = self.activity.total_bytes();

        // Liveness (§91.1): count received bytes at the chunk's arrival time.
        self.activity
            .record_chunk(data.received_at.monotonic, data.payload.len());
        // Data arrived: re-arm any `Idle` rule so it can fire again on the next
        // quiet episode (§50.2). Cheap no-op when there are no idle rules.
        self.match_rules.note_activity();

        // Where this chunk sits in the stream, for gap records (§56.1).
        let pos = StreamPos {
            offset: chunk_offset,
            at: data.received_at.wall_clock,
        };

        // Find/triggers (§50.2): evaluate the `BytePattern` rules first. The
        // evaluation changes nothing but the rule set; it has to come first
        // because a `Record` action in this read decides which of the read's
        // bytes each recording takes. Matching spans earlier reads' boundaries
        // via the rule set's carry; each firing carries its true match start
        // (which may fall in an earlier read for a boundary split).
        let (carry_offset, carry) = self.match_rules.carry();
        let before = (carry_offset, carry.to_vec());
        let fired = if self.match_rules.is_empty() {
            Vec::new()
        } else {
            self.match_rules
                .evaluate_stream(&data.payload, chunk_offset)
        };
        self.note_match_limit();
        let (hold_raw, hold_display) = held_taps(&fired);

        // 1. Raw recorder tap (§53). Non-blocking: a full recorder queue gaps
        // the recording rather than stalling reception (§56.1). What the
        // recorder reports is surfaced by the `poll_recorders` call at the end
        // of this method. A read whose `Record` actions drive this recording
        // is offered once they are applied (`apply_pending_records`).
        if !hold_raw {
            if let Some(recorder) = self.raw_recorder.as_mut() {
                recorder.try_record(Arc::clone(&data), pos);
            }
        }

        // 2. Where the read's bytes go in the view (§87): fixed now, since a
        // paused view (§50) never takes bytes that arrived while it was
        // paused, even once they are released.
        let len = data.payload.len();
        let view_base = (!self.display_pause.is_paused()).then_some(self.view_assigned);
        if view_base.is_some() {
            self.view_assigned += len as u64;
        }

        // 3. Apply the firings, placing their Mark annotations.
        let marks = if fired.is_empty() {
            Vec::new()
        } else {
            self.apply_fired_rules(fired, data.received_at, view_base, chunk_offset)
        };

        // 4. Release the stream to the view and the Display recording
        // (§50.2, ADR-102), all but the bytes that could still start a match
        // placing something before it. A read whose `Record` actions drive
        // the Display recording, or that fired a Pause, keeps nothing back.
        let keep = if hold_display || std::mem::take(&mut self.release_now) {
            0
        } else {
            self.match_rules.before_hold(self.release.held_len() + len)
        };
        let released = self.release.take(
            Piece::whole(Arc::clone(&data), chunk_offset, view_base),
            marks,
            keep,
        );
        let prior_marks = if hold_display {
            self.released_marks.clone()
        } else {
            Vec::new()
        };
        let released = self.deliver(released, !hold_display);

        if hold_raw || hold_display {
            let (carry_offset, mut before) = before;
            // The carry ends where this read begins; anything else means it
            // is not this read's predecessor, and no trigger reaches back.
            if carry_offset + before.len() as u64 != chunk_offset {
                before.clear();
            }
            // Bytes an earlier read held are released with this one, and
            // are in the carry, which is never shorter than a hold.
            debug_assert!(
                released
                    .first()
                    .is_none_or(|r| r.piece.offset + before.len() as u64 >= chunk_offset),
                "a hold is inside the carry"
            );
            self.held_read = Some(HeldRead {
                data: Arc::clone(&data),
                offset: chunk_offset,
                before,
                prior_marks,
                released,
                raw: hold_raw,
                display: hold_display,
            });
        }

        // 5. Surface what the recorders reported (§56.1).
        self.poll_recorders();

        let ingest_finished = Instant::now();
        let processing = ingest_finished.saturating_duration_since(ingest_started);
        self.ingest_processing.record(processing);
        self.recent_ingest_processing
            .record_at(ingest_finished, processing);
    }

    /// Surface what the recorders have reported since the last call (§56.1).
    ///
    /// Called after every ingest *and* from `run_channel`'s periodic tick — a
    /// recorder opens files and meets faults in its own task, so on a quiet
    /// stream there is no later chunk to report them on.
    pub fn poll_recorders(&mut self) {
        self.reconcile_socket_drops();
        self.collect_recording_evidence();
        let raw = self
            .raw_recorder
            .as_ref()
            .map(Recording::take_reports)
            .unwrap_or_default();
        for report in raw {
            self.note_recorder_report(RecordingTap::Raw, report);
        }
        let display: Vec<RecorderReport> = self
            .display_recorder
            .as_ref()
            .map(|r| r.recording.take_reports())
            .unwrap_or_default();
        for report in display {
            self.note_recorder_report(RecordingTap::Display, report);
        }
    }

    /// Turn one recorder report into a diagnostic — which also reaches the
    /// event log (§118) — and, where §137 names one, an event (§56.1).
    fn note_recorder_report(&mut self, tap: RecordingTap, report: RecorderReport) {
        self.note_recorder_report_for(tap, report, true);
    }

    fn note_recorder_report_for(
        &mut self,
        tap: RecordingTap,
        report: RecorderReport,
        current: bool,
    ) {
        let count_refusal = matches!(&report, RecorderReport::CouldNotBegin { .. });
        if matches!(&report, RecorderReport::MissingNotices { .. }) {
            self.incomplete_recording_evidence = true;
        }
        let what = format!("{} recording", tap.label());
        let channel = self.channel_name.clone();
        let (diagnostic, event) = match report {
            RecorderReport::GapDetail { reason, detail } => (
                Some(Diagnostic::error(format!(
                    "{what} gap detail on channel {channel}: {detail} ({})",
                    reason.describe()
                ))),
                None,
            ),
            RecorderReport::GapEndedByRefusal { reason, start } => (
                Some(Diagnostic::error(format!(
                    "{what} gap on channel {channel} ended by Begin refusal: {} (first affected stream offset: {:?})",
                    reason.describe(), start.map(|pos| pos.offset)
                ))),
                None,
            ),
            RecorderReport::MissingNotices { total } => (
                Some(Diagnostic::error(format!("{what} on channel {channel}: incomplete recording evidence; {total} notices lost"))),
                None,
            ),
            RecorderReport::AccountingFailed => (
                Some(Diagnostic::error(format!("{what} on channel {channel}: recording accounting failed; admission stopped"))),
                None,
            ),
            RecorderReport::SegmentOpened { path, kind } => {
                if current {
                    match tap {
                        RecordingTap::Raw => self.raw.last_refusal = None,
                        RecordingTap::Display => self.display.last_refusal = None,
                    }
                }
                let file = path.map_or_else(|| "its file".to_owned(), |p| p.display().to_string());
                match kind {
                    OpenKind::First => (
                        Some(Diagnostic::event(format!("{what} started → {file}"))),
                        Some(RuntimeEvent::RecordingStarted(self.channel_id, tap)),
                    ),
                    OpenKind::Recovery => (
                        Some(Diagnostic::event(format!(
                            "{what} on channel {channel} resumed in a new file → {file}"
                        ))),
                        Some(RuntimeEvent::RecordingStarted(self.channel_id, tap)),
                    ),
                    OpenKind::SizeCap => (
                        Some(Diagnostic::event(format!(
                            "{what} on channel {channel} reached its size cap; continuing → {file}"
                        ))),
                        None,
                    ),
                    // Routine, and the status shows the current file (§56.2).
                    OpenKind::Rotation => (None, None),
                }
            }
            RecorderReport::GapOpened { reason, detail } => (
                Some(Diagnostic::error(format!(
                    "{what} gap on channel {channel}: {} ({detail}) — bytes are not being \
                     recorded; retrying in a new file",
                    reason.describe()
                ))),
                Some(RuntimeEvent::RecordingFaulted(self.channel_id, tap)),
            ),
            RecorderReport::GapClosed { reason, start, end } => (
                Some(match start {
                    Some(start) => Diagnostic::warning(format!(
                        "{what} gap on channel {channel} closed: {} received bytes lack confirmation, stream offsets {}–{}, {} to {} ({})",
                        end.offset.saturating_sub(start.offset),
                        start.offset,
                        end.offset,
                        local_time(start.at),
                        local_time(end.at),
                        reason.describe()
                    )),
                    None => Diagnostic::event(format!(
                        "{what} gap on channel {channel} closed at stream offset {}; nothing \
                         arrived during it ({})",
                        end.offset,
                        reason.describe()
                    )),
                }),
                None,
            ),
            RecorderReport::GapEndedByStop { reason, start } => (
                Some(match start {
                    Some(start) => Diagnostic::warning(format!(
                        "{what} on channel {channel} stopped during a gap: received bytes from \
                         stream offset {} ({}) on lack confirmation ({})",
                        start.offset,
                        local_time(start.at),
                        reason.describe()
                    )),
                    None => Diagnostic::event(format!(
                        "{what} on channel {channel} stopped during a gap; nothing arrived \
                         during it ({})",
                        reason.describe()
                    )),
                }),
                None,
            ),
            RecorderReport::Unstable {
                faults,
                window,
                retry,
            } => (
                Some(Diagnostic::error(format!(
                    "{what} on channel {channel} is unstable: {faults} faults within {}; \
                     retrying every {} until recording is stopped",
                    wiredata_ui::format::wait(window),
                    wiredata_ui::format::wait(retry)
                ))),
                None,
            ),
            RecorderReport::IndexRepaired { path, detail } => {
                let file = path.map_or_else(|| "its file".to_owned(), |p| p.display().to_string());
                (
                    Some(Diagnostic::warning(format!(
                        "{what} on channel {channel} checked the timestamp index of {file}: \
                         {detail}"
                    ))),
                    None,
                )
            }
            RecorderReport::CouldNotBegin { detail } => {
                let last = match tap {
                    RecordingTap::Raw => &mut self.raw.last_refusal,
                    RecordingTap::Display => &mut self.display.last_refusal,
                };
                let now = Instant::now();
                let repeat = current && last.as_ref().is_some_and(|(reason, at)|
                    reason == &detail && now.saturating_duration_since(*at) < NOTIFY_LOG_EVERY
                );
                if current && !repeat {
                    *last = Some((detail.clone(), now));
                }
                let target = if !current { None } else { match tap {
                    RecordingTap::Raw => self
                        .raw
                        .settings
                        .as_ref()
                        .map(|s| (s.destination.display().to_string(), s.overwrite)),
                    RecordingTap::Display => self
                        .display
                        .settings
                        .as_ref()
                        .map(|s| (s.destination.display().to_string(), s.overwrite)),
                }};
                let to = target
                    .map(|(dest, overwrite)| format!(" to {dest} (on-exists: {overwrite:?})"))
                    .unwrap_or_default();
                (
                    (!repeat).then(|| Diagnostic::error(format!(
                        "could not begin {what}{to}: {detail}"
                    ))),
                    Some(RuntimeEvent::RecordingFaulted(self.channel_id, tap)),
                )
            }
        };
        if let Some(mut diagnostic) = diagnostic {
            if !current {
                diagnostic.message.push_str(" (previous recording session)");
            }
            self.diagnostics.record(diagnostic);
        }
        if count_refusal {
            self.recording_faults.note(tap);
        }
        if !current {
            return;
        }
        if let (Some(event), Some(events)) = (event, &self.events) {
            let _ = events.try_send(event);
        }
    }

    /// Apply the actions of every rule that fired (§50.2). Synchronous actions —
    /// `Notify`, `Mark`, `PauseDisplay` — take effect immediately;
    /// `Record` actions are queued for asynchronous application (file I/O). Every
    /// firing is observable: it is logged for the snapshot and emits a
    /// `MatchTriggered` event (§137). Each firing carries its own byte offset
    /// (`None` for an idle firing); a boundary-split firing also records the
    /// where/why measurement diagnostic.
    ///
    /// Returns the inline **Mark annotations** produced this chunk (absolute
    /// stream offsets), which the caller splices into the `.disp` render. `arrival` is
    /// the chunk's arrival time — the source of a Mark timestamp (§50.2).
    /// `view_base`/`chunk_offset` translate each firing's stream offset into view
    /// (scrollback) space for the live viewer (`view_base` = chunk[0]'s view offset,
    /// `None` while the view is paused; idle callers pass `None`/`0`).
    fn apply_fired_rules(
        &mut self,
        fired: Vec<FiredRule>,
        arrival: ChunkTime,
        view_base: Option<u64>,
        chunk_offset: u64,
    ) -> Vec<Anchor> {
        let mut annotations = Vec::new();
        for rule in fired {
            let byte_offset = rule.match_offset;
            let rank = self.match_rules.rank(rule.id);
            // The match-start byte's position in view space (§50): stream offsets count
            // every received byte, but the view skips bytes that arrived while
            // paused, so the spaces diverge after any pause — translate here so the
            // live viewer's Mark splice stays aligned. A boundary-split match can
            // start before the chunk (checked_sub guards the pre-window edge).
            let view_offset = match (byte_offset, view_base) {
                (Some(m), Some(base)) => (base + m).checked_sub(chunk_offset),
                _ => None,
            };
            let mut marks = Vec::new();
            // A fired rule is always in the set; `rank` is usize::MAX only
            // for one that is not, which has no place to count.
            if rank != usize::MAX {
                self.match_firings.note(rank);
            }
            if let Some(events) = &self.events {
                let _ = events.try_send(RuntimeEvent::MatchTriggered(self.channel_id, rule.id));
            }
            // One Notify line for the first firing, then at most one per
            // NOTIFY_LOG_EVERY with the count (ADR-108).
            let notify = rule.actions.iter().find_map(|action| match action {
                MatchAction::Notify { severity } => Some(*severity),
                _ => None,
            });
            let notify_due = notify.and_then(|severity| {
                self.notify_due(rank, rule_label(&rule.name), severity, Instant::now())
            });
            // Measurement (§50.2): the first cross-chunk boundary split of a run
            // records *where* (the stream offset) and *why* (the split) so an
            // operator can see that read-chunk boundaries are splitting patterns;
            // `boundary_saves` in the snapshot counts *how often*. Later splits
            // are only counted, so a pattern that straddles reads constantly
            // cannot flood the log. An info-level diagnostic: it is a recovered
            // match, not a fault.
            if rule.boundary_split && !self.boundary_split_noted {
                self.boundary_split_noted = true;
                let at = byte_offset
                    .map(|n| format!(" at stream offset {n}"))
                    .unwrap_or_default();
                self.diagnostics.record(Diagnostic::event(format!(
                    "{} on channel {} spanned a read-chunk boundary{at} \
                     (recovered by cross-chunk carry); later splits this run are \
                     counted, not listed",
                    rule_label(&rule.name),
                    self.channel_name
                )));
            }
            for action in rule.actions.iter() {
                match action {
                    MatchAction::Notify { severity } => {
                        let Some(unlogged) = notify_due else {
                            continue;
                        };
                        let where_ = byte_offset
                            .map(|n| format!(" (stream offset {n})"))
                            .unwrap_or_default();
                        let still = if unlogged > 0 {
                            format!(
                                " (still firing: {} since the last line about it)",
                                more_times(unlogged)
                            )
                        } else {
                            String::new()
                        };
                        self.diagnostics.record(Diagnostic::new(
                            *severity,
                            format!(
                                "{} fired on channel {}{where_}{still}",
                                rule_label(&rule.name),
                                self.channel_name
                            ),
                        ));
                    }
                    // A timestamped Mark splices either compact local time or a ZDA
                    // annotation; a bare Mark writes the `‹MARK …›` marker line
                    // (§50.2). Both only ever touch display and `.disp`, never `.raw`.
                    MatchAction::Mark {
                        timestamp: Some(ts),
                    } => {
                        if let Some(offset) = byte_offset {
                            let before = matches!(ts.position, MarkPosition::Before);
                            let anchor_offset = if before {
                                Some(offset)
                            } else {
                                offset.checked_add(rule.match_len.saturating_sub(1) as u64)
                            };
                            let rendered = match &ts.style {
                                MarkTimestampStyle::Plain {} => {
                                    ts.format.format(arrival.wall_clock)
                                }
                                MarkTimestampStyle::NmeaZda { talker } => {
                                    match zda_sentence(
                                        talker,
                                        arrival.wall_clock,
                                        ts.format.include_millis,
                                    ) {
                                        Ok(text) => text,
                                        Err(error) => {
                                            self.diagnostics.record(Diagnostic::error(format!(
                                                "could not render NMEA ZDA Mark on channel {}: {error}",
                                                self.channel_name
                                            )));
                                            continue;
                                        }
                                    }
                                }
                            };
                            // The configured separator is verbatim and may include
                            // line breaks; StreamRenderer updates its row/column state
                            // while splicing it into every display mode.
                            let text = format!("{rendered}{}", ts.separator);
                            if let Some(anchor_offset) = anchor_offset {
                                let anchor_view_offset = view_base.and_then(|base| {
                                    (base + anchor_offset).checked_sub(chunk_offset)
                                });
                                annotations.push(Anchor {
                                    offset: anchor_offset,
                                    start: offset,
                                    rank,
                                    rule_id: rule.id,
                                    before,
                                    text: text.clone(),
                                });
                                marks.push(MarkRender {
                                    text,
                                    before,
                                    view_offset: anchor_view_offset,
                                });
                            }
                        }
                    }
                    // A bare Mark in a read is placed before its match, like
                    // a Before timestamp, so it goes wherever the match's
                    // bytes go: into the same recording span, in order. A
                    // match whose first byte was already released is marked
                    // at the start of this read instead (ADR-102). The view
                    // gets the same line at the same byte.
                    MatchAction::Mark { timestamp: None } => {
                        let text = mark_line(&rule.name, byte_offset);
                        match byte_offset {
                            Some(start) => {
                                let anchor = start.max(chunk_offset);
                                annotations.push(Anchor {
                                    offset: start,
                                    start,
                                    rank,
                                    rule_id: rule.id,
                                    before: true,
                                    text: text.clone(),
                                });
                                marks.push(MarkRender {
                                    text,
                                    before: true,
                                    view_offset: view_base
                                        .and_then(|base| (base + anchor).checked_sub(chunk_offset)),
                                });
                            }
                            // An idle firing has no match: the recording gets
                            // the line between reads, and the view after the
                            // last byte it holds, unless it is paused.
                            None => {
                                self.write_mark(&text);
                                let view_end = self.stream_end_offset();
                                let view_offset = (!self.display_pause.is_paused())
                                    .then(|| view_end.checked_sub(1))
                                    .flatten();
                                if let Some(offset) = view_offset {
                                    self.place_view_mark(ViewMark {
                                        offset,
                                        rule_id: rule.id,
                                        before: false,
                                        text: text.clone(),
                                    });
                                }
                                marks.push(MarkRender {
                                    text,
                                    before: false,
                                    view_offset,
                                });
                            }
                        }
                    }
                    MatchAction::PauseDisplay {} => {
                        // What arrived before the pause is shown now.
                        self.release_now = true;
                        self.display_pause.pause();
                    }
                    MatchAction::Record { target, control } => {
                        let at = byte_offset.map(|start| match control {
                            RecordControl::Begin => start,
                            RecordControl::Stop => start + rule.match_len as u64,
                        });
                        self.pending_record_controls.push(PendingRecord {
                            target: *target,
                            control: *control,
                            at,
                        });
                    }
                }
            }
            self.recent_matches.push(TriggeredMatch {
                rule_id: rule.id,
                byte_offset,
                view_offset,
                marks,
            });
        }
        annotations
    }

    /// A bare `Mark` with no place in the stream, from an `Idle` rule (§50.2):
    /// drop the marker line into the Display Recording (`.disp`) between reads
    /// — **never** the raw `.raw` stream, which stays byte-exact (§5.6/§49).
    /// The `MatchTriggered` event and `recent_matches` log (written by the
    /// caller) are the marker's display/event surfaces.
    fn write_mark(&mut self, text: &str) {
        let channel_id = self.channel_id;
        let pos = self.stream_pos_now();
        if let Some(rec) = self.display_recorder.as_mut() {
            rec.recording.try_record(
                RenderedOutput {
                    channel_id,
                    text: rec.renderer.idle_line(text),
                    timestamp: None,
                },
                pos,
            );
        }
    }

    /// Idle rules (§50.2): fire any whose quiet-time has reached its timeout.
    /// `now` anchors "time since last data" (or since channel start before any data
    /// arrives). A no-op when no idle rule is configured.
    pub fn evaluate_idle_rules(&mut self, now: Instant) {
        if !self.match_rules.has_idle_rule() {
            return;
        }
        let last = self.activity.last_data_at().unwrap_or(self.created_at);
        let idle_for = now.saturating_duration_since(last);
        let fired = self.match_rules.evaluate_idle(idle_for);
        if !fired.is_empty() {
            // What arrived before the quiet goes before what it places.
            self.release_held();
            // Idle firings carry no byte offset, so they produce no inline Mark
            // timestamp (and no view offset); the returned annotations are empty.
            let _ = self.apply_fired_rules(fired, ChunkTime::now(), None, 0);
        }
    }

    /// Earliest pending Idle-rule deadline for the current quiet episode.
    pub fn next_idle_deadline(&self, now: Instant) -> Option<Instant> {
        if !self.match_rules.has_idle_rule() {
            return None;
        }
        let last = self.activity.last_data_at().unwrap_or(self.created_at);
        let idle_for = now.saturating_duration_since(last);
        let wait = self.match_rules.next_idle_wait(idle_for)?;
        now.checked_add(wait)
    }

    /// Apply queued `Record` actions (§50.2). Called from the async ingest loop,
    /// since recorder creation/finalization is async. `Raw` drives the byte-exact
    /// recorder, `Display` the rendered `.disp`, `Both` drives both — each through
    /// the same lazy begin / clean finalize paths as the live toggles (ADR-012),
    /// so a missing destination faults with a clear diagnostic, never silently.
    ///
    /// Actions that fired inside a read take effect at their place in it, in
    /// stream order: a Begin records from its match's first byte and a Stop
    /// through its match's last, so the same stream records the same bytes
    /// however it was split into reads. A Begin while recording, and a Stop
    /// while not, do nothing.
    pub async fn apply_pending_records(&mut self) {
        if self.pending_record_controls.is_empty() {
            return;
        }
        self.retirement_deadline = Some(tokio::time::Instant::now() + RETIRE_WAIT);
        self.apply_record_batch().await;
        self.retirement_deadline = None;
    }

    async fn apply_record_batch(&mut self) {
        let pending = std::mem::take(&mut self.pending_record_controls);
        let Some(read) = self.held_read.take() else {
            // `Idle` firings: between reads, in the order they fired.
            for req in pending {
                let raw = matches!(req.target, RecordTarget::Raw | RecordTarget::Both);
                let display = matches!(req.target, RecordTarget::Display | RecordTarget::Both);
                match req.control {
                    RecordControl::Begin => {
                        if raw {
                            self.begin_recording(BeginOrigin::Automatic).await;
                        }
                        if display {
                            self.begin_display_recording(BeginOrigin::Automatic).await;
                        }
                    }
                    RecordControl::Stop => {
                        if raw {
                            self.stop_recording().await;
                        }
                        if display {
                            self.stop_display_recording().await;
                        }
                    }
                }
            }
            return;
        };

        // The stream from the start of `before` to the end of the read, and
        // each action's place in it. Firings arrive in stream order of their
        // match's start; a Stop acts at its match's end, so order by place.
        let base = read.offset - read.before.len() as u64;
        let joined = [&read.before[..], &read.data.payload[..]].concat();
        let read_start = read.before.len();
        let mut cuts: Vec<(usize, RecordControl, RecordTarget)> = pending
            .iter()
            .map(|req| {
                let at = req.at.unwrap_or(read.offset).saturating_sub(base) as usize;
                (at.min(joined.len()), req.control, req.target)
            })
            .collect();
        cuts.sort_by_key(|(at, _, _)| *at);

        if read.raw {
            // Bytes before the read are recorded only when a Begin reaches
            // back for the start of its trigger.
            let mut from = read_start;
            for &(at, control, target) in &cuts {
                if !matches!(target, RecordTarget::Raw | RecordTarget::Both) {
                    continue;
                }
                let on = self
                    .raw_recorder
                    .as_ref()
                    .is_some_and(|r| r.state() != RecordingState::Faulted);
                match control {
                    RecordControl::Begin if !on => {
                        self.begin_recording(BeginOrigin::Automatic).await;
                        from = at;
                    }
                    RecordControl::Stop => {
                        if on {
                            self.record_raw_span(&read, &joined, base, from, at);
                        }
                        self.stop_recording().await;
                        from = at;
                    }
                    RecordControl::Begin => {}
                }
            }
            self.record_raw_span(&read, &joined, base, from, joined.len());
        }

        if read.display {
            // The released bytes, which begin with any an earlier read held.
            let mut from = read
                .released
                .first()
                .map_or(read_start, |r| r.piece.offset.saturating_sub(base) as usize);
            for &(at, control, target) in &cuts {
                if !matches!(target, RecordTarget::Display | RecordTarget::Both) {
                    continue;
                }
                let on = self
                    .display_recorder
                    .as_ref()
                    .is_some_and(|r| r.recording.state() != RecordingState::Faulted);
                match control {
                    RecordControl::Begin if !on => {
                        self.begin_display_recording(BeginOrigin::Automatic).await;
                        from = at;
                    }
                    RecordControl::Stop => {
                        if on {
                            self.record_display_span(&read, &joined, base, from, at);
                        }
                        self.stop_display_recording().await;
                        from = at;
                    }
                    RecordControl::Begin => {}
                }
            }
            self.record_display_span(&read, &joined, base, from, joined.len());
        }
        self.poll_recorders();
    }

    /// Offer `joined[from..to]` of a held read to the Raw recording, when one
    /// is on. `base` is the stream offset of `joined[0]`.
    fn record_raw_span(
        &mut self,
        read: &HeldRead,
        joined: &[u8],
        base: u64,
        from: usize,
        to: usize,
    ) {
        if from >= to {
            return;
        }
        let Some(recorder) = self.raw_recorder.as_mut() else {
            return;
        };
        let whole = from == read.before.len() && to == joined.len();
        let data = if whole {
            Arc::clone(&read.data)
        } else {
            Arc::new(ReceivedData {
                channel_id: read.data.channel_id,
                payload: joined[from..to].to_vec(),
                received_at: read.data.received_at,
            })
        };
        recorder.try_record(
            data,
            StreamPos {
                offset: base + from as u64,
                at: read.data.received_at.wall_clock,
            },
        );
    }

    /// Offer `joined[from..to]` of a held read to the Display recording, with
    /// the Mark annotations that fall in it. `base` is the stream offset of
    /// `joined[0]`. Each released piece keeps its own read's arrival time, so
    /// a rotating recording files it by arrival (§59). Bytes a Begin reaches
    /// back for that were released before this read, and recorded by
    /// nothing, have no arrival time kept: they take the oldest released
    /// piece's, which keeps the recording's times in order.
    fn record_display_span(
        &mut self,
        read: &HeldRead,
        joined: &[u8],
        base: u64,
        from: usize,
        to: usize,
    ) {
        if from >= to {
            return;
        }
        let (lo, hi) = (base + from as u64, base + to as u64);
        let first = read
            .released
            .first()
            .map_or((read.offset, read.data.received_at), |r| {
                (r.piece.offset, r.piece.data.received_at)
            });
        if lo < first.0 {
            let end = hi.min(first.0);
            let bytes = &joined[from..(end - base) as usize];
            self.record_display_bytes(bytes, &read.prior_marks, lo, first.1);
        }
        for r in &read.released {
            let start = lo.max(r.piece.offset);
            let end = hi.min(r.piece.offset + r.piece.len() as u64);
            if start >= end {
                continue;
            }
            let within = (start - r.piece.offset) as usize..(end - r.piece.offset) as usize;
            let bytes = &r.piece.bytes()[within];
            self.record_display_bytes(bytes, &r.marks, start, r.piece.data.received_at);
        }
    }

    /// Render `bytes`, at stream offset `offset`, with those of `marks` that
    /// fall in them, and offer them to the Display recording when one is on.
    fn record_display_bytes(
        &mut self,
        bytes: &[u8],
        marks: &[Anchor],
        offset: u64,
        arrival: ChunkTime,
    ) {
        let channel_id = self.channel_id;
        let Some(rec) = self.display_recorder.as_mut() else {
            return;
        };
        // Streaming render (ADR-018): the concatenated .disp is the exact
        // rendered stream, read boundaries leaving no trace.
        let annotations = render_annotations_for_chunk(marks, offset, bytes.len());
        let text = rec.renderer.render_chunk(bytes, &annotations);
        if !text.is_empty() {
            rec.recording.try_record(
                RenderedOutput {
                    channel_id,
                    text,
                    timestamp: Some(arrival),
                },
                StreamPos {
                    offset,
                    at: arrival.wall_clock,
                },
            );
        }
    }

    /// Warn, once a run, that a read held more matches than one read may
    /// fire (§50.2).
    fn note_match_limit(&mut self) {
        if self.match_limit_noted || self.match_rules.limit_hits() == 0 {
            return;
        }
        self.match_limit_noted = true;
        self.diagnostics.record(Diagnostic::warning(format!(
            "one read on channel {} matched the match rules more than {} times. The \
             matches after that many, later in the read, were not acted on. Later \
             reads like this are counted, not listed; the count is in the channel's \
             run summary",
            self.channel_name,
            thousands(super::matchrule::MAX_FIRINGS_PER_READ as u64)
        )));
    }

    /// Begin or stop Raw recording live, without a restart (§50.2, ADR-012). The
    /// manual counterpart of the match-rule `Record` action: it drives the same lazy
    /// begin / clean finalize path, so a user-toggled recording and a rule-triggered
    /// one are byte-identical and share the idempotency rules.
    ///
    /// `settings`, when present, replace the pipeline's recording settings first — so
    /// the live toggle records to whatever the editor showed at click time, with no
    /// restart. They're only swapped in while not actively recording (including while
    /// faulted), so a begin can't change the destination out from under an open file.
    pub async fn set_recording(&mut self, enabled: bool, settings: Option<RawRecordingSettings>) {
        if let Some(settings) = settings {
            if self
                .raw_recorder
                .as_ref()
                .is_none_or(|recorder| recorder.state() == RecordingState::Faulted)
            {
                self.raw.settings = Some(settings);
            }
        }
        self.raw.last_refusal = None;
        if enabled {
            self.begin_recording(BeginOrigin::User).await;
        } else {
            self.stop_recording().await;
        }
    }

    /// Lazily create the Raw recording on a `Begin` (§50.2): nothing is on disk until
    /// now. A no-op if a recording is already on; if no destination is set it
    /// reports a fault rather than silently doing nothing. The recorder opens its
    /// first file in its own task (§56.1): bytes queue meanwhile, and an open that
    /// cannot work (e.g. an existing file under a Refuse policy) arrives as a
    /// report, without faulting the Channel (§55).
    fn begin_allowed(&mut self, tap: RecordingTap, origin: BeginOrigin) -> bool {
        let state = match tap {
            RecordingTap::Raw => self.raw_recording_state(),
            RecordingTap::Display => self.display_recording_state(),
        };
        match state {
            Some(RecordingState::Faulted) if origin == BeginOrigin::Automatic => {
                let suppressed = match tap {
                    RecordingTap::Raw => &mut self.raw.automatic_begins_suppressed,
                    RecordingTap::Display => &mut self.display.automatic_begins_suppressed,
                };
                *suppressed = suppressed.saturating_add(1);
                false
            }
            Some(RecordingState::Enabled | RecordingState::Gap(_)) => false,
            Some(RecordingState::Faulted | RecordingState::Disabled) | None => true,
        }
    }

    fn evidence_incomplete(&self) -> bool {
        self.incomplete_recording_evidence
            || self
                .raw_recorder
                .as_ref()
                .is_some_and(|r| r.missing_notices() > 0)
            || self
                .display_recorder
                .as_ref()
                .is_some_and(|r| r.recording.missing_notices() > 0)
    }

    fn collect_recording_evidence(&mut self) {
        self.incomplete_recording_evidence = self.evidence_incomplete();
        if let Some(recorder) = &self.raw_recorder {
            let episodes = recorder.gap_episodes();
            self.recording_faults.add(
                RecordingTap::Raw,
                episodes.saturating_sub(self.raw.episodes_seen),
            );
            self.raw.episodes_seen = episodes;
        }
        if let Some(recorder) = &self.display_recorder {
            let episodes = recorder.recording.gap_episodes();
            self.recording_faults.add(
                RecordingTap::Display,
                episodes.saturating_sub(self.display.episodes_seen),
            );
            self.display.episodes_seen = episodes;
        }
    }

    async fn begin_recording(&mut self, origin: BeginOrigin) {
        if !self.begin_allowed(RecordingTap::Raw, origin) {
            return;
        }
        // The policy check above precedes the bounded retirement wait, so
        // repeated automatic Begin never waits on a stuck predecessor.
        let key = self.raw.settings.as_ref().map(|s| s.plan().lock_path());
        if !self.land_retiring_before_begin(key).await {
            return;
        }
        if let Some(recorder) = self.take_raw_recorder() {
            let finalized = recorder.finalize().await;
            self.note_recording_stop(RecordingTap::Raw, finalized, false);
        }
        self.raw.generation = Arc::new(());
        self.raw.episodes_seen = 0;
        let Some(settings) = self.raw.settings.clone() else {
            // No destination set — a Begin can't record. Surface it instead of a
            // silent no-op (the live toggle would otherwise appear to do nothing).
            self.raw.begin_faulted = true;
            // In words for both the GUI and a CLI run; the GUI's tooltip on
            // the faulted recording says what to do.
            self.diagnostics.record(Diagnostic::error(
                "can't begin Raw recording: no destination is set",
            ));
            self.raise_recording_fault(RecordingTap::Raw);
            return;
        };
        // "started" — or why it could not — arrives as a report once the first
        // file's open resolves (`note_recorder_report`).
        let recording = start_recording(
            RawSegments::new(settings.plan(), settings.extra.timestamps, &self.run),
            settings.queue_budget,
            Timings::default(),
        );
        self.raw_recorder = Some(recording);
        self.raw.begin_faulted = false;
    }

    /// Stop the Raw recording on a `Record { Stop }` (§50.2, §56): the recorder
    /// retires **detached** — draining its accepted backlog and closing the file
    /// must not stall reception (§142's never-block-the-producer rule; ADR-022).
    /// The stop outcome is reported when the retirement completes. A no-op if
    /// none is active. Also clears a prior begin-fault so the state reads
    /// "off" again, not ⚠.
    async fn stop_recording(&mut self) {
        self.raw.begin_faulted = false;
        if let Some(recorder) = self.take_raw_recorder() {
            let generation = Arc::clone(&self.raw.generation);
            let seen = self.raw.episodes_seen;
            #[expect(
                clippy::disallowed_methods,
                reason = "the retiring set is joined at the end of the run, and each result noted"
            )]
            let retiring = self.retiring.spawn(async move {
                let finalized = recorder.finalize().await;
                (RecordingTap::Raw, finalized, true, generation, seen)
            });
            if let Some(settings) = &self.raw.settings {
                self.closing_files
                    .push((settings.plan().lock_path(), retiring));
            }
        }
    }

    /// Report one detached retirement's outcome (see `retiring`).
    fn note_retired_recording(
        &mut self,
        retired: Result<RetiredRecording, tokio::task::JoinError>,
    ) {
        match retired {
            Ok((tap, finalized, announce_clean, generation, seen)) => {
                let current = match tap {
                    RecordingTap::Raw => Arc::ptr_eq(&generation, &self.raw.generation),
                    RecordingTap::Display => Arc::ptr_eq(&generation, &self.display.generation),
                };
                self.recording_faults
                    .add(tap, finalized.gap_episodes.saturating_sub(seen));
                if current {
                    match tap {
                        RecordingTap::Raw => self.raw.episodes_seen = finalized.gap_episodes,
                        RecordingTap::Display => {
                            self.display.episodes_seen = finalized.gap_episodes
                        }
                    }
                }
                self.note_recording_stop_for(tap, finalized, announce_clean, current);
            }
            // A panicked finalize task cannot report which tap it served;
            // don't let it pass as a clean stop silently (§56.1).
            Err(err) => {
                self.incomplete_recording_evidence = true;
                self.finalization_abandoned = true;
                self.diagnostics.record(Diagnostic::error(format!(
                    "a recording finalize task failed: {err} — the file's tail may be lost"
                )));
            }
        }
    }

    /// Non-blockingly reap every **completed** detached retirement and report
    /// its outcome. `run_channel` calls this each loop pass — the idle tick
    /// guarantees a pass even on a quiet stream, so an outcome's note lands
    /// within one tick without reception ever waiting on a file close.
    pub fn reap_retired_recordings(&mut self) {
        self.closing_files.retain(|(_, job)| !job.is_finished());
        while let Some(retired) = self.retiring.try_join_next() {
            self.note_retired_recording(retired);
        }
    }

    /// Land detached predecessor stops before a begin, for at most
    /// [`RETIRE_WAIT`]: a begin to the same destination should not race a
    /// file still closing, but a stop stuck on a drive that stopped answering
    /// must not hold up the receive loop either (§100). If one is still
    /// closing when the wait ends, the new recording meets its destination
    /// lock and reports that it could not begin (§55, §121).
    async fn land_retiring_before_begin(&mut self, key: Option<PathBuf>) -> bool {
        let deadline = self
            .retirement_deadline
            .unwrap_or_else(|| tokio::time::Instant::now() + RETIRE_WAIT);
        self.reap_retired_recordings();
        while self
            .closing_files
            .iter()
            .any(|(path, job)| Some(path) == key.as_ref() && !job.is_finished())
        {
            tokio::select! {
                biased;
                () = self.cancellation.cancelled() => return false,
                () = tokio::time::sleep_until(deadline) => break,
                joined = self.retiring.join_next() => match joined {
                    Some(outcome) => self.note_retired_recording(outcome),
                    None => break,
                }
            }
        }
        !self.cancellation.is_cancelled()
    }

    /// Await every in-flight retirement and report each outcome. Runs, bounded,
    /// before a `begin_*` (see `land_retiring_before_begin`), and in `finish`,
    /// so a channel stop reports every outcome before returning (§56.1); the
    /// Listener bounds the stop as a whole.
    async fn drain_retiring(&mut self) {
        while let Some(retired) = self.retiring.join_next().await {
            self.note_retired_recording(retired);
        }
    }

    /// Record the outcome of a recording stop honestly (§56.1): first the
    /// reports the recorder made that were not yet surfaced — a gap the stop
    /// ended among them — then the stop itself. A clean stop gets its INFO note
    /// (when `announce_clean`); a dirty one — accepted backlog truncated or
    /// finalize failed — gets an error diagnostic and a `RecordingFaulted` event.
    fn note_recording_stop(
        &mut self,
        tap: RecordingTap,
        finalized: Finalized,
        announce_clean: bool,
    ) {
        let seen = match tap {
            RecordingTap::Raw => &mut self.raw.episodes_seen,
            RecordingTap::Display => &mut self.display.episodes_seen,
        };
        self.recording_faults
            .add(tap, finalized.gap_episodes.saturating_sub(*seen));
        *seen = finalized.gap_episodes;
        self.note_recording_stop_for(tap, finalized, announce_clean, true);
    }

    fn note_recording_stop_for(
        &mut self,
        tap: RecordingTap,
        finalized: Finalized,
        announce_clean: bool,
        current: bool,
    ) {
        self.incomplete_recording_evidence |= finalized.missing_notices > 0;
        for report in finalized.reports {
            self.note_recorder_report_for(tap, report, current);
        }
        if finalized.refused {
            return;
        }
        let what = format!(
            "{} recording{}",
            tap.label(),
            if current { "" } else { " (previous session)" }
        );
        match finalized.fault {
            None => {
                if announce_clean {
                    self.diagnostics
                        .record(Diagnostic::event(format!("{what} stopped")));
                }
            }
            Some(why) => {
                self.diagnostics.record(Diagnostic::error(format!(
                    "{what} faulted while stopping on channel {}: {why}",
                    self.channel_name
                )));
                if current {
                    self.raise_recording_fault(tap);
                } else {
                    self.recording_faults.note(tap);
                }
            }
        }
    }

    /// Begin or stop **Display** recording live, without a restart (§54, ADR-012)
    /// — the Raw toggle's sibling, driving the same lazy begin / clean finalize
    /// shape. `settings`, when present, replace the stored display settings first;
    /// they're only swapped in while not actively recording (including while
    /// faulted), so a begin can't change the destination out from under an open file.
    pub async fn set_display_recording(
        &mut self,
        enabled: bool,
        settings: Option<DisplayRecordingSettings>,
    ) {
        if let Some(settings) = settings {
            if self
                .display_recorder
                .as_ref()
                .is_none_or(|recorder| recorder.recording.state() == RecordingState::Faulted)
            {
                self.display.settings = Some(settings);
            }
        }
        self.display.last_refusal = None;
        if enabled {
            self.begin_display_recording(BeginOrigin::User).await;
        } else {
            self.stop_display_recording().await;
        }
    }

    /// Lazily create the Display recording on a begin (§54, §55): a no-op if one
    /// is already on; no destination reports a fault rather than a silent
    /// no-op; the first file opens in the recorder's task, as for Raw.
    async fn begin_display_recording(&mut self, origin: BeginOrigin) {
        // Bytes that arrived before the begin are not recorded by it.
        self.release_held();
        if !self.begin_allowed(RecordingTap::Display, origin) {
            return;
        }
        let key = self.display.settings.as_ref().map(|s| s.plan().lock_path());
        if !self.land_retiring_before_begin(key).await {
            return;
        }
        if let Some(rec) = self.take_display_recorder() {
            let end = self.stream_pos_now();
            let finalized = finalize_view_recorder(self.channel_id, rec, end).await;
            self.note_recording_stop(RecordingTap::Display, finalized, false);
        }
        self.display.generation = Arc::new(());
        self.display.episodes_seen = 0;
        let Some(settings) = self.display.settings.clone() else {
            self.display.begin_faulted = true;
            self.diagnostics.record(Diagnostic::error(
                "can't begin Display recording: no destination is set",
            ));
            self.raise_recording_fault(RecordingTap::Display);
            return;
        };
        let recording = start_recording(
            DisplaySegments::new(settings.plan(), &self.run)
                .with_gap_marks(settings.extra.mark_gaps),
            settings.queue_budget,
            Timings::default(),
        );
        self.set_display_recorder(settings.extra.renderer.clone(), recording);
        self.display.begin_faulted = false;
    }

    /// Stop the Display recording (§54): retires **detached**, like the Raw
    /// sibling — reception and the Raw recording continue, and the acquisition
    /// loop never waits on the drain. A no-op if none is active. Clears a
    /// prior begin-fault so the state reads "off" again, not ⚠.
    async fn stop_display_recording(&mut self) {
        // Bytes that arrived before the stop are recorded by it.
        self.release_held();
        self.display.begin_faulted = false;
        if let Some(rec) = self.take_display_recorder() {
            let channel_id = self.channel_id;
            let end = self.stream_pos_now();
            let generation = Arc::clone(&self.display.generation);
            let seen = self.display.episodes_seen;
            #[expect(
                clippy::disallowed_methods,
                reason = "the retiring set is joined at the end of the run, and each result noted"
            )]
            let retiring = self.retiring.spawn(async move {
                let finalized = finalize_view_recorder(channel_id, rec, end).await;
                (RecordingTap::Display, finalized, true, generation, seen)
            });
            if let Some(settings) = &self.display.settings {
                self.closing_files
                    .push((settings.plan().lock_path(), retiring));
            }
        }
    }

    /// Record a non-terminal transport notice (§95, §101; ADR-007). The transport
    /// states *what happened*; the pipeline — the channel's `DiagnosticLog` owner —
    /// decides how it is recorded and reported, keeping the §95 diagnostic and the
    /// §137 event paired in one place.
    pub fn record_notice(&mut self, notice: TransportNotice) {
        match notice {
            TransportNotice::ReceptionStalled {
                channel_id,
                stalled_for,
            } => {
                self.diagnostics.record(Diagnostic::warning(format!(
                    "reception stalled over {}: listener is not keeping up; serial bytes may be lost",
                    compact_duration(STALL_WARNING),
                )));
                // The matching event (§137); advisory, non-blocking like the rest.
                // A dedicated `ReceptionStalled` event lets observers tell a stall
                // apart from any other warning (ADR-007).
                if let Some(events) = &self.events {
                    let _ =
                        events.try_send(RuntimeEvent::ReceptionStalled(channel_id, stalled_for));
                }
            }
            TransportNotice::ReceptionResumed {
                channel_id,
                stalled_for,
            } => {
                self.diagnostics.record(Diagnostic::warning(format!(
                    "reception resumed after a {} stall; serial bytes may have been lost",
                    compact_duration(stalled_for),
                )));
                if let Some(events) = &self.events {
                    let _ =
                        events.try_send(RuntimeEvent::ReceptionResumed(channel_id, stalled_for));
                }
            }
            TransportNotice::UdpKernelDrops {
                channel_id: _,
                dropped,
            } => {
                let dropped = self.socket_drops.as_ref().map(|c| c.total()).or(dropped);
                self.transport_health.udp_kernel_drops = dropped.map_or(
                    CounterAvailability::Unsupported,
                    CounterAvailability::Available,
                );
                match dropped {
                    Some(total) => self.note_kernel_drops(total, Instant::now()),
                    None => self.note_kernel_drops_uncountable(),
                }
            }
            TransportNotice::UdpArrivalTimestamps {
                channel_id: _,
                status,
            } => {
                self.transport_health.arrival_timestamps.status = status;
                // Said once, as the channel starts, so the event log beside a
                // recording says how its times were taken (ADR-077).
                let channel = &self.channel_name;
                self.diagnostics.record(match status {
                    crate::core::ArrivalTimestampStatus::KernelSoftware => {
                        Diagnostic::event(format!(
                            "UDP arrival times on channel {channel} come from the Linux kernel, \
                         as each datagram reaches this computer"
                        ))
                    }
                    crate::core::ArrivalTimestampStatus::PostRead => Diagnostic::event(format!(
                        "UDP arrival times on channel {channel} are taken by Listener just \
                         after each read"
                    )),
                    crate::core::ArrivalTimestampStatus::KernelRequestedUnavailable => {
                        Diagnostic::warning(format!(
                            "Linux could not turn on kernel arrival times for channel \
                             {channel}, so Listener takes them just after each read"
                        ))
                    }
                });
            }
            TransportNotice::UdpSharedPort {
                channel_id: _,
                status,
            } => {
                self.transport_health.udp_shared_port = status;
                if status == SharedPortStatus::NotApplied {
                    self.diagnostics.record(Diagnostic::warning(format!(
                        "shared port requested on channel {}, but the OS did not apply \
                         address reuse: the port is not shared",
                        self.channel_name
                    )));
                }
            }
            TransportNotice::UdpReceiveBuffer {
                channel_id: _,
                buffer,
            } => {
                self.transport_health.udp_receive_buffer = Some(buffer);
                if buffer.is_short() {
                    let fix = if cfg!(target_os = "linux") {
                        "; raise net.core.rmem_max to allow it"
                    } else {
                        ""
                    };
                    self.diagnostics.record(Diagnostic::warning(format!(
                        "channel {} has a {}-byte receive buffer, less than the {} bytes \
                         requested{fix}",
                        self.channel_name, buffer.granted, buffer.requested
                    )));
                }
            }
            TransportNotice::TransportFaulted {
                channel_id: _,
                cause,
            } => {
                // The fault's CAUSE, retained where an operator will look for
                // it (the diagnostics log, which survives stop via the
                // retained snapshot). The paired `ChannelFaulted` lifecycle
                // event (§137) is emitted by the fault monitor, not here.
                self.diagnostics.record(Diagnostic::error(format!(
                    "{}{cause}",
                    transport_fault_prefix(&self.channel_name)
                )));
            }
        }
    }

    fn transport_health_at(&self, now: Instant) -> TransportHealth {
        let mut health = self.transport_health;
        if let Some(state) = &self.serial_stall_state {
            let stalls = state.snapshot();
            health.serial_stalls = Some(SerialStallSummary {
                episodes: stalls.completed_episodes,
                total: stalls.completed_total,
                max: stalls.completed_max,
                active_for: stalls
                    .active_since
                    .map(|started| now.saturating_duration_since(started)),
            });
        }
        health
    }

    /// Start a free-space and size check for each running recording that has
    /// none in flight (§56.2). Called periodically, not per write. The check runs
    /// detached — a hung drive or share must not hold up reception (§96) — and
    /// [`reap_disk_checks`](Self::reap_disk_checks) applies what it finds. A
    /// check that never returns is not joined by another.
    pub fn check_recording_disks(&mut self) {
        if let (Some(recorder), Some(settings)) =
            (self.raw_recorder.as_ref(), self.raw.settings.as_ref())
        {
            self.raw
                .disk
                .start_check(&self.run, settings.plan(), recorder.current_file());
        }
        if let (Some(rec), Some(settings)) = (
            self.display_recorder.as_ref(),
            self.display.settings.as_ref(),
        ) {
            self.display
                .disk
                .start_check(&self.run, settings.plan(), rec.recording.current_file());
        }
    }

    /// Apply each disk check that has finished, and report one that has run past
    /// its limit (§56.2). Awaits only checks that have already finished, so it
    /// never holds up the loop.
    pub async fn reap_disk_checks(&mut self) {
        for tap in [RecordingTap::Raw, RecordingTap::Display] {
            let watch = self.disk_watch_mut(tap);
            let Some(check) = watch.check.as_mut() else {
                continue;
            };
            let result = if check.handle.is_finished() {
                let check = watch.check.take().expect("a check is in flight");
                match check.handle.await {
                    Ok(Ok(found)) => Ok(found),
                    Ok(Err(error)) => Err(error.to_string()),
                    Err(join) => Err(format!("the check failed: {join}")),
                }
            } else if !check.overdue && check.started.elapsed() >= DISK_CHECK_LIMIT {
                check.overdue = true;
                Err(format!(
                    "the check has not finished after {} s",
                    DISK_CHECK_LIMIT.as_secs()
                ))
            } else {
                continue;
            };
            self.apply_disk_check(tap, result);
        }
    }

    /// Act on one disk check (§56.2): keep the sizes and free space for status,
    /// and report a failed check once, and its recovery once.
    fn apply_disk_check(&mut self, tap: RecordingTap, result: Result<DiskFound, String>) {
        let what = format!("{} recording", tap.label());
        let channel = self.channel_name.clone();
        let watch = self.disk_watch_mut(tap);
        let found = match result {
            Ok(found) => found,
            Err(error) => {
                watch.free_space = None;
                watch.total_size = None;
                if !std::mem::replace(&mut watch.check_failing, true) {
                    self.diagnostics.record(Diagnostic::warning(format!(
                        "could not check free disk space for {what} on channel {channel}: {error}"
                    )));
                }
                return;
            }
        };
        let check_recovered = std::mem::replace(&mut watch.check_failing, false);
        watch.free_space = Some(found.free);
        watch.total_size = Some(found.files);
        watch.others = found.others;
        if check_recovered {
            self.diagnostics.record(Diagnostic::event(format!(
                "free disk space for {what} on channel {channel} can be checked again"
            )));
        }
    }

    fn disk_watch_mut(&mut self, tap: RecordingTap) -> &mut DiskWatch {
        match tap {
            RecordingTap::Raw => &mut self.raw.disk,
            RecordingTap::Display => &mut self.display.disk,
        }
    }

    /// What status shows about the running `tap` recording (§56.2).
    fn recording_status(&self, tap: RecordingTap) -> Option<RecordingStatus> {
        let (current_file, bytes_written, unstable, rotation, watch) = match tap {
            RecordingTap::Raw => {
                let recorder = self.raw_recorder.as_ref()?;
                let settings = self.raw.settings.as_ref();
                (
                    recorder.current_file(),
                    recorder.bytes_written(),
                    recorder.is_unstable(),
                    settings.map(|s| s.file_rotation),
                    &self.raw.disk,
                )
            }
            RecordingTap::Display => {
                let recording = &self.display_recorder.as_ref()?.recording;
                let settings = self.display.settings.as_ref();
                (
                    recording.current_file(),
                    recording.bytes_written(),
                    recording.is_unstable(),
                    settings.map(|s| s.file_rotation),
                    &self.display.disk,
                )
            }
        };
        Some(RecordingStatus {
            current_file,
            bytes_written,
            total_size: watch.total_size,
            free_space: watch.free_space,
            next_rotation: rotation
                .and_then(|policy| next_period_start(policy, std::time::SystemTime::now())),
            unstable,
        })
    }

    /// Record an INFO diagnostic (§88) — a lifecycle note for the diagnostics log.
    fn record_event(&mut self, message: impl Into<String>) {
        self.diagnostics.record(Diagnostic::event(message));
    }

    /// Called at Channel stop (§110, §112): finalize the recorders — flush and
    /// close (§56). In-flight bytes already accepted by a recorder are written. The
    /// stop-time INFO notes recorded here reach the GUI because the orchestrator takes
    /// one final snapshot of the returned pipeline after this runs (see `drain_handle`).
    ///
    /// The retirements and finalizes together are bounded by
    /// [`Listener::STOP_GRACE`](crate::runtime::Listener::STOP_GRACE), the limit a user
    /// Stop already gets. A faulted Channel keeps its handle until the user stops it,
    /// so without this bound a close stuck on a removed drive would keep the task
    /// (and every status request queued behind it) alive for ever. When the limit
    /// passes, the same "finalization incomplete" error a user Stop logs is recorded.
    pub async fn finish(&mut self) {
        let grace = crate::runtime::Listener::STOP_GRACE;
        if tokio::time::timeout(grace, self.finalize_recordings())
            .await
            .is_err()
        {
            self.finalization_abandoned = true;
            self.diagnostics
                .record(finalization_incomplete(&self.channel_name, grace));
        }
        self.flush_notify_log();
        self.reconcile_socket_drops();
        self.flush_kernel_drop_log();
        self.record_event("Channel stopped");
    }

    /// Whether [`finish`](Self::finish) gave up at the stop grace. Its
    /// diagnostic is already recorded.
    pub fn finalization_abandoned(&self) -> bool {
        self.finalization_abandoned
    }

    async fn finalize_recordings(&mut self) {
        // The run is ending: nothing is held back any more.
        self.release_held();
        // Land any detached stops first: a channel stop reports every
        // recording outcome before the final snapshot is taken (§56.1).
        self.drain_retiring().await;
        let mut raw_down = not_recording(self.raw_recording_state());
        if let Some(recorder) = self.take_raw_recorder() {
            let finalized = recorder.finalize().await;
            raw_down |= finalized.fault.is_some();
            self.note_recording_stop(RecordingTap::Raw, finalized, true);
        }
        let end = self.stream_pos_now();
        self.display.disk = DiskWatch::default();
        let mut display_down = not_recording(self.display_recording_state());
        if let Some(rec) = self.display_recorder.take() {
            let finalized = finalize_view_recorder(self.channel_id, rec, end).await;
            display_down |= finalized.fault.is_some();
            self.note_recording_stop(RecordingTap::Display, finalized, false);
        }
        self.recording_faults.note_stop(RecordingTap::Raw, raw_down);
        self.recording_faults
            .note_stop(RecordingTap::Display, display_down);
    }

    // --- Inspection (used by the runtime and tests) ---

    pub fn channel_id(&self) -> ChannelId {
        self.channel_id
    }

    /// Attach a Display Recording to the Channel's Display View (§54),
    /// rendering each chunk with `renderer`.
    pub fn set_display_recorder(
        &mut self,
        renderer: DisplayView,
        recording: Recording<RenderedOutput>,
    ) {
        self.display_recorder = Some(ViewRecorder {
            renderer: StreamRenderer::new(renderer),
            recording,
        });
    }

    /// The Display's pause handle (§11, §48). The caller keeps a clone to
    /// pause/resume the Display across the pipeline-task boundary.
    pub fn display_pause(&self) -> DisplayPause {
        self.display_pause.clone()
    }

    pub fn diagnostics(&self) -> &DiagnosticLog {
        &self.diagnostics
    }

    /// Current raw-recording state (§53). `None` if no recorder is attached and none
    /// was attempted; `Some(Faulted)` if a begin failed to open the file (so the GUI
    /// shows ⚠ rather than "off" when "Record on start" couldn't start).
    pub fn raw_recording_state(&self) -> Option<RecordingState> {
        match self.raw_recorder.as_ref() {
            Some(r) => Some(r.state()),
            None if self.raw.begin_faulted => Some(RecordingState::Faulted),
            None => None,
        }
    }

    /// Current display-recording state (§54), mirroring
    /// [`raw_recording_state`](Self::raw_recording_state): the primary view's
    /// recorder state, `Some(Faulted)` after a failed begin, `None` when off.
    pub fn display_recording_state(&self) -> Option<RecordingState> {
        match self.display_recorder.as_ref() {
            Some(rec) => Some(rec.recording.state()),
            None if self.display.begin_faulted => Some(RecordingState::Faulted),
            None => None,
        }
    }

    /// Cheap O(1) counters for a multi-channel overview (§91.1): liveness and
    /// timing plus per-severity diagnostic counts and the boundary-save total. Polled
    /// per-Channel each tick; [`snapshot`](Self::snapshot) (the full diagnostic/match
    /// detail) is reserved for the Channel actually on screen, and the scrollback
    /// bytes come from [`stream_delta`](Self::stream_delta) — neither call clones the
    /// scrollback.
    pub fn stats(&self) -> ChannelStats {
        let now = Instant::now();
        ChannelStats {
            provenance: super::snapshot::Provenance::Fresh,
            // Placeholders: lifecycle is the orchestrator's, not the pipeline's —
            // `Listener::channel_stats` stamps the effective state before serving.
            state: crate::core::ChannelState::Running,
            reconnect_pending: false,
            reconnect: None,
            activity: self.activity.snapshot(now),
            // This run's own; the orchestrator adds what came before it
            // since the Channel last started.
            event_count: self.diagnostics.recorded().events,
            warning_count: self.diagnostics.recorded().warnings,
            error_count: self.diagnostics.recorded().errors,
            raw_recording: self.raw_recording_state(),
            display_recording: self.display_recording_state(),
            raw_recording_status: self.recording_status(RecordingTap::Raw),
            display_recording_status: self.recording_status(RecordingTap::Display),
            display_paused: self.display_pause.is_paused(),
            match_boundary_saves: self.match_rules.boundary_saves(),
            match_limit_hits: self.match_rules.limit_hits(),
            ingest_delay: self.ingest_delay,
            recent_ingest_delay: self.recent_ingest_delay.snapshot_at(now),
            ingest_processing: self.ingest_processing,
            recent_ingest_processing: self.recent_ingest_processing.snapshot_at(now),
            chunk_shape: self.chunk_shape,
            transport_health: self.transport_health_at(now),
            ingest_queue: self.ingest_queue(),
            raw_recording_queue: self.raw_recording_queue(),
            incomplete_recording_evidence: self.evidence_incomplete(),
        }
    }

    /// Ingest queue occupancy for the stats/snapshot views (§99).
    fn ingest_queue(&self) -> QueueDepth {
        QueueDepth {
            current: self.ingest_depth,
            peak: self.ingest_peak,
            capacity: self.ingest_capacity,
        }
    }

    /// Take the active Raw recorder while preserving its queue high-water mark.
    fn take_raw_recorder(&mut self) -> Option<Recording<Arc<ReceivedData>>> {
        self.collect_recording_evidence();
        if let Some(recorder) = self.raw_recorder.as_ref() {
            let (_, peak, capacity) = recorder.queue_depth();
            let retained = self.raw_recording_queue_history.get_or_insert_default();
            retained.peak = retained.peak.max(peak);
            retained.capacity = retained.capacity.max(capacity);
            retained.current = 0;
        }
        self.raw.disk = DiskWatch::default();
        self.raw_recorder.take()
    }

    /// Take the Display recorder, forgetting its disk watch.
    fn take_display_recorder(&mut self) -> Option<ViewRecorder> {
        self.collect_recording_evidence();
        self.display.disk = DiskWatch::default();
        self.display_recorder.take()
    }

    /// Raw-recording queue occupancy, retaining the run peak after a recorder is
    /// finalized or replaced (§56.1).
    fn raw_recording_queue(&self) -> Option<QueueDepth> {
        let active = self.raw_recorder.as_ref().map(|r| {
            let (current, peak, capacity) = r.queue_depth();
            QueueDepth {
                current,
                peak,
                capacity,
            }
        });
        match (self.raw_recording_queue_history, active) {
            (Some(history), Some(mut active)) => {
                active.peak = active.peak.max(history.peak);
                active.capacity = active.capacity.max(history.capacity);
                Some(active)
            }
            (history, None) => history,
            (None, active) => active,
        }
    }

    /// The retained diagnostics as a shared snapshot, rebuilt only when the log
    /// has actually changed (§88, §124).
    ///
    /// The GUI polls this several times a second for the selected Channel, for the
    /// life of a run that may last weeks, while the log itself changes rarely. The
    /// revision check turns that steady state into an `Arc` clone instead of a deep
    /// copy of every retained entry and its message string.
    fn diagnostics_snapshot(&mut self) -> Arc<DiagnosticsSnapshot> {
        let revision = self.diagnostics.revision();
        if let Some((cached_revision, cached)) = &self.diagnostics_cache {
            if *cached_revision == revision {
                return Arc::clone(cached);
            }
        }
        let rebuilt = Arc::new(DiagnosticsSnapshot {
            events: self.diagnostics.events().cloned().collect(),
            warnings: self.diagnostics.warnings().cloned().collect(),
            errors: self.diagnostics.errors().cloned().collect(),
        });
        self.diagnostics_cache = Some((revision, Arc::clone(&rebuilt)));
        rebuilt
    }

    /// Build an owned, point-in-time snapshot of the *small* observable state (§137,
    /// ADR-006): the Display's pause state, diagnostics, recent match firings, recording
    /// state, liveness, and the stream's end offset. The scrollback bytes are **not**
    /// included — they are fetched incrementally via [`stream_delta`](Self::stream_delta)
    /// so this stays cheap at high throughput.
    pub fn snapshot(&mut self) -> ChannelSnapshot {
        self.collect_recording_evidence();
        let now = Instant::now();
        let diagnostics = self.diagnostics_snapshot();
        ChannelSnapshot {
            channel_id: self.channel_id,
            provenance: super::snapshot::Provenance::Fresh,
            // Placeholders — the orchestrator stamps the effective lifecycle state
            // before serving (see `ChannelStats::state`).
            state: crate::core::ChannelState::Running,
            reconnect_pending: false,
            reconnect: None,
            last_run_summary: None,
            display_paused: Some(self.display_pause.is_paused()),
            diagnostics,
            diagnostic_counts: self.diagnostics.recorded(),
            raw_recording: self.raw_recording_state(),
            display_recording: self.display_recording_state(),
            raw_recording_status: self.recording_status(RecordingTap::Raw),
            display_recording_status: self.recording_status(RecordingTap::Display),
            activity: self.activity.snapshot(now),
            matches: self.recent_matches.iter().cloned().collect(),
            match_boundary_saves: self.match_rules.boundary_saves(),
            match_limit_hits: self.match_rules.limit_hits(),
            ingest_delay: self.ingest_delay,
            recent_ingest_delay: self.recent_ingest_delay.snapshot_at(now),
            ingest_processing: self.ingest_processing,
            recent_ingest_processing: self.recent_ingest_processing.snapshot_at(now),
            chunk_shape: self.chunk_shape,
            transport_health: self.transport_health_at(now),
            // The scrollback bytes are fetched incrementally (StreamDelta), not
            // bundled here — only the cursor target travels in the snapshot.
            stream_end_offset: self.stream_end_offset(),
            ingest_queue: self.ingest_queue(),
            raw_recording_queue: self.raw_recording_queue(),
            incomplete_recording_evidence: self.evidence_incomplete(),
        }
    }

    /// The position just past the last received byte, now — for recorder
    /// items that belong to no chunk (§56.1).
    fn stream_pos_now(&self) -> StreamPos {
        StreamPos {
            offset: self.activity.total_bytes(),
            at: std::time::SystemTime::now(),
        }
    }

    /// Absolute stream offset just past the last retained byte (§87): total bytes
    /// accepted into the scrollback since Start.
    /// When the oldest held byte must be released by (ADR-102), if any is
    /// held.
    pub fn release_deadline(&self) -> Option<Instant> {
        self.release.deadline()
    }

    /// Release every held byte to the view and the Display recording now
    /// (§50.2): at the hold's time limit, before a quiet-time firing, and
    /// when a recording begins or stops or the run ends.
    pub fn release_held(&mut self) {
        let released = self.release.take_all();
        let _ = self.deliver(released, true);
    }

    /// Give released pieces to the view and, when `record` is set, to the
    /// Display recording, each with the annotations on its bytes and its
    /// read's arrival time (§59). Returns the pieces when `record` is not
    /// set, for a read the Display recording takes later.
    fn deliver(&mut self, released: Vec<Released>, record: bool) -> Vec<Released> {
        let (base, carry) = self.match_rules.carry();
        let within = |a: &Anchor| (base..base + carry.len() as u64).contains(&a.offset);
        self.released_marks.retain(within);
        self.released_marks.extend(
            released
                .iter()
                .flat_map(|r| r.marks.iter())
                .filter(|a| within(a))
                .cloned(),
        );
        for Released { piece, marks } in &released {
            if let Some(view) = piece.view {
                debug_assert_eq!(view, self.stream_end_offset(), "view bytes in order");
                self.append_view(piece.bytes());
                for mark in marks {
                    self.place_view_mark(ViewMark {
                        offset: view + (mark.offset - piece.offset),
                        rule_id: mark.rule_id,
                        before: mark.before,
                        text: mark.text.clone(),
                    });
                }
            }
            if record {
                self.record_display_bytes(
                    piece.bytes(),
                    marks,
                    piece.offset,
                    piece.data.received_at,
                );
            }
        }
        if record {
            Vec::new()
        } else {
            released
        }
    }

    /// Keep `bytes` in the stream scrollback (§87), exactly as received,
    /// trimmed from the front.
    fn append_view(&mut self, bytes: &[u8]) {
        if bytes.len() >= self.stream_cap {
            // One piece already exceeds the cap: keep only its tail. Every
            // buffered byte plus the dropped prefix is evicted; account for
            // all of it in the absolute offset.
            let dropped = self.stream_buf.len() as u64 + (bytes.len() - self.stream_cap) as u64;
            self.stream_dropped += dropped;
            self.stream_buf.clear();
            self.stream_buf
                .extend(bytes[bytes.len() - self.stream_cap..].iter().copied());
        } else {
            self.stream_buf.extend(bytes.iter().copied());
            let overflow = self.stream_buf.len().saturating_sub(self.stream_cap);
            if overflow > 0 {
                self.stream_buf.drain(..overflow);
                self.stream_dropped += overflow as u64;
            }
        }
        // A mark lives as long as its byte.
        while self
            .view_marks
            .front()
            .is_some_and(|(_, mark)| mark.offset < self.stream_dropped)
        {
            self.view_marks.pop_front();
        }
    }

    /// Keep a Mark annotation for the view, sent with the next delta.
    fn place_view_mark(&mut self, mark: ViewMark) {
        if self.view_marks.len() == MAX_VIEW_MARKS {
            self.view_marks.pop_front();
        }
        let placed = self.stream_end_offset();
        self.view_marks.push_back((placed, mark));
    }

    pub fn stream_end_offset(&self) -> u64 {
        self.stream_dropped + self.stream_buf.len() as u64
    }

    /// Incremental scrollback read (§87): the bytes at or after absolute offset
    /// `since`. Returns only what is new since the consumer's cursor — O(returned
    /// bytes), not O(buffer) — so the runtime ships just the delta and the consumer
    /// renders just the delta.
    ///
    /// If `since` is at/after the end, the delta is empty. If `since` is behind the
    /// retained window (its bytes were evicted), the whole window is returned with
    /// `base_offset > since`, signalling the consumer to reset rather than append.
    pub fn stream_delta(&self, since: u64) -> StreamDelta {
        let start = self.stream_dropped; // absolute offset of stream_buf[0]
        let end = start + self.stream_buf.len() as u64;
        // Clamp the requested cursor into the retained window.
        let from = since.clamp(start, end);
        let skip = (from - start) as usize;
        // Bulk-copy the two ring segments (one memcpy each) instead of a per-byte
        // iterator walk.
        let (front, back) = self.stream_buf.as_slices();
        let mut out = Vec::with_capacity(self.stream_buf.len() - skip);
        if skip < front.len() {
            out.extend_from_slice(&front[skip..]);
            out.extend_from_slice(back);
        } else {
            out.extend_from_slice(&back[skip - front.len()..]);
        }
        let bytes: Arc<[u8]> = out.into();
        let marks = self
            .view_marks
            .iter()
            .filter(|(placed, _)| *placed >= from)
            .map(|(_, mark)| mark.clone())
            .collect();
        StreamDelta {
            generation: self.stream_generation,
            base_offset: from,
            bytes,
            end_offset: end,
            marks,
        }
    }

    /// Test/diagnostic accessor: the full retained scrollback, verbatim (§87). Live
    /// consumers use [`stream_delta`](Self::stream_delta) instead.
    #[cfg(test)]
    fn stream_tail(&self) -> Vec<u8> {
        self.stream_buf.iter().copied().collect()
    }
}

/// Whether a recording that is on was not recording: in a gap, or faulted
/// because it never began. A recording that is off is not down.
fn not_recording(state: Option<RecordingState>) -> bool {
    matches!(
        state,
        Some(RecordingState::Gap(_) | RecordingState::Faulted)
    )
}

/// Finalize one Display recording: flush the streaming renderer's tail (a
/// still-carried incomplete sequence and any deferred annotations — rendered
/// lossily now that the stream has truly ended) into the recording, then
/// finalize the file (§56, ADR-018). `end` is the stream position the tail
/// belongs to.
async fn finalize_view_recorder(
    channel_id: ChannelId,
    mut rec: ViewRecorder,
    end: StreamPos,
) -> Finalized {
    let tail = rec.renderer.finish();
    if !tail.is_empty() {
        rec.recording.try_record(
            RenderedOutput {
                channel_id,
                text: tail,
                timestamp: None,
            },
            end,
        );
    }
    rec.recording.finalize().await
}

/// How long a disk check may run before it is reported as failing (§56.2).
const DISK_CHECK_LIMIT: Duration = Duration::from_secs(2);

/// What one disk check found (§56.2).
#[derive(Clone, Debug)]
struct DiskFound {
    /// Free bytes on the destination's filesystem.
    free: u64,
    /// The total size of the recording's files.
    files: u64,
    /// What the size was built from, to carry into the next check.
    others: Option<OtherFiles>,
}

/// The size of a recording's files other than the segment being written,
/// scanned once when that segment became current (§56.2). Closed segments no
/// longer grow, so a later check adds only the current segment's own size —
/// its cost does not grow with the number of files in the folder.
#[derive(Clone, Debug)]
struct OtherFiles {
    current: PathBuf,
    size: u64,
}

/// A disk check running on the blocking pool.
struct DiskCheck {
    started: Instant,
    /// Whether this check has already been reported as running too long.
    overdue: bool,
    handle: tokio::task::JoinHandle<std::io::Result<DiskFound>>,
}

/// A running recording's destination as the disk check last saw it (§56.2).
#[derive(Default)]
struct DiskWatch {
    free_space: Option<u64>,
    total_size: Option<u64>,
    /// A failed check has been reported; the next success notes the recovery.
    check_failing: bool,
    check: Option<DiskCheck>,
    /// The last scan of the other files, reused while the same segment is
    /// current. Dropped with the watch when the recording stops.
    others: Option<OtherFiles>,
    /// Runs inside each check before it touches the disk (tests use it to
    /// hold one).
    #[cfg(test)]
    before: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl DiskWatch {
    /// Start a check of `plan`'s destination as a call on `run`'s check
    /// lane, unless one is in flight here or any check of the run is still
    /// inside, whatever watch started it: a check whose watch was dropped
    /// with its recording still holds the lane until its OS calls return.
    /// A skipped check is not queued; the next periodic one tries again.
    /// `current` is the segment being written: the folder is scanned when it
    /// changes (and at the first check), not on every check.
    fn start_check(&mut self, run: &Run, plan: SegmentPlan, current: Option<PathBuf>) {
        if self.check.is_some() {
            return;
        }
        let Some(lane) = run.try_lane(Lane::Check) else {
            return;
        };
        let known = self
            .others
            .clone()
            .filter(|others| Some(&others.current) == current.as_ref());
        #[cfg(test)]
        let before = self.before.clone();
        #[expect(
            clippy::disallowed_methods,
            reason = "the destination check awaits it; a panic is a failed check"
        )]
        let handle = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(before) = before {
                before();
            }
            let found = check_destination(&plan, current, known);
            lane.finish();
            found
        });
        self.check = Some(DiskCheck {
            started: Instant::now(),
            overdue: false,
            handle,
        });
    }
}

/// The blocking body of a destination check (§56.2).
fn check_destination(
    plan: &SegmentPlan,
    current: Option<PathBuf>,
    known: Option<OtherFiles>,
) -> std::io::Result<DiskFound> {
    let folder = plan.folder();
    let free = fs4::available_space(&folder)?;
    let Some(current) = current else {
        // No segment is open, so there is nothing to keep a scan for.
        return Ok(DiskFound {
            free,
            files: plan.files_size()?,
            others: None,
        });
    };
    let others = match known {
        Some(known) => known,
        None => OtherFiles {
            size: plan.files_size_except(&current)?,
            current,
        },
    };
    let own = plan.segment_size(&others.current);
    Ok(DiskFound {
        free,
        files: others.size.saturating_add(own),
        others: Some(others),
    })
}

/// The error logged when a Channel's stop did not finish within `grace`, so the
/// end of its recordings may be missing (§113, §118). Shared by the Listener's
/// abandoned user Stop and the pipeline's own bounded [`ChannelPipeline::finish`].
pub(crate) fn finalization_incomplete(channel_name: &str, grace: Duration) -> Diagnostic {
    Diagnostic::error(format!(
        "finalization incomplete on channel {channel_name}: its stop did not finish within {} s, \
         so the end of its recordings may be missing",
        grace.as_secs()
    ))
}

/// The error for a Channel whose pipeline task failed before it confirmed
/// that its recordings were closed.
pub(crate) fn finalization_failed(channel_name: &str) -> Diagnostic {
    Diagnostic::error(format!(
        "finalization incomplete on channel {channel_name}: it failed before it confirmed that \
         its recordings were closed, so the end of its recordings may be missing"
    ))
}

/// The async ingest loop for one Channel (§102, §110, §111).
///
/// Drains the bounded Transport→Pipeline channel until cancelled or the sender
/// is dropped, then returns the pipeline so the caller can finalize/inspect it.
/// Cancellation is cooperative and checked first (`biased`) so shutdown does not
/// depend on draining the queue (§111).
///
/// Between reads it also serves snapshot/stats/stream-delta requests (§137, ADR-006,
/// ADR-011) and records transport notices (§95, §101, ADR-007): a requester sends a
/// oneshot reply on `requests` and the loop answers (the small snapshot, cheap stats,
/// or an incremental stream delta) from current state; a transport sends a
/// `TransportNotice` on `notices` and the loop records it as a diagnostic. Both are checked ahead of reads (they are rare and cheap) so
/// they are serviced promptly; a closed `requests`/`notices` channel simply stops
/// being polled.
pub async fn run_channel(
    mut ingest: Receiver<ReceivedData>,
    mut requests: Receiver<PipelineRequest>,
    mut notices: Receiver<TransportNotice>,
    mut pipeline: ChannelPipeline,
    cancel: CancellationToken,
) -> ChannelPipeline {
    pipeline.cancellation = cancel.clone();
    let mut requests_open = true;
    let mut notices_open = true;
    let mut ingest_open = true;
    // The transport ended — a fault, or a stop that closed it — rather than the
    // pipeline being cancelled.
    let mut transport_ended = false;
    // Periodic free-space and size check for running recordings (§56.2) — not
    // per write. Nothing is checked while no recording runs.
    let mut disk_check = tokio::time::interval(Duration::from_secs(5));
    disk_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Recorder maintenance cadence, independent of rule timing. It bounds
    // recorder-report visibility and detached-stop outcome reaping on a quiet
    // stream; Idle rules use exact deadlines below rather than this poll.
    let mut recorder_check = tokio::time::interval(Duration::from_millis(250));
    recorder_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    pipeline.record_event("Channel started");
    // "Record on start" (§53): begin once at startup through the same path as the live
    // Record toggle, so a failure (e.g. Refuse over an existing file) records a
    // diagnostic and emits RecordingFaulted instead of failing silently.
    if pipeline.should_auto_begin_recording() {
        pipeline.begin_recording(BeginOrigin::Automatic).await;
    }
    if pipeline.display.auto_begin {
        pipeline
            .begin_display_recording(BeginOrigin::Automatic)
            .await;
    }
    loop {
        // Detached recorder stops (§56.1): report any outcome that landed
        // since the last pass. Non-blocking — reception never waits on a
        // file close; the recorder-maintenance tick guarantees a pass on quiet input.
        pipeline.reap_retired_recordings();
        pipeline.reap_disk_checks().await;
        let idle_deadline = pipeline.next_idle_deadline(Instant::now());
        let release_deadline = pipeline.release_deadline();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            req = requests.recv(), if requests_open => match req {
                Some(PipelineRequest::Snapshot(tx)) => {
                    let _ = tx.send(pipeline.snapshot());
                }
                Some(PipelineRequest::Stats(tx)) => {
                    let _ = tx.send(pipeline.stats());
                }
                Some(PipelineRequest::StreamDelta { since, reply }) => {
                    let _ = reply.send(pipeline.stream_delta(since));
                }
                Some(PipelineRequest::SetRecording { enabled, settings }) => {
                    pipeline.set_recording(enabled, settings).await;
                }
                Some(PipelineRequest::SetDisplayRecording { enabled, settings }) => {
                    pipeline.set_display_recording(enabled, settings).await;
                }
                None => requests_open = false, // all requesters gone; keep running
            },
            notice = notices.recv(), if notices_open => match notice {
                Some(notice) => pipeline.record_notice(notice),
                // Every notice sender is gone (transport ended, fault monitor
                // done). Once ingest is closed too, nothing more can arrive.
                None => {
                    notices_open = false;
                    if !ingest_open {
                        transport_ended = true;
                        break;
                    }
                }
            },
            _ = disk_check.tick() => pipeline.check_recording_disks(),
            _ = recorder_check.tick() => pipeline.poll_recorders(),
            // A held byte is shown at the latest by its time limit (ADR-102).
            () = wait_for_idle_deadline(release_deadline) => pipeline.release_held(),
            () = wait_for_idle_deadline(idle_deadline), if ingest.is_empty() => {
                if !ingest.is_empty() { continue; }
                pipeline.evaluate_idle_rules(Instant::now());
                pipeline.apply_pending_records().await;
                // Recorders report from their own tasks; on a quiet stream a
                // tick is the only place those reports surface (§56.1).
                pipeline.poll_recorders();
            }
            maybe = ingest.recv(), if ingest_open => match maybe {
                Some(data) => {
                    // Sample ingest occupancy for stress testing (§99): `len()` after a
                    // recv is the backlog still waiting — +1 for the item just taken is
                    // the depth at arrival. Tracks a high-water mark a 5 Hz poll misses.
                    pipeline.record_ingest_depth(ingest.len() + 1, ingest.max_capacity());
                    // Process any genuine silence up to this arrival. At
                    // equality Idle precedes the first byte of the new episode.
                    if pipeline.match_rules.has_idle_rule() {
                        pipeline.evaluate_idle_rules(data.received_at.monotonic);
                        pipeline.apply_pending_records().await;
                    }
                    pipeline.ingest(data);
                    // A `Record` action may have been queued by a rule (§50.2).
                    pipeline.apply_pending_records().await;
                }
                // Transport gone and backlog fully drained (mpsc `None` =
                // closed AND empty, §110). Don't break yet: a spontaneous
                // fault's CAUSE may still be in flight on the notices channel
                // — the monitor learns the outcome only after the transport's
                // senders drop, so the notice can trail the ingest close. The
                // loop ends when the notices side closes too (the monitor
                // always terminates right after the transport, so this cannot
                // hang).
                None => {
                    if !notices_open {
                        transport_ended = true;
                        break;
                    }
                    ingest_open = false;
                }
            },
        }
    }
    pipeline.finish().await;
    if transport_ended && requests_open {
        answer_status_until_stopped(&mut requests, &mut pipeline, &cancel).await;
    }
    pipeline
}

/// What a transport fault's diagnostic says before its cause, as in "transport
/// fault on channel GPS: serial read failed: …". Linemon, which has no
/// channels to name, takes it off.
pub(crate) fn transport_fault_prefix(channel: &str) -> String {
    format!("transport fault on channel {channel}: ")
}

/// Keep answering status after the transport has ended on its own, until the
/// Channel is stopped (its request queue closes) or the pipeline is cancelled.
/// A fault's cause is recorded just before the end, so without this every
/// later snapshot was an earlier one that did not have it, and Linemon and
/// the Channel view said the port stopped with no reason. The recordings are
/// already finalized, so a recording command is ignored.
async fn answer_status_until_stopped(
    requests: &mut Receiver<PipelineRequest>,
    pipeline: &mut ChannelPipeline,
    cancel: &CancellationToken,
) {
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            req = requests.recv() => match req {
                Some(PipelineRequest::Snapshot(tx)) => {
                    let _ = tx.send(pipeline.snapshot());
                }
                Some(PipelineRequest::Stats(tx)) => {
                    let _ = tx.send(pipeline.stats());
                }
                Some(PipelineRequest::StreamDelta { since, reply }) => {
                    let _ = reply.send(pipeline.stream_delta(since));
                }
                Some(
                    PipelineRequest::SetRecording { .. }
                    | PipelineRequest::SetDisplayRecording { .. },
                ) => {}
                None => return,
            },
        }
    }
}

/// Wait until `deadline`, or forever when there is none. The caller drops and
/// recomputes this future on every loop pass, so new data restarts the wait.
async fn wait_for_idle_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => {
            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
        }
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod reservation_tests {
    use super::*;
    use crate::record::{FileRotationPolicy, OverwritePolicy};
    use crate::runtime::lifecycle::WorkPool;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    /// Reservations, correction 1: a destination check keeps the run's check
    /// lane until its closure returns. A recording stopped and begun again
    /// gets a fresh watch, but its first check does not start while the old
    /// one is still inside; it is skipped, and starts once the lane is free.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_check_starts_only_when_none_of_the_run_is_inside() {
        let dir = std::env::temp_dir().join(format!("listener-check-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let plan = SegmentPlan {
            destination: dir.join("run.raw"),
            channel: "GPS".to_owned(),
            ext: ".raw".to_owned(),
            rotation: FileRotationPolicy::None,
            overwrite: OverwritePolicy::AppendIfExists,
            size_cap: None,
        };
        let pool = WorkPool::with_limit(4);
        let run = pool.admit_run(1, None, 4).unwrap();
        let entered = Arc::new(AtomicUsize::new(0));
        let (leave_tx, leave_rx) = std::sync::mpsc::channel::<()>();
        let leave_rx = Arc::new(Mutex::new(leave_rx));
        let hook: Arc<dyn Fn() + Send + Sync> = {
            let entered = Arc::clone(&entered);
            Arc::new(move || {
                if entered.fetch_add(1, Ordering::AcqRel) == 0 {
                    let _ = leave_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(30));
                }
            })
        };
        let mut old = DiskWatch {
            before: Some(Arc::clone(&hook)),
            ..DiskWatch::default()
        };
        old.start_check(&run, plan.clone(), None);
        tokio::time::timeout(Duration::from_secs(5), async {
            while entered.load(Ordering::Acquire) == 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        // The recording stops: its watch, and the check's handle, are dropped.
        drop(old);

        let mut new = DiskWatch {
            before: Some(hook),
            ..DiskWatch::default()
        };
        new.start_check(&run, plan.clone(), None);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            entered.load(Ordering::Acquire),
            1,
            "a second check entered while the first was inside"
        );
        assert!(new.check.is_none(), "the check was skipped, not queued");

        leave_tx.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        new.start_check(&run, plan, None);
        let check = new.check.take().expect("the lane is free again");
        tokio::time::timeout(Duration::from_secs(5), check.handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(entered.load(Ordering::Acquire), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::schema::DEFAULT_SIZE_CAP;
    use crate::config::MatchCondition;
    use crate::core::ChunkTime;
    use crate::record::{start_raw_recording, RawFileRecorder};
    use std::time::SystemTime;

    #[test]
    fn a30_new_recorder_reports_reach_diagnostics_and_the_event_log() {
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default()).with_channel_name("GPS");
        let log = crate::diagnostics::test_support::capture(|| {
            for report in [
                RecorderReport::GapDetail {
                    reason: crate::core::GapReason::WriteFailed,
                    detail: "overflow close failed".to_owned(),
                },
                RecorderReport::GapEndedByRefusal {
                    reason: crate::core::GapReason::OpenFailed,
                    start: None,
                },
                RecorderReport::MissingNotices { total: 17 },
                RecorderReport::AccountingFailed,
            ] {
                p.note_recorder_report(RecordingTap::Raw, report);
            }
        });
        for phrase in [
            "overflow close failed",
            "ended by Begin refusal",
            "incomplete recording evidence",
            "accounting failed",
        ] {
            assert!(log.contains(phrase), "{log}");
            assert!(p.diagnostics().errors().any(|d| d.message.contains(phrase)));
        }
        assert!(p.snapshot().incomplete_recording_evidence);
        assert!(p.stats().incomplete_recording_evidence);
        let snapshot = p.snapshot();
        let summary = crate::runtime::run_summary::ListenerRunSummary::completed(
            crate::runtime::run_summary::RunId::mint(),
            cid,
            "GPS".to_owned(),
            "udp".to_owned(),
            SystemTime::now(),
            SystemTime::now(),
            Duration::ZERO,
            crate::runtime::run_summary::RunEndReason::StopRequested,
            Some(&snapshot),
            true,
        );
        assert!(summary.incomplete_recording_evidence);
        assert!(summary
            .to_report_text()
            .contains("incomplete_recording_evidence=true"));
    }

    #[tokio::test]
    async fn a22_a23_automatic_missing_destination_is_suppressed_until_stop_or_user_retry() {
        for idle in [false, true] {
            let cid = ChannelId::new();
            let mut rules = [byte_rule(
                "begin",
                b"B",
                vec![MatchAction::Record {
                    target: RecordTarget::Both,
                    control: RecordControl::Begin,
                }],
            )];
            if idle {
                rules[0].condition = MatchCondition::Idle { timeout_ms: 0 };
            }
            let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&rules);
            for _ in 0..3 {
                p.ingest(bytes_chunk(cid, b"B"));
                if idle {
                    p.evaluate_idle_rules(Instant::now() + Duration::from_secs(1));
                }
                p.apply_pending_records().await;
            }
            assert_eq!(p.diagnostics().errors().count(), 2);
            assert_eq!(p.raw.automatic_begins_suppressed, 2);
            assert_eq!(p.display.automatic_begins_suppressed, 2);
            p.set_recording(true, None).await;
            p.set_display_recording(true, None).await;
            assert_eq!(p.diagnostics().errors().count(), 4);
            p.stop_recording().await;
            p.stop_display_recording().await;
            p.ingest(bytes_chunk(cid, b"B"));
            if idle {
                p.evaluate_idle_rules(Instant::now() + Duration::from_secs(1));
            }
            p.apply_pending_records().await;
            assert_eq!(p.diagnostics().errors().count(), 6);
        }
    }

    #[tokio::test]
    async fn refused_spans_count_once_per_attempt_without_a_stop_error() {
        let cid = ChannelId::new();
        let raw = temp_path("refused-span-raw");
        let disp = temp_path("refused-span-display");
        for path in [&raw, &disp] {
            tokio::fs::write(path, b"keep").await.unwrap();
        }
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_match_rules(&[
                byte_rule("begin", b"B", begin(RecordTarget::Both)),
                byte_rule(
                    "stop",
                    b"S",
                    vec![MatchAction::Record {
                        target: RecordTarget::Both,
                        control: RecordControl::Stop,
                    }],
                ),
            ])
            .with_recording_settings(RawRecordingSettings {
                overwrite: OverwritePolicy::Refuse,
                ..raw_settings(&raw)
            })
            .with_display_recording_settings(DisplayRecordingSettings {
                destination: disp.clone(),
                channel_name: "guarded".into(),
                overwrite: OverwritePolicy::Refuse,
                file_rotation: FileRotationPolicy::None,
                queue_budget: DEFAULT_QUEUE_BUDGET,
                size_cap: DEFAULT_SIZE_CAP,
                extra: DisplayExtra {
                    renderer: DisplayView::default(),
                    mark_gaps: false,
                },
            });
        for _ in 0..4 {
            p.ingest(bytes_chunk(cid, b"BS"));
            p.apply_pending_records().await;
            p.drain_retiring().await;
        }
        p.finish().await;
        for path in [raw, disp] {
            assert_eq!(tokio::fs::read(&path).await.unwrap(), b"keep");
            tokio::fs::remove_file(path).await.unwrap();
        }
        assert_eq!(p.recording_faults.counts(), [4, 4]);
        assert_eq!(errors_starting(&p, "could not begin"), 2);
        assert!(!p
            .diagnostics()
            .errors()
            .any(|d| d.message.contains("faulted while stopping")));
    }

    #[tokio::test]
    async fn a22_file_refusal_suppresses_raw_and_display_byte_and_idle_begins() {
        for idle in [false, true] {
            let cid = ChannelId::new();
            let raw_path = temp_path("automatic-refusal-raw");
            let display_path = temp_path("automatic-refusal-display");
            tokio::fs::write(&raw_path, b"keep raw").await.unwrap();
            tokio::fs::write(&display_path, b"keep display")
                .await
                .unwrap();
            let mut rules = [byte_rule(
                "begin",
                b"B",
                vec![MatchAction::Record {
                    target: RecordTarget::Both,
                    control: RecordControl::Begin,
                }],
            )];
            if idle {
                rules[0].condition = MatchCondition::Idle { timeout_ms: 0 };
            }
            let mut raw = raw_settings(&raw_path);
            raw.overwrite = OverwritePolicy::Refuse;
            let mut p = pipeline(cid, PipelineCapacities::default())
                .with_match_rules(&rules)
                .with_recording_settings(raw)
                .with_display_recording_settings(DisplayRecordingSettings {
                    destination: display_path.clone(),
                    channel_name: "guarded".to_owned(),
                    overwrite: OverwritePolicy::Refuse,
                    file_rotation: FileRotationPolicy::None,
                    queue_budget: DEFAULT_QUEUE_BUDGET,
                    size_cap: DEFAULT_SIZE_CAP,
                    extra: DisplayExtra {
                        renderer: DisplayView::default(),
                        mark_gaps: false,
                    },
                });
            for attempt in 0..3 {
                p.ingest(bytes_chunk(cid, b"B"));
                if idle {
                    p.evaluate_idle_rules(Instant::now() + Duration::from_secs(1));
                }
                p.apply_pending_records().await;
                if attempt == 0 {
                    settle(&mut p, "both refused begins", |p| {
                        p.raw_recording_state() == Some(RecordingState::Faulted)
                            && p.display_recording_state() == Some(RecordingState::Faulted)
                    })
                    .await;
                }
            }
            assert_eq!(p.raw.automatic_begins_suppressed, 2);
            assert_eq!(p.display.automatic_begins_suppressed, 2);
            assert_eq!(
                p.diagnostics()
                    .errors()
                    .filter(|d| d.message.contains("could not begin"))
                    .count(),
                2
            );
            p.set_recording(true, None).await;
            p.set_display_recording(true, None).await;
            settle(&mut p, "both explicit retries refused", |p| {
                p.raw_recording_state() == Some(RecordingState::Faulted)
                    && p.display_recording_state() == Some(RecordingState::Faulted)
            })
            .await;
            assert_eq!(
                p.diagnostics()
                    .errors()
                    .filter(|d| d.message.contains("could not begin"))
                    .count(),
                4
            );
            p.finish().await;
            assert_eq!(tokio::fs::read(&raw_path).await.unwrap(), b"keep raw");
            assert_eq!(
                tokio::fs::read(&display_path).await.unwrap(),
                b"keep display"
            );
            tokio::fs::remove_file(raw_path).await.unwrap();
            tokio::fs::remove_file(display_path).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a21_old_retirement_does_not_publish_events_for_the_new_generation() {
        let cid = ChannelId::new();
        let path = temp_path("retired-generation");
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let mut p = pipeline(cid, PipelineCapacities::default()).with_event_sender(tx);
        let old = Arc::clone(&p.raw.generation);
        let (release, completed) = tokio::sync::oneshot::channel();
        p.retiring.spawn(async move {
            completed.await.unwrap();
            (
                RecordingTap::Raw,
                Finalized {
                    fault: Some("old close failed".to_owned()),
                    reports: vec![RecorderReport::CouldNotBegin {
                        detail: "old refusal".to_owned(),
                    }],
                    missing_notices: 3,
                    gap_episodes: 4,
                    ..Finalized::default()
                },
                true,
                old,
                0,
            )
        });
        p.set_recording(true, Some(raw_settings(&path))).await;
        settle(&mut p, "new recording", |p| {
            p.raw_recorder
                .as_ref()
                .is_some_and(|r| r.current_file().is_some())
        })
        .await;
        while rx.try_recv().is_ok() {}
        release.send(()).unwrap();
        p.drain_retiring().await;
        assert_eq!(p.raw_recording_state(), Some(RecordingState::Enabled));
        assert!(
            rx.try_recv().is_err(),
            "old recorder events must not mutate the live tap"
        );
        assert!(p.snapshot().incomplete_recording_evidence);
        assert!(p
            .diagnostics()
            .errors()
            .any(|d| d.message.contains("old close failed")));
        assert_eq!(p.recording_faults.counts()[0], 6);
        p.finish().await;
        let _ = tokio::fs::remove_file(path).await;
    }

    fn pipeline(cid: ChannelId, caps: PipelineCapacities) -> ChannelPipeline {
        ChannelPipeline::new(cid, caps, crate::record::physical::test_run())
    }

    fn bytes_chunk(cid: ChannelId, data: &[u8]) -> ReceivedData {
        ReceivedData {
            channel_id: cid,
            payload: data.to_vec(),
            received_at: ChunkTime::now(),
        }
    }

    fn datagram(cid: ChannelId, data: &[u8]) -> ReceivedData {
        ReceivedData {
            channel_id: cid,
            payload: data.to_vec(),
            received_at: ChunkTime::now(),
        }
    }

    #[test]
    fn ingest_records_handoff_delay_and_total_processing_time() {
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default());
        let captured = Instant::now()
            .checked_sub(Duration::from_millis(10))
            .expect("monotonic clock has at least 10 ms of history");

        p.ingest(ReceivedData {
            channel_id: cid,
            payload: vec![0xAB],
            received_at: ChunkTime {
                monotonic: captured,
                wall_clock: std::time::SystemTime::now(),
                wall_clock_source: crate::core::ArrivalTimestampSource::PostRead,
            },
        });

        let stats = p.stats();
        assert_eq!(stats.ingest_delay.sample_count(), 1);
        assert_eq!(stats.ingest_processing.sample_count(), 1);
        assert_eq!(stats.recent_ingest_processing.sample_count(), 1);
        assert_eq!(stats.chunk_shape.chunk_count(), 1);
        assert_eq!(stats.chunk_shape.sizes.max(), Some(1));
        assert_eq!(stats.chunk_shape.inter_read_gaps.sample_count(), 0);
        assert!(
            stats.ingest_delay.max().unwrap() >= Duration::from_millis(10),
            "the measured boundary includes the deliberate pre-ingest delay"
        );
        let snapshot = p.snapshot();
        assert_eq!(snapshot.ingest_delay, stats.ingest_delay);
        assert_eq!(snapshot.ingest_processing, stats.ingest_processing);
        assert_eq!(
            snapshot.recent_ingest_processing,
            stats.recent_ingest_processing
        );
        assert_eq!(snapshot.chunk_shape, stats.chunk_shape);
    }

    #[test]
    fn chunk_shape_uses_transport_capture_times_not_pipeline_queue_time() {
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default());
        let captured = Instant::now()
            .checked_sub(Duration::from_millis(20))
            .expect("monotonic clock has at least 20 ms of history");

        for (offset_ms, payload) in [(0, vec![0; 8]), (7, vec![0; 1_500])] {
            p.ingest(ReceivedData {
                channel_id: cid,
                payload,
                received_at: ChunkTime {
                    monotonic: captured + Duration::from_millis(offset_ms),
                    wall_clock: std::time::SystemTime::now(),
                    wall_clock_source: crate::core::ArrivalTimestampSource::PostRead,
                },
            });
        }

        let stats = p.stats();
        assert_eq!(stats.chunk_shape.chunk_count(), 2);
        assert_eq!(stats.chunk_shape.sizes.max(), Some(1_500));
        assert_eq!(stats.chunk_shape.inter_read_gaps.sample_count(), 1);
        assert_eq!(
            stats.chunk_shape.inter_read_gaps.max(),
            Some(Duration::from_millis(7))
        );
    }

    #[test]
    fn datagram_boundaries_do_not_segment_the_stream() {
        // §15, §18: UDP datagram boundaries are a reception/recording
        // detail only. The stream concatenates datagram payloads verbatim — nothing
        // is inserted between them and nothing is reframed.
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default());
        p.ingest(datagram(cid, b"$GPGGA,1*00\r\n"));
        p.ingest(datagram(cid, b"$GPRMC,2*00\r\n"));
        assert_eq!(&p.stream_tail()[..], &b"$GPGGA,1*00\r\n$GPRMC,2*00\r\n"[..]);
        // Mixed chunk kinds (a serial-style Bytes chunk after datagrams) still
        // append verbatim: one stream, regardless of transport read shape.
        p.ingest(bytes_chunk(cid, b"tail"));
        assert_eq!(
            &p.stream_tail()[..],
            &b"$GPGGA,1*00\r\n$GPRMC,2*00\r\ntail"[..]
        );
    }

    #[test]
    fn stream_tail_is_verbatim_across_chunks_and_byte_capped() {
        let cid = ChannelId::new();
        // Small cap so trimming is observable.
        let caps = PipelineCapacities::new(CapacityRequest {
            stream_display: 8,
            ..CapacityRequest::default()
        })
        .unwrap();
        let mut p = pipeline(cid, caps);
        // Reconstructs the wire across read-chunk boundaries.
        p.ingest(bytes_chunk(cid, b"$ABC"));
        p.ingest(bytes_chunk(cid, b"\r\n"));
        assert_eq!(&p.stream_tail()[..], &b"$ABC\r\n"[..]);
        // Over the cap: keep only the most recent `stream_display` bytes.
        p.ingest(bytes_chunk(cid, b"123456")); // "$ABC\r\n123456" (12) → drop front 4
        assert_eq!(&p.stream_tail()[..], &b"\r\n123456"[..]);
        // A single chunk larger than the cap keeps just its tail.
        p.ingest(bytes_chunk(cid, b"0123456789"));
        assert_eq!(&p.stream_tail()[..], &b"23456789"[..]);
    }

    #[test]
    fn stream_delta_serves_only_new_bytes_since_a_cursor() {
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default());
        p.ingest(bytes_chunk(cid, b"hello"));
        // From the start: the whole window.
        let d0 = p.stream_delta(0);
        assert_eq!(d0.base_offset, 0);
        assert_eq!(&*d0.bytes, &b"hello"[..]);
        assert_eq!(d0.end_offset, 5);

        // From the prior end cursor: only the new bytes (no re-ship of "hello").
        p.ingest(bytes_chunk(cid, b"world"));
        let d1 = p.stream_delta(d0.end_offset);
        assert_eq!(d1.base_offset, 5);
        assert_eq!(&*d1.bytes, &b"world"[..]);
        assert_eq!(d1.end_offset, 10);

        // Caught up: an at-end cursor yields nothing.
        let d2 = p.stream_delta(d1.end_offset);
        assert!(d2.bytes.is_empty());
        assert_eq!(d2.base_offset, 10);
        assert_eq!(d2.end_offset, 10);
    }

    #[test]
    fn stream_delta_resets_when_the_cursor_was_evicted() {
        let cid = ChannelId::new();
        let caps = PipelineCapacities::new(CapacityRequest {
            stream_display: 4,
            ..CapacityRequest::default()
        })
        .unwrap();
        let mut p = pipeline(cid, caps);
        p.ingest(bytes_chunk(cid, b"AB")); // offsets 0..2
        let d0 = p.stream_delta(0); // cursor now 2
        assert_eq!(&*d0.bytes, &b"AB"[..]);

        // Push past the cap so offsets 0..2 are evicted (cap 4): buffer holds 4..8.
        p.ingest(bytes_chunk(cid, b"CDEF")); // "ABCDEF" → keep "CDEF", dropped 2
                                             // A stale cursor (2) is behind the window start (2 dropped → start=2);
                                             // here start==2 so it's still valid. Drop more to force a reset.
        p.ingest(bytes_chunk(cid, b"GH")); // "CDEFGH" → keep "EFGH", dropped total 4

        // Cursor 2 is now behind the window start (4): the delta resets to the
        // window with base_offset > since, signalling the consumer to re-seed.
        let d1 = p.stream_delta(d0.end_offset); // since = 2
        assert_eq!(d1.base_offset, 4, "cursor was evicted; base jumps forward");
        assert_eq!(&*d1.bytes, &b"EFGH"[..]);
        assert_eq!(d1.end_offset, 8);
    }

    #[test]
    fn paused_view_freezes_the_stream_tail() {
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default());
        let view = p.display_pause();
        p.ingest(bytes_chunk(cid, b"AB"));
        assert_eq!(&p.stream_tail()[..], &b"AB"[..]);
        // Pause: the displayed stream freezes (§50), but reception still counts
        // the bytes — the liveness counter keeps moving.
        view.pause();
        p.ingest(bytes_chunk(cid, b"CD"));
        assert_eq!(&p.stream_tail()[..], &b"AB"[..]);
        assert_eq!(p.snapshot().activity.total_bytes, 4);
        // Resume: the stream continues from live data (no backfill of the gap).
        view.resume();
        p.ingest(bytes_chunk(cid, b"EF"));
        assert_eq!(&p.stream_tail()[..], &b"ABEF"[..]);
    }

    #[test]
    fn default_capacities_bound_the_diagnostics_log() {
        // §88/§124: with no configured limits, the default caps still bound each
        // severity — a recurring warning can't grow the log (and the 5 Hz snapshot
        // clone) unbounded over a weeks-long run.
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default());
        for i in 0..(DIAGNOSTIC_RETENTION + 50) {
            p.diagnostics.record(Diagnostic::warning(format!("w{i}")));
        }
        assert_eq!(p.diagnostics().warnings().count(), DIAGNOSTIC_RETENTION);
    }

    #[test]
    fn repeated_polls_of_an_unchanged_log_reuse_one_shared_snapshot() {
        // §124: the selected channel is polled several times a second for the life
        // of a run, while the log itself changes rarely. An unchanged log must cost
        // a pointer clone, not a deep copy of every retained entry.
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default());
        p.diagnostics.record(Diagnostic::warning("first"));

        let first = p.snapshot().diagnostics;
        let second = p.snapshot().diagnostics;
        assert!(
            Arc::ptr_eq(&first, &second),
            "an unchanged log must not be rebuilt"
        );

        // A new diagnostic invalidates the cache, and the rebuilt snapshot carries
        // it — the reuse must never serve a stale log.
        p.diagnostics.record(Diagnostic::error("second"));
        let third = p.snapshot().diagnostics;
        assert!(!Arc::ptr_eq(&second, &third), "a changed log is rebuilt");
        assert_eq!(third.warnings.len(), 1);
        assert_eq!(third.errors.len(), 1);
        // The previously handed-out snapshot is unaffected by the rebuild.
        assert_eq!(first.errors.len(), 0);
    }

    #[test]
    fn evicting_a_diagnostic_still_counts_as_a_change() {
        // The retained count is unchanged when a push evicts the oldest entry, so
        // the revision — not the length — is what the cache keys on.
        let cid = ChannelId::new();
        let caps = PipelineCapacities::new(CapacityRequest {
            warning_retention: 1,
            ..CapacityRequest::default()
        })
        .unwrap();
        let mut p = pipeline(cid, caps);
        p.diagnostics.record(Diagnostic::warning("oldest"));
        let before = p.snapshot().diagnostics;

        p.diagnostics.record(Diagnostic::warning("newest"));
        let after = p.snapshot().diagnostics;

        assert!(!Arc::ptr_eq(&before, &after), "eviction is a change");
        assert_eq!(after.warnings.len(), 1);
        assert!(after.warnings[0].message.contains("newest"));
    }

    #[test]
    fn diagnostic_warning_retention_limit_is_applied() {
        // §88: the per-type diagnostic limit bounds retained warnings.
        let cid = ChannelId::new();
        let caps = PipelineCapacities::new(CapacityRequest {
            warning_retention: 2,
            ..CapacityRequest::default()
        })
        .unwrap();
        let mut p = pipeline(cid, caps);
        // Four warnings recorded, capped at two retained.
        for i in 0..4 {
            p.diagnostics.record(Diagnostic::warning(format!("w{i}")));
        }
        assert_eq!(p.diagnostics().warnings().count(), 2);
    }

    fn temp_path(tag: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "listener-pipeline-{tag}-{}-{}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        p
    }

    #[tokio::test]
    async fn raw_recording_captures_received_bytes() {
        // §53: the raw tap records every received chunk byte-exact, in order.
        let cid = ChannelId::new();
        let path = temp_path("raw");
        let recorder = RawFileRecorder::create(&path, OverwritePolicy::Refuse, false)
            .await
            .unwrap();
        let recording = start_raw_recording(recorder, DEFAULT_QUEUE_BUDGET);
        let mut p = pipeline(cid, PipelineCapacities::default()).with_raw_recorder(recording);

        p.ingest(bytes_chunk(cid, b"$GPGLL,1*00\r\n"));
        p.ingest(datagram(cid, b"$GPGLL,2*00\r\n"));
        p.finish().await;

        let written = tokio::fs::read(&path).await.unwrap();
        assert_eq!(written, b"$GPGLL,1*00\r\n$GPGLL,2*00\r\n");
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn display_recording_captures_rendered_output() {
        // §54: the display recorder writes each chunk's *rendered* output.
        use crate::record::{start_display_recording, DisplayFileRecorder};
        let cid = ChannelId::new();
        let path = temp_path("disp");
        let recorder = DisplayFileRecorder::create(&path, OverwritePolicy::Refuse)
            .await
            .unwrap();
        let recording = start_display_recording(recorder, DEFAULT_QUEUE_BUDGET);
        let mut p = pipeline(cid, PipelineCapacities::default());
        p.set_display_recorder(DisplayView::default(), recording);

        p.ingest(bytes_chunk(cid, b"hello"));
        p.finish().await;

        let written = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(written.contains("hello"));
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn disp_is_the_exact_rendered_stream_across_read_boundaries() {
        // ADR-018: the .disp concatenation carries no read-boundary artifacts —
        // no injected newlines between reads, and a UTF-8
        // character split across two reads decodes as itself.
        use crate::record::{start_display_recording, DisplayFileRecorder};
        let cid = ChannelId::new();
        let path = temp_path("exact-disp");
        let disp = DisplayFileRecorder::create(&path, OverwritePolicy::Refuse)
            .await
            .unwrap();
        let mut p = pipeline(cid, PipelineCapacities::default());
        p.set_display_recorder(
            DisplayView {
                mode: crate::display::DisplayMode::Rendered,
                ..DisplayView::default()
            },
            start_display_recording(disp, DEFAULT_QUEUE_BUDGET),
        );

        // One sentence split arbitrarily across three reads, with the é split
        // mid-character between chunks 2 and 3.
        let full = "temp 21°C\r\nnése\r\n";
        let bytes = full.as_bytes();
        p.ingest(bytes_chunk(cid, &bytes[..4]));
        p.ingest(bytes_chunk(cid, &bytes[4..13])); // ends inside the é of "nése"
        p.ingest(bytes_chunk(cid, &bytes[13..]));
        p.finish().await;

        // Rendered mode: CRLF collapses to \n; otherwise the text is exactly the
        // data — line structure from the data, not from the reads.
        let written = tokio::fs::read_to_string(&path).await.unwrap();
        assert_eq!(written, "temp 21°C\nnése\n");
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn display_recording_continues_while_the_view_is_paused() {
        // §58: pausing presentation never pauses recording.
        use crate::record::{start_display_recording, DisplayFileRecorder};
        let cid = ChannelId::new();
        let path = temp_path("disp-paused");
        let recorder = DisplayFileRecorder::create(&path, OverwritePolicy::Refuse)
            .await
            .unwrap();
        let recording = start_display_recording(recorder, DEFAULT_QUEUE_BUDGET);
        let mut p = pipeline(cid, PipelineCapacities::default());
        p.set_display_recorder(DisplayView::default(), recording);
        let view = p.display_pause();

        view.pause();
        p.ingest(bytes_chunk(cid, b"while-paused"));
        p.finish().await;

        // The paused view's scrollback stayed empty, but the recording captured it.
        assert!(p.stream_tail().is_empty());
        let written = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(written.contains("while-paused"));
        let _ = tokio::fs::remove_file(&path).await;
    }

    /// Poll the recorders until `done` holds: a recorder opens files and meets
    /// faults in its own task, so its state settles a moment after the call
    /// that began it.
    async fn settle(p: &mut ChannelPipeline, what: &str, done: impl Fn(&ChannelPipeline) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            p.poll_recorders();
            if done(p) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn a_recording_overflow_gaps_emits_an_event_and_reception_continues() {
        // §56.1: a recorder that cannot keep up gaps; reception continues.
        use crate::record::RawRecorder;
        struct StallingRecorder(tokio::sync::oneshot::Receiver<()>);
        #[async_trait::async_trait]
        impl RawRecorder for StallingRecorder {
            async fn write_chunk(
                &mut self,
                _chunk: &ReceivedData,
            ) -> Result<(), crate::core::RecordError> {
                // Park forever: the queue backs up and overflows.
                let _ = (&mut self.0).await;
                Ok(())
            }
            async fn flush(&mut self) -> Result<(), crate::core::RecordError> {
                Ok(())
            }
            async fn finalize(&mut self) -> Result<(), crate::core::RecordError> {
                Ok(())
            }
        }

        let cid = ChannelId::new();
        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        // Room for two one-byte chunks.
        let budget = 2 * (1 + crate::record::controller::PER_ITEM_OVERHEAD);
        let recording = start_raw_recording(StallingRecorder(hold_rx), budget);
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_raw_recorder(recording)
            .with_event_sender(event_tx);

        // Flood: the queue fills while the writer is parked; the recording
        // gaps at once, reception continues, and the stream keeps accumulating.
        for _ in 0..8 {
            p.ingest(bytes_chunk(cid, b"x"));
            tokio::task::yield_now().await;
        }
        assert_eq!(
            p.raw_recording_state(),
            Some(RecordingState::Gap(crate::core::GapReason::QueueOverflow))
        );
        assert_eq!(p.snapshot().activity.total_bytes, 8);
        assert!(
            p.diagnostics()
                .errors()
                .any(|e| e.message.contains("Raw recording gap")),
            "the gap is in the diagnostics"
        );
        let mut saw_fault = false;
        while let Ok(ev) = event_rx.try_recv() {
            if matches!(ev, RuntimeEvent::RecordingFaulted(id, RecordingTap::Raw) if id == cid) {
                saw_fault = true;
            }
        }
        assert!(saw_fault);

        // Stopped in the gap: the recording was not recording at the stop
        // (ADR-107). The writer is let go so the stop can finish.
        drop(hold_tx);
        p.finish().await;
        assert_eq!(p.recording_faults.down_at_stop(), [true, false]);
    }

    #[tokio::test]
    async fn a_recording_is_down_at_the_stop_only_when_it_was_not_recording() {
        // ADR-107: a recording that never began is down at the stop; one that
        // was writing is not, and a later run that records clears an earlier
        // run's down.
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default());
        p.set_recording(true, None).await;
        assert_eq!(p.raw_recording_state(), Some(RecordingState::Faulted));
        p.finish().await;
        assert_eq!(p.recording_faults.down_at_stop(), [true, false]);

        let tally = p.recording_faults.clone();
        let path = temp_path("down-at-stop");
        let mut p = pipeline(cid, PipelineCapacities::default()).with_recording_fault_tally(tally);
        p.set_recording(true, Some(raw_settings(&path))).await;
        p.ingest(bytes_chunk(cid, b"abc"));
        settle(&mut p, "the write", |p| {
            raw_status(p).is_some_and(|s| s.bytes_written == 3)
        })
        .await;
        p.finish().await;
        assert_eq!(p.recording_faults.down_at_stop(), [false, false]);
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn p1_idle_obeys_queued_arrival_time() {
        for (gap, expected) in [(499, 0), (500, 1), (501, 1)] {
            let cid = ChannelId::new();
            let mut p =
                pipeline(cid, PipelineCapacities::default()).with_match_rules(&[MatchRule {
                    name: "quiet".into(),
                    condition: MatchCondition::Idle { timeout_ms: 500 },
                    actions: vec![],
                    enabled: true,
                }]);
            let start = Instant::now() - Duration::from_millis(550);
            p.created_at = start;
            let mut first = bytes_chunk(cid, b"A");
            first.received_at.monotonic = start;
            p.ingest(first);
            let mut next = bytes_chunk(cid, b"B");
            next.received_at.monotonic = start + Duration::from_millis(gap);
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            tx.send(next).await.unwrap();
            drop(tx);
            let (_, req) = tokio::sync::mpsc::channel(1);
            let (_, notice) = tokio::sync::mpsc::channel(1);
            let mut p = run_channel(rx, req, notice, p, CancellationToken::new()).await;
            assert_eq!(p.snapshot().matches.len(), expected, "gap {gap}");
        }
    }

    #[tokio::test]
    async fn run_channel_drains_then_stops_when_sender_drops() {
        let cid = ChannelId::new();
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let (req_tx, req_rx) = tokio::sync::mpsc::channel(1);
        let (notice_tx, notice_rx) = tokio::sync::mpsc::channel(1);
        let p = pipeline(cid, PipelineCapacities::default());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_channel(rx, req_rx, notice_rx, p, cancel));

        tx.send(bytes_chunk(cid, b"abc")).await.unwrap();
        // The transport ends: BOTH its senders go (as in production: the
        // transport and its fault monitor drop them after it ends). The loop
        // deliberately outlives the ingest close alone, so a fault-cause
        // notice can never be outrun.
        drop(tx);
        drop(notice_tx);
        // The pipeline drains and finishes, then still answers status, so a
        // fault's cause stays readable until the Channel is stopped.
        let ask = || async {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            req_tx
                .send(PipelineRequest::Snapshot(reply_tx))
                .await
                .unwrap();
            reply_rx.await.expect("the pipeline answers")
        };
        while ask().await.activity.total_bytes < 3 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!task.is_finished(), "it waits for its requesters to go");
        assert_eq!(
            ask().await.activity.total_bytes,
            3,
            "answered after the end"
        );
        // A stop closes the request queue, and that ends it.
        drop(req_tx);
        let p = task.await.unwrap();
        assert_eq!(&p.stream_tail()[..], &b"abc"[..]);
    }

    #[tokio::test]
    async fn run_channel_stops_on_cancellation_with_live_sender() {
        let cid = ChannelId::new();
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let (_req_tx, req_rx) = tokio::sync::mpsc::channel(1);
        let (_notice_tx, notice_rx) = tokio::sync::mpsc::channel(1);
        let p = pipeline(cid, PipelineCapacities::default());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_channel(rx, req_rx, notice_rx, p, cancel.clone()));

        cancel.cancel();
        let _p = task.await.unwrap();
        drop(tx); // sender stayed alive the whole time
    }

    #[tokio::test]
    async fn run_channel_serves_snapshots_while_running() {
        let cid = ChannelId::new();
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let (req_tx, req_rx) = tokio::sync::mpsc::channel(4);
        let (_notice_tx, notice_rx) = tokio::sync::mpsc::channel(1);
        let p = pipeline(cid, PipelineCapacities::default());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_channel(rx, req_rx, notice_rx, p, cancel.clone()));

        tx.send(bytes_chunk(cid, b"live")).await.unwrap();
        // Snapshot reports the channel and the stream end offset (cursor target);
        // the bytes themselves come via the incremental StreamDelta request.
        let snapshot = loop {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            req_tx
                .send(PipelineRequest::Snapshot(reply_tx))
                .await
                .unwrap();
            let s = reply_rx.await.unwrap();
            if s.stream_end_offset > 0 {
                break s;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(snapshot.channel_id, cid);
        assert_eq!(snapshot.stream_end_offset, 4);

        // Fetch the new bytes from offset 0 via the incremental path.
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        req_tx
            .send(PipelineRequest::StreamDelta {
                since: 0,
                reply: reply_tx,
            })
            .await
            .unwrap();
        let delta = reply_rx.await.unwrap();
        assert_eq!(delta.base_offset, 0);
        assert_eq!(&*delta.bytes, &b"live"[..]);
        assert_eq!(delta.end_offset, 4);

        cancel.cancel();
        let _ = task.await.unwrap();
    }

    #[tokio::test]
    async fn run_channel_serves_cheap_stats_while_running() {
        let cid = ChannelId::new();
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let (req_tx, req_rx) = tokio::sync::mpsc::channel(4);
        let (_notice_tx, notice_rx) = tokio::sync::mpsc::channel(1);
        let p = pipeline(cid, PipelineCapacities::default());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_channel(rx, req_rx, notice_rx, p, cancel.clone()));

        tx.send(bytes_chunk(cid, b"12345")).await.unwrap();
        let stats = loop {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            req_tx.send(PipelineRequest::Stats(reply_tx)).await.unwrap();
            let s = reply_rx.await.unwrap();
            if s.activity.total_bytes > 0 {
                break s;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(stats.activity.total_bytes, 5);

        cancel.cancel();
        let _ = task.await.unwrap();
    }

    #[tokio::test]
    async fn run_channel_records_a_transport_notice_as_a_diagnostic() {
        let cid = ChannelId::new();
        let (_tx, rx) = tokio::sync::mpsc::channel(8);
        let (req_tx, req_rx) = tokio::sync::mpsc::channel(4);
        let (notice_tx, notice_rx) = tokio::sync::mpsc::channel(4);
        let p = pipeline(cid, PipelineCapacities::default());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_channel(rx, req_rx, notice_rx, p, cancel.clone()));

        notice_tx
            .send(TransportNotice::ReceptionStalled {
                channel_id: cid,
                stalled_for: Duration::from_millis(750),
            })
            .await
            .unwrap();
        let snapshot = loop {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            req_tx
                .send(PipelineRequest::Snapshot(reply_tx))
                .await
                .unwrap();
            let s = reply_rx.await.unwrap();
            if !s.diagnostics.warnings.is_empty() {
                break s;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(
            snapshot.diagnostics.warnings[0].message,
            "reception stalled over 250 ms: listener is not keeping up; serial bytes may be lost"
        );

        cancel.cancel();
        let _ = task.await.unwrap();
    }

    #[test]
    fn a_resumed_notice_records_the_full_stall_length_and_emits_the_event() {
        let cid = ChannelId::new();
        let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(4);
        let mut p = pipeline(cid, PipelineCapacities::default()).with_event_sender(events_tx);

        for (stalled_for, text) in [
            (
                Duration::from_millis(1840),
                "reception resumed after a 1.84 s stall; serial bytes may have been lost",
            ),
            (
                Duration::from_secs(75),
                "reception resumed after a 75.0 s stall; serial bytes may have been lost",
            ),
        ] {
            p.record_notice(TransportNotice::ReceptionResumed {
                channel_id: cid,
                stalled_for,
            });
            assert!(p
                .snapshot()
                .diagnostics
                .warnings
                .iter()
                .any(|diagnostic| diagnostic.message == text));
            assert_eq!(
                events_rx.try_recv(),
                Ok(RuntimeEvent::ReceptionResumed(cid, stalled_for))
            );
        }
    }

    #[test]
    fn saturated_event_queue_omits_stall_event_but_keeps_diagnostic_and_metrics() {
        let cid = ChannelId::new();
        let stall_state = SerialStallState::default();
        let started = Instant::now();
        assert!(stall_state.begin_at(started));
        assert!(stall_state.finish_at(started + Duration::from_millis(25)));

        let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(1);
        events_tx
            .try_send(RuntimeEvent::WarningRaised(cid))
            .unwrap();
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_serial_stall_state(stall_state)
            .with_event_sender(events_tx);
        let before = p.stats().transport_health.serial_stalls;

        p.record_notice(TransportNotice::ReceptionStalled {
            channel_id: cid,
            stalled_for: Duration::from_millis(750),
        });

        assert!(p
            .snapshot()
            .diagnostics
            .warnings
            .iter()
            .any(|diagnostic| diagnostic
                .message
                .starts_with("reception stalled over 250 ms")));
        assert_eq!(
            events_rx.try_recv(),
            Ok(RuntimeEvent::WarningRaised(cid)),
            "the pre-existing event should remain the only queued event"
        );
        assert!(
            events_rx.try_recv().is_err(),
            "the advisory stall event must drop rather than block on saturation"
        );
        assert_eq!(
            p.stats().transport_health.serial_stalls,
            before,
            "advisory event loss must not alter authoritative stall metrics"
        );
    }

    #[test]
    fn transport_health_distinguishes_active_serial_stalls_and_udp_support() {
        let cid = ChannelId::new();
        let stall_state = SerialStallState::default();
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_serial_stall_state(stall_state.clone());
        assert_eq!(
            p.snapshot().transport_health.serial_stalls,
            Some(SerialStallSummary::default())
        );

        let started = Instant::now();
        assert!(stall_state.begin_at(started));
        let active = p.snapshot().transport_health.serial_stalls.unwrap();
        assert!(active.active_for.is_some());
        assert_eq!(active.episodes, 0);
        assert_eq!(active.total, Duration::ZERO);

        assert!(stall_state.finish_at(started + Duration::from_millis(800)));
        let completed = p.snapshot().transport_health.serial_stalls.unwrap();
        assert_eq!(completed.active_for, None);
        assert_eq!(completed.episodes, 1);
        assert_eq!(completed.total, Duration::from_millis(800));

        p.record_notice(TransportNotice::UdpKernelDrops {
            channel_id: cid,
            dropped: None,
        });
        assert_eq!(
            p.stats().transport_health.udp_kernel_drops,
            CounterAvailability::Unsupported
        );
        p.record_notice(TransportNotice::UdpKernelDrops {
            channel_id: cid,
            dropped: Some(3),
        });
        assert_eq!(
            p.stats().transport_health.udp_kernel_drops,
            CounterAvailability::Available(3)
        );
    }

    /// Raw settings recording to `path`.
    fn raw_settings(path: &std::path::Path) -> RawRecordingSettings {
        RawRecordingSettings {
            destination: path.to_path_buf(),
            channel_name: "guarded".to_string(),
            overwrite: OverwritePolicy::Overwrite,
            extra: RawExtra { timestamps: false },
            file_rotation: FileRotationPolicy::None,
            queue_budget: DEFAULT_QUEUE_BUDGET,
            size_cap: DEFAULT_SIZE_CAP,
        }
    }

    fn raw_status(p: &ChannelPipeline) -> Option<RecordingStatus> {
        p.stats().raw_recording_status
    }

    /// Run disk checks until `done` holds: each check runs on the blocking pool
    /// and lands on a later pass, as it does in `run_channel`.
    async fn settle_disks(
        p: &mut ChannelPipeline,
        what: &str,
        done: impl Fn(&ChannelPipeline) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            p.check_recording_disks();
            p.reap_disk_checks().await;
            p.poll_recorders();
            if done(p) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn a_begin_does_not_wait_forever_for_a_stuck_stop() {
        // §100: a stop stuck on a drive that stopped answering must not hold
        // up the receive loop when recording is begun again.
        use crate::record::RawRecorder;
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
                Ok(())
            }
        }
        let cid = ChannelId::new();
        let path = temp_path("after-stuck");
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_raw_recorder(start_raw_recording(StuckRecorder, DEFAULT_QUEUE_BUDGET));
        p.ingest(bytes_chunk(cid, b"data")); // its write never returns
        p.set_recording(false, None).await; // so its detached stop never lands

        let started = Instant::now();
        p.set_recording(true, Some(raw_settings(&path))).await;
        assert!(
            started.elapsed() < RETIRE_WAIT + Duration::from_secs(2),
            "the begin waited {:?}",
            started.elapsed()
        );
        assert_eq!(p.raw_recording_state(), Some(RecordingState::Enabled));
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn a_redundant_begin_does_not_wait_on_a_stuck_retirement() {
        // A `Record Begin` rule can fire on every match. With the recorder
        // already on, each Begin is a no-op and must not cost RETIRE_WAIT
        // on the task that also reads ingest.
        let cid = ChannelId::new();
        let path = temp_path("redundant-begin");
        let mut p = pipeline(cid, PipelineCapacities::default());
        p.set_recording(true, Some(raw_settings(&path))).await;
        assert_eq!(p.raw_recording_state(), Some(RecordingState::Enabled));
        // A detached stop that never lands.
        p.retiring.spawn(std::future::pending());

        let started = Instant::now();
        for _ in 0..3 {
            p.set_recording(true, None).await;
        }
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "three redundant begins took {:?}",
            started.elapsed()
        );
        assert_eq!(p.raw_recording_state(), Some(RecordingState::Enabled));
        p.retiring.abort_all();
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn a_redundant_display_begin_does_not_wait_on_a_stuck_retirement() {
        let cid = ChannelId::new();
        let path = temp_path("redundant-display-begin");
        let mut p = pipeline(cid, PipelineCapacities::default());
        let settings = DisplayRecordingSettings {
            destination: path.clone(),
            channel_name: "redundant".to_string(),
            overwrite: OverwritePolicy::Overwrite,
            extra: DisplayExtra {
                renderer: DisplayView::default(),
                mark_gaps: false,
            },
            file_rotation: FileRotationPolicy::None,
            queue_budget: DEFAULT_QUEUE_BUDGET,
            size_cap: DEFAULT_SIZE_CAP,
        };
        p.set_display_recording(true, Some(settings)).await;
        assert_eq!(p.display_recording_state(), Some(RecordingState::Enabled));
        p.retiring.spawn(std::future::pending());

        let started = Instant::now();
        for _ in 0..3 {
            p.set_display_recording(true, None).await;
        }
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "three redundant begins took {:?}",
            started.elapsed()
        );
        p.retiring.abort_all();
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[test]
    fn a_repaired_index_is_reported_naming_the_channel_and_the_file() {
        // §57: what reopening an index repaired reaches the diagnostics and,
        // through them, the event log.
        let mut p =
            pipeline(ChannelId::new(), PipelineCapacities::default()).with_channel_name("GPS");
        p.note_recorder_report(
            RecordingTap::Raw,
            RecorderReport::IndexRepaired {
                path: Some(PathBuf::from("GPS_2026-09-30_08.raw")),
                detail: "5 bytes at the end have no timestamp".to_owned(),
            },
        );
        let warning = &p.diagnostics().warnings().last().unwrap().message;
        assert!(
            warning.contains("channel GPS")
                && warning.contains("GPS_2026-09-30_08.raw")
                && warning.contains("5 bytes at the end have no timestamp"),
            "{warning}"
        );
    }

    /// ADR-051: the soak verifier finds gaps by these phrases in the event
    /// log, so they are fixed here. Changing one means changing
    /// `wiredata-soak` with it.
    #[test]
    fn the_gap_lines_the_soak_verifier_reads_keep_their_wording() {
        let mut p =
            pipeline(ChannelId::new(), PipelineCapacities::default()).with_channel_name("ch00");
        p.note_recorder_report(
            RecordingTap::Raw,
            RecorderReport::SegmentOpened {
                path: Some(PathBuf::from("rec/ch00_2026-10-01_08_2.raw")),
                kind: OpenKind::Recovery,
            },
        );
        p.note_recorder_report(
            RecordingTap::Raw,
            RecorderReport::GapEndedByStop {
                reason: crate::core::GapReason::WriteFailed,
                start: None,
            },
        );
        let messages: Vec<&str> = p
            .diagnostics()
            .events()
            .map(|d| d.message.as_str())
            .collect();
        assert!(
            messages.iter().any(|m| {
                m.starts_with(
                "Raw recording on channel ch00 resumed in a new file → rec/ch00_2026-10-01_08_2.raw"
            )
            }),
            "{messages:#?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.starts_with("Raw recording on channel ch00 stopped during a gap")),
            "{messages:#?}"
        );
    }

    #[tokio::test]
    async fn a_failed_disk_check_is_reported_once_naming_the_channel() {
        // §56.2: a failed free-space check is itself reported, naming the Channel.
        let cid = ChannelId::new();
        let path = temp_path("guard-failing");
        let mut p = pipeline(cid, PipelineCapacities::default()).with_channel_name("GPS");
        p.set_recording(true, Some(raw_settings(&path))).await;

        for _ in 0..2 {
            p.apply_disk_check(RecordingTap::Raw, Err("the device is not ready".to_owned()));
        }
        let failures: Vec<_> = p
            .diagnostics()
            .warnings()
            .filter(|d| d.message.contains("could not check free disk space"))
            .collect();
        assert_eq!(failures.len(), 1, "one report per failing episode");
        assert!(
            failures[0].message.contains("channel GPS")
                && failures[0].message.contains("the device is not ready"),
            "{}",
            failures[0].message
        );
        assert_eq!(raw_status(&p).unwrap().free_space, None);

        p.apply_disk_check(
            RecordingTap::Raw,
            Ok(DiskFound {
                free: 5,
                files: 3,
                others: None,
            }),
        );
        assert!(p
            .diagnostics()
            .events()
            .any(|d| d.message.contains("can be checked again")));
        let status = raw_status(&p).unwrap();
        assert_eq!((status.free_space, status.total_size), (Some(5), Some(3)));
        p.finish().await;
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn the_size_follows_the_current_segment_without_rescanning_the_folder() {
        // §56.2: the folder is scanned when a segment becomes current; later
        // checks add the current segment's own size. A file that appears
        // between checks is not seen until the next segment opens.
        let cid = ChannelId::new();
        let path = temp_path("size-scan");
        let mut p = pipeline(cid, PipelineCapacities::default());
        p.set_recording(true, Some(raw_settings(&path))).await;
        p.ingest(bytes_chunk(cid, b"abc"));
        settle(&mut p, "the first write", |p| {
            raw_status(p).is_some_and(|s| s.bytes_written == 3)
        })
        .await;
        settle_disks(&mut p, "the first size", |p| {
            raw_status(p).is_some_and(|s| s.total_size == Some(3))
        })
        .await;

        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let stranger = path.with_file_name(format!("{stem}_2.tmp"));
        std::fs::write(&stranger, [b'x'; 100]).unwrap();
        p.ingest(bytes_chunk(cid, b"de"));
        settle(&mut p, "the second write", |p| {
            raw_status(p).is_some_and(|s| s.bytes_written == 5)
        })
        .await;
        settle_disks(&mut p, "the grown size", |p| {
            raw_status(p).is_some_and(|s| s.total_size == Some(5))
        })
        .await;
        p.finish().await;
        let _ = std::fs::remove_file(&stranger);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn status_shows_the_current_file_its_length_and_the_disk_facts() {
        // §56.2: status shows the current file, bytes written, the recording's
        // total size, free space and, when it rotates, the next rotation.
        let cid = ChannelId::new();
        let path = temp_path("status");
        let mut p = pipeline(cid, PipelineCapacities::default());
        p.set_recording(true, Some(raw_settings(&path))).await;
        p.ingest(bytes_chunk(cid, b"abc"));
        settle(&mut p, "the first write", |p| {
            raw_status(p).is_some_and(|s| s.bytes_written == 3)
        })
        .await;
        let status = raw_status(&p).unwrap();
        assert_eq!(status.current_file.as_deref(), Some(path.as_path()));
        assert_eq!(status.next_rotation, None, "a single file does not rotate");
        assert!(!status.has_lasting_fault());

        settle_disks(&mut p, "the disk facts", |p| {
            raw_status(p).is_some_and(|s| s.free_space.is_some())
        })
        .await;
        assert!(raw_status(&p).unwrap().total_size.is_some());
        p.finish().await;
        assert!(
            p.stats().raw_recording_status.is_none(),
            "nothing is recording"
        );
        let _ = tokio::fs::remove_file(&path).await;

        let dir = temp_path("status-rotating");
        let mut p = pipeline(cid, PipelineCapacities::default());
        let rotating = RawRecordingSettings {
            file_rotation: FileRotationPolicy::Hourly,
            ..raw_settings(&dir)
        };
        p.set_recording(true, Some(rotating)).await;
        let next = raw_status(&p)
            .unwrap()
            .next_rotation
            .expect("an hourly recording rotates");
        assert!(next > std::time::SystemTime::now());
        p.finish().await;
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    // --- Find & Triggers (§50.2, §165) ---

    fn byte_rule(name: &str, pattern: &[u8], actions: Vec<MatchAction>) -> MatchRule {
        MatchRule {
            name: name.to_string(),
            condition: MatchCondition::BytePattern {
                pattern: pattern.to_vec(),
            },
            actions,
            enabled: true,
        }
    }

    #[test]
    fn notify_rule_records_a_diagnostic_logs_the_firing_and_emits_an_event() {
        let cid = ChannelId::new();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_match_rules(&[byte_rule(
                "gga",
                b"GGA",
                vec![MatchAction::Notify {
                    severity: crate::diagnostics::DiagnosticSeverity::Warning,
                }],
            )])
            .with_event_sender(event_tx);

        p.ingest(bytes_chunk(cid, b"$GPGLL,...")); // no match (10 bytes, offsets 0..9)
        p.ingest(bytes_chunk(cid, b"$GPGGA,...")); // "GGA" at chunk index 3 → offset 13
        assert_eq!(p.diagnostics().warnings().count(), 1);
        let snapshot = p.snapshot();
        assert_eq!(snapshot.matches.len(), 1);
        // The firing is anchored at the match's exact stream offset (§50.2): chunk 2
        // starts at offset 10 and "GGA" begins 3 bytes into it.
        assert_eq!(snapshot.matches[0].byte_offset, Some(13));
        // A within-chunk match is not a boundary split.
        assert_eq!(snapshot.match_boundary_saves, 0);
        let mut saw_match = false;
        while let Ok(ev) = event_rx.try_recv() {
            if matches!(ev, RuntimeEvent::MatchTriggered(id, _) if id == cid) {
                saw_match = true;
            }
        }
        assert!(saw_match);
    }

    /// A Notify line names the rule that fired, so two Notify rules on one
    /// channel can be told apart. A rule with no name is still a match rule.
    #[test]
    fn a_notify_line_names_its_rule() {
        let cid = ChannelId::new();
        let notify = || {
            vec![MatchAction::Notify {
                severity: crate::diagnostics::DiagnosticSeverity::Warning,
            }]
        };
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_channel_name("GPS")
            .with_match_rules(&[
                byte_rule("fix lost", b"LOST", notify()),
                byte_rule("", b"GGA", notify()),
            ]);

        p.ingest(bytes_chunk(cid, b"LOST,GGA"));

        let lines: Vec<String> = p
            .diagnostics()
            .warnings()
            .map(|w| w.message.clone())
            .collect();
        assert_eq!(
            lines,
            [
                "match rule 'fix lost' fired on channel GPS (stream offset 0)",
                "match rule fired on channel GPS (stream offset 5)",
            ]
        );
    }

    /// ADR-108: a Notify rule that keeps firing writes its first firing at
    /// once, then at most one line per NOTIFY_LOG_EVERY with the firings it did
    /// not write, and the rest at the stop. Every firing is counted. Five
    /// minutes passing is stood in for by moving the last line's time back.
    #[tokio::test]
    async fn a_notify_rule_that_keeps_firing_writes_one_line_then_a_count() {
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_channel_name("GPS")
            .with_match_rules(&[byte_rule(
                "fix",
                b"GGA",
                vec![MatchAction::Notify {
                    severity: crate::diagnostics::DiagnosticSeverity::Warning,
                }],
            )]);
        let lines = |p: &ChannelPipeline| -> Vec<String> {
            p.diagnostics()
                .warnings()
                .map(|w| w.message.clone())
                .collect()
        };

        for _ in 0..3 {
            p.ingest(bytes_chunk(cid, b"GGA"));
        }
        assert_eq!(
            lines(&p),
            ["match rule 'fix' fired on channel GPS (stream offset 0)"]
        );

        let log = p.notify_log.get_mut(&0).expect("the rule has a line");
        log.logged_at = log.logged_at.checked_sub(NOTIFY_LOG_EVERY).unwrap();
        p.ingest(bytes_chunk(cid, b"GGA"));
        p.ingest(bytes_chunk(cid, b"GGA"));
        assert_eq!(
            lines(&p)[1],
            "match rule 'fix' fired on channel GPS (stream offset 9) (still firing: 2 more \
             times since the last line about it)"
        );
        assert_eq!(lines(&p).len(), 2, "the fifth firing is only counted");

        p.finish().await;
        assert_eq!(
            lines(&p)[2],
            "match rule 'fix' fired 1 more time on channel GPS since the last line about it"
        );
        assert_eq!(p.match_firings.counts(), [5]);
    }

    /// ADR-111: datagrams the operating system dropped are said at once the
    /// first time, then at most once per NOTIFY_LOG_EVERY with the count since
    /// the last line, and the rest at the stop; the Channel's tally adds each
    /// run's drops. Five minutes passing is stood in for by moving the last
    /// line's time back.
    #[tokio::test]
    async fn lc11_full_notice_lane_preserves_kernel_tally_across_wrap_and_restart() {
        let cid = ChannelId::new();
        let tally = super::super::channel::KernelDropTally::default();
        for (drops, expected) in [
            (vec![u32::MAX, 4, 4], (1u64 << 32) + 4),
            (vec![3], (1u64 << 32) + 7),
        ] {
            let counter = crate::transport::udp::SocketDrops::default();
            let mut p =
                pipeline(cid, PipelineCapacities::default()).with_kernel_drop_tally(tally.clone());
            p.watch_socket_drops(counter.clone());
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            tx.try_send(TransportNotice::UdpKernelDrops {
                channel_id: cid,
                dropped: Some(0),
            })
            .unwrap();
            let mut previous = 0;
            for value in drops {
                counter.observe(&mut previous, value, Some(&tx), cid);
            }
            let stale = rx.try_recv().unwrap();
            if expected > (1u64 << 32) + 4 {
                p.record_notice(stale);
            }
            assert!(rx.try_recv().is_err());
            p.finish().await;
            assert_eq!(tally.get().dropped, expected);
        }
    }

    #[tokio::test]
    async fn dropped_datagrams_are_said_once_then_counted() {
        let cid = ChannelId::new();
        let tally = super::super::channel::KernelDropTally::default();
        tally.add(10);
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_channel_name("GPS")
            .with_kernel_drop_tally(tally.clone());
        let lines = |p: &ChannelPipeline| -> Vec<String> {
            p.diagnostics()
                .warnings()
                .map(|w| w.message.clone())
                .collect()
        };
        let drops = |p: &mut ChannelPipeline, total| {
            p.record_notice(TransportNotice::UdpKernelDrops {
                channel_id: cid,
                dropped: Some(total),
            });
        };

        drops(&mut p, 0);
        assert!(lines(&p).is_empty(), "a counter at zero says nothing");
        drops(&mut p, 1204);
        drops(&mut p, 1300);
        assert_eq!(
            lines(&p),
            [
                "the operating system dropped at least 1,204 datagrams on channel GPS because its \
              receive buffer was full; Listener never received them"
            ]
        );

        let log = &mut p.kernel_drop_log;
        log.logged_at = log
            .logged_at
            .and_then(|at| at.checked_sub(NOTIFY_LOG_EVERY));
        drops(&mut p, 1400);
        drops(&mut p, 1401);
        assert_eq!(
            lines(&p)[1],
            "the operating system dropped at least 196 more datagrams on channel GPS since the \
             last line about it, because its receive buffer was full"
        );
        assert_eq!(lines(&p).len(), 2, "the next rise is only counted");

        p.finish().await;
        assert_eq!(
            lines(&p)[2],
            "the operating system dropped at least 1 more datagram on channel GPS since the \
             last line about it, because its receive buffer was full"
        );
        assert_eq!(
            tally.get(),
            super::super::channel::KernelDrops {
                dropped: 10 + 1401,
                uncountable: false
            }
        );
    }

    /// ADR-111: a system that cannot count dropped datagrams says so once a
    /// run, as an event, and marks the Channel's tally.
    #[test]
    fn a_system_that_cannot_count_drops_says_so_once() {
        let cid = ChannelId::new();
        let tally = super::super::channel::KernelDropTally::default();
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_channel_name("GPS")
            .with_kernel_drop_tally(tally.clone());
        for _ in 0..2 {
            p.record_notice(TransportNotice::UdpKernelDrops {
                channel_id: cid,
                dropped: None,
            });
        }
        let log = p.diagnostics();
        let said: Vec<_> = log
            .events()
            .chain(log.warnings())
            .chain(log.errors())
            .filter(|d| d.message.contains("cannot count"))
            .map(|d| (d.severity, d.message.clone()))
            .collect();
        assert_eq!(
            said,
            [(
                crate::diagnostics::DiagnosticSeverity::Event,
                "Listener cannot count the datagrams the operating system drops on channel GPS \
                 on this system"
                    .to_owned()
            )]
        );
        assert!(tally.get().uncountable);
        assert_eq!(tally.get().dropped, 0);
    }

    /// ADR-077: where a UDP channel's arrival times come from differs by
    /// platform, so the event log says it once as the channel starts, beside
    /// the recording a reader may open weeks later.
    #[test]
    fn the_event_log_says_where_udp_arrival_times_come_from() {
        use crate::core::ArrivalTimestampStatus;
        let cid = ChannelId::new();
        let said = |status| {
            crate::diagnostics::test_support::capture(|| {
                let mut p = pipeline(cid, PipelineCapacities::default()).with_channel_name("GPS");
                p.record_notice(TransportNotice::UdpArrivalTimestamps {
                    channel_id: cid,
                    status,
                });
            })
        };
        let kernel = said(ArrivalTimestampStatus::KernelSoftware);
        assert!(
            kernel.contains(
                "UDP arrival times on channel GPS come from the Linux kernel, as each \
                 datagram reaches this computer"
            ),
            "{kernel}"
        );
        let post_read = said(ArrivalTimestampStatus::PostRead);
        assert!(
            post_read.contains(
                "UDP arrival times on channel GPS are taken by Listener just after each read"
            ),
            "{post_read}"
        );
        let refused = said(ArrivalTimestampStatus::KernelRequestedUnavailable);
        assert!(refused.contains("WARN"), "{refused}");
        assert!(
            refused.contains(
                "Linux could not turn on kernel arrival times for channel GPS, so Listener \
                 takes them just after each read"
            ),
            "{refused}"
        );
    }

    #[test]
    fn a_transport_fault_reaches_the_event_log_naming_the_channel_and_cause() {
        // §118: an unplugged device during an unattended run must leave a line
        // naming the Channel and the OS error, not only a UUID.
        let cid = ChannelId::new();
        let text = crate::diagnostics::test_support::capture(|| {
            let mut p = pipeline(cid, PipelineCapacities::default()).with_channel_name("GPS");
            p.record_notice(TransportNotice::TransportFaulted {
                channel_id: cid,
                cause: "serial read failed: The device does not recognize the command.".into(),
            });
        });
        assert!(text.contains("ERROR"), "{text}");
        assert!(
            text.contains(
                "transport fault on channel GPS: serial read failed: \
                 The device does not recognize the command."
            ),
            "{text}"
        );
        assert!(text.contains("channel=GPS"), "{text}");
        assert!(text.contains(&cid.to_string()), "{text}");
    }

    /// LR-6: every read cut off at the firing limit is counted where an
    /// operator can see it; the warning names only the first.
    #[test]
    fn every_read_cut_off_at_the_firing_limit_is_counted() {
        let cid = ChannelId::new();
        let rules: Vec<MatchRule> = (0..64)
            .map(|i| byte_rule(&i.to_string(), b"A", Vec::new()))
            .collect();
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&rules);
        for _ in 0..3 {
            p.ingest(bytes_chunk(cid, &[b'A'; 4_096]));
        }
        p.ingest(bytes_chunk(cid, b"A"));
        assert_eq!(p.snapshot().match_limit_hits, 3);
        assert_eq!(p.stats().match_limit_hits, 3);
        let warnings = p
            .diagnostics()
            .warnings()
            .filter(|d| d.message.contains("more than"))
            .count();
        assert_eq!(warnings, 1, "named once a run");
    }

    #[test]
    fn only_the_first_boundary_split_of_a_run_is_noted() {
        // §50.2: every split is counted, but only the first is noted, so a pattern
        // that straddles reads constantly cannot flood the log.
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[byte_rule(
            "gga",
            b"GGA",
            vec![MatchAction::Notify {
                severity: crate::diagnostics::DiagnosticSeverity::Warning,
            }],
        )]);
        for _ in 0..5 {
            p.ingest(bytes_chunk(cid, b"$GPGG"));
            p.ingest(bytes_chunk(cid, b"A,1\r\n"));
        }

        assert_eq!(p.snapshot().match_boundary_saves, 5);
        let notes = p
            .diagnostics()
            .events()
            .filter(|d| d.message.contains("read-chunk boundary"))
            .count();
        assert_eq!(notes, 1);
    }

    #[test]
    fn byte_pattern_spanning_two_chunks_fires_and_is_measured() {
        // §50.2 cross-chunk carry: a pattern split across two received chunks still
        // matches, anchors on its true start offset, and is counted + diagnosed as a
        // boundary save (where / why / how often).
        let cid = ChannelId::new();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_match_rules(&[byte_rule(
                "gga",
                b"GGA",
                vec![MatchAction::Notify {
                    severity: crate::diagnostics::DiagnosticSeverity::Warning,
                }],
            )])
            .with_event_sender(event_tx);

        // "GG" ends chunk 1 (offsets 0..4); "A" begins chunk 2 (offset 5). A per-
        // chunk scan would miss "GGA"; the carry recovers it.
        p.ingest(bytes_chunk(cid, b"$GPGG"));
        assert_eq!(
            p.snapshot().matches.len(),
            0,
            "nothing fires within chunk 1"
        );
        p.ingest(bytes_chunk(cid, b"A,123"));

        let snap = p.snapshot();
        assert_eq!(snap.matches.len(), 1, "the split pattern fires on chunk 2");
        // "GGA" starts at stream offset 3 (inside chunk 1).
        assert_eq!(snap.matches[0].byte_offset, Some(3));
        // How often: exactly one boundary save measured.
        assert_eq!(snap.match_boundary_saves, 1);
        // Where / why: an event diagnostic records the offset and the cause.
        let boundary_note = p
            .diagnostics()
            .events()
            .any(|d| d.message.contains("read-chunk boundary") && d.message.contains("offset 3"));
        assert!(boundary_note, "a where/why diagnostic is recorded");
        // The recovered match still emits a normal MatchTriggered event.
        let mut saw_match = false;
        while let Ok(ev) = event_rx.try_recv() {
            if matches!(ev, RuntimeEvent::MatchTriggered(id, _) if id == cid) {
                saw_match = true;
            }
        }
        assert!(saw_match);
    }

    #[test]
    fn match_view_offset_tracks_the_paused_view_not_the_raw_stream() {
        // §50/§50.2: stream offsets count every received byte, but the view skips
        // bytes that arrive while paused, so the two spaces diverge after a pause.
        // A firing carries both — `byte_offset` (stream space, what diagnostics
        // quote) and `view_offset` (view/scrollback space, where the live viewer
        // splices a Mark timestamp) — so the splice stays aligned.
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[byte_rule(
            "m",
            b"M",
            vec![MatchAction::Notify {
                severity: crate::diagnostics::DiagnosticSeverity::Event,
            }],
        )]);
        let view = p.display_pause();

        // Before any pause the two spaces are identical.
        p.ingest(bytes_chunk(cid, b"aM")); // match at stream offset 1
        let snap = p.snapshot();
        assert_eq!(snap.matches[0].byte_offset, Some(1));
        assert_eq!(snap.matches[0].view_offset, Some(1));

        // Paused: the bytes never enter the view → no view position.
        view.pause();
        p.ingest(bytes_chunk(cid, b"cM")); // match at stream offset 3
        let snap = p.snapshot();
        assert_eq!(snap.matches[1].byte_offset, Some(3));
        assert_eq!(snap.matches[1].view_offset, None);

        // Resumed: stream space is now 2 bytes ahead of view space.
        view.resume();
        p.ingest(bytes_chunk(cid, b"eM")); // stream offset 5; view holds "aMeM" → 3
        let snap = p.snapshot();
        assert_eq!(snap.matches[2].byte_offset, Some(5));
        assert_eq!(snap.matches[2].view_offset, Some(3));
        assert_eq!(
            snap.stream_end_offset, 4,
            "view space excludes the paused bytes"
        );
    }

    #[tokio::test]
    async fn every_occurrence_in_a_chunk_gets_its_own_mark_timestamp() {
        // §50.2: a chunk carrying several occurrences fires the rule per occurrence,
        // so each one gets an inline timestamp in the `.disp` — not just the first.
        use crate::config::{MarkPosition, MarkTimestamp};
        use crate::core::TimestampConfig;
        use crate::record::{start_display_recording, DisplayFileRecorder};
        let cid = ChannelId::new();
        let disp_path = temp_path("multi-mark");
        let disp = DisplayFileRecorder::create(&disp_path, OverwritePolicy::Refuse)
            .await
            .unwrap();
        let mark = MatchAction::Mark {
            timestamp: Some(MarkTimestamp {
                position: MarkPosition::Before,
                style: Default::default(),
                format: TimestampConfig::default(), // HH:MM:SS
                separator: String::new(),
            }),
        };
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[byte_rule(
            "dollar",
            b"$",
            vec![mark],
        )]);
        p.set_display_recorder(
            DisplayView::default(),
            start_display_recording(disp, DEFAULT_QUEUE_BUDGET),
        );

        p.ingest(bytes_chunk(cid, b"$GPGGA,1 $GPRMC,2"));
        let snap = p.snapshot();
        p.finish().await;

        assert_eq!(snap.matches.len(), 2, "both occurrences fired");
        assert!(snap.matches.iter().all(|m| m.marks.len() == 1));
        // Two HH:MM:SS splices → four ':' (the data itself has none).
        let disp_written = tokio::fs::read_to_string(&disp_path).await.unwrap();
        assert_eq!(
            disp_written.matches(':').count(),
            4,
            "each occurrence carries its own inline timestamp: {disp_written:?}"
        );
        let _ = tokio::fs::remove_file(&disp_path).await;
    }

    #[tokio::test]
    async fn mark_separator_trails_the_timestamp_in_disp_and_snapshot() {
        // §50.2: the optional separator is appended to the formatted timestamp —
        // `[ts][sep]match…` for Before — in both the .disp and the snapshot's
        // MarkRender (so the live view shows the same text).
        use crate::config::{MarkPosition, MarkTimestamp};
        use crate::core::TimestampConfig;
        use crate::record::{start_display_recording, DisplayFileRecorder};
        let cid = ChannelId::new();
        let disp_path = temp_path("sep-mark");
        let disp = DisplayFileRecorder::create(&disp_path, OverwritePolicy::Refuse)
            .await
            .unwrap();
        let mark = MatchAction::Mark {
            timestamp: Some(MarkTimestamp {
                position: MarkPosition::Before,
                style: Default::default(),
                format: TimestampConfig::default(), // HH:MM:SS
                separator: ", ".to_string(),
            }),
        };
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[byte_rule(
            "gga",
            b"$GPGGA",
            vec![mark],
        )]);
        p.set_display_recorder(
            DisplayView::default(),
            start_display_recording(disp, DEFAULT_QUEUE_BUDGET),
        );

        p.ingest(bytes_chunk(cid, b"xx$GPGGA,1"));
        let snap = p.snapshot();
        p.finish().await;

        let mark = snap.matches[0].marks.first().expect("mark render");
        assert!(
            mark.text.ends_with(", "),
            "separator trails the timestamp: {:?}",
            mark.text
        );
        // The .disp shows `HH:MM:SS, ` immediately before the matched pattern.
        let disp_written = tokio::fs::read_to_string(&disp_path).await.unwrap();
        let at = disp_written.find("$GPGGA").expect("match rendered");
        assert!(
            disp_written[..at].ends_with(", "),
            "separator sits between the timestamp and the match: {disp_written:?}"
        );
        let _ = tokio::fs::remove_file(&disp_path).await;
    }

    #[test]
    fn pause_display_rule_freezes_the_view() {
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[byte_rule(
            "freeze",
            b"STOP",
            vec![MatchAction::PauseDisplay {}],
        )]);
        assert_eq!(p.snapshot().display_paused, Some(false));
        p.ingest(bytes_chunk(cid, b"...STOP..."));
        assert_eq!(p.snapshot().display_paused, Some(true));
    }

    #[test]
    fn idle_rule_fires_once_then_rearms_after_data() {
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[MatchRule {
            name: "quiet".to_string(),
            condition: MatchCondition::Idle { timeout_ms: 0 },
            actions: vec![MatchAction::Notify {
                severity: crate::diagnostics::DiagnosticSeverity::Event,
            }],
            enabled: true,
        }]);
        // Quiet from creation: the idle rule fires once (offset is None).
        p.evaluate_idle_rules(Instant::now());
        p.evaluate_idle_rules(Instant::now());
        assert_eq!(p.snapshot().matches.len(), 1);
        assert_eq!(p.snapshot().matches[0].byte_offset, None);
        // Data re-arms it; quiet again → a second firing.
        p.ingest(bytes_chunk(cid, b"x"));
        p.evaluate_idle_rules(Instant::now() + Duration::from_secs(1));
        assert_eq!(p.snapshot().matches.len(), 2);
    }

    /// A marker line names its rule, as a Notify line does; a rule with no
    /// name, or a firing with no place in the stream, leaves that part out.
    #[test]
    fn a_marker_line_names_its_rule_and_its_offset() {
        assert_eq!(
            mark_line("gga", Some(5)),
            "\n\u{2039}MARK rule='gga' offset=5\u{203a}\n"
        );
        assert_eq!(mark_line("", Some(5)), "\n\u{2039}MARK offset=5\u{203a}\n");
        assert_eq!(
            mark_line("quiet", None),
            "\n\u{2039}MARK rule='quiet'\u{203a}\n"
        );
        assert_eq!(mark_line("", None), "\n\u{2039}MARK\u{203a}\n");
    }

    /// The view shows a marker line where the Display recording has it,
    /// before the match, so the two agree (ADR-016).
    #[test]
    fn the_view_gets_the_marker_line_the_recording_gets() {
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[byte_rule(
            "here",
            b"HERE",
            vec![MatchAction::Mark { timestamp: None }],
        )]);
        p.ingest(bytes_chunk(cid, b"data HERE data"));
        let snap = p.snapshot();
        assert_eq!(snap.matches.len(), 1);
        assert_eq!(
            snap.matches[0].marks,
            [MarkRender {
                text: mark_line("here", Some(5)),
                before: true,
                view_offset: Some(5),
            }]
        );
    }

    /// One firing can carry a timestamp and a marker line; the view gets
    /// both.
    #[test]
    fn a_firing_carries_every_mark_its_rule_makes() {
        use crate::config::{MarkPosition, MarkTimestamp};
        use crate::core::TimestampConfig;
        let cid = ChannelId::new();
        let timestamp = MatchAction::Mark {
            timestamp: Some(MarkTimestamp {
                position: MarkPosition::After,
                style: Default::default(),
                format: TimestampConfig::default(),
                separator: String::new(),
            }),
        };
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[byte_rule(
            "both",
            b"HERE",
            vec![timestamp, MatchAction::Mark { timestamp: None }],
        )]);
        p.ingest(bytes_chunk(cid, b"data HERE data"));
        let marks = &p.snapshot().matches[0].marks;
        assert_eq!(marks.len(), 2, "{marks:?}");
        assert!(!marks[0].before && marks[0].view_offset == Some(8));
        assert_eq!(marks[1].text, mark_line("both", Some(5)));
    }

    /// An idle rule's marker line has no match to sit before, so the view
    /// shows it after the last byte received, where the recording has it.
    #[test]
    fn an_idle_marker_line_follows_the_last_byte_in_the_view() {
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[MatchRule {
            name: "quiet".to_string(),
            condition: MatchCondition::Idle { timeout_ms: 0 },
            actions: vec![MatchAction::Mark { timestamp: None }],
            enabled: true,
        }]);
        p.ingest(bytes_chunk(cid, b"abc"));
        p.evaluate_idle_rules(Instant::now() + Duration::from_secs(1));
        let snap = p.snapshot();
        assert_eq!(
            snap.matches[0].marks,
            [MarkRender {
                text: mark_line("quiet", None),
                before: false,
                view_offset: Some(2),
            }]
        );
    }

    #[test]
    fn idle_rule_deadline_and_firing_use_the_same_monotonic_anchor() {
        let cid = ChannelId::new();
        let base = Instant::now();
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[MatchRule {
            name: "quiet".to_string(),
            condition: MatchCondition::Idle { timeout_ms: 500 },
            actions: vec![],
            enabled: true,
        }]);
        p.created_at = base;

        assert_eq!(
            p.next_idle_deadline(base + Duration::from_millis(100)),
            Some(base + Duration::from_millis(500))
        );
        p.evaluate_idle_rules(base + Duration::from_millis(620));
        assert_eq!(p.snapshot().matches.len(), 1);
        assert_eq!(
            p.next_idle_deadline(base + Duration::from_millis(700)),
            None
        );
    }

    #[tokio::test]
    async fn record_action_begins_and_stops_from_the_match_forward() {
        // §50.2/§158: Record{Begin} creates the recording lazily and captures
        // from the match's first byte; Record{Stop} finalizes it after the
        // match's last byte. Both triggers are in the recording.
        let cid = ChannelId::new();
        let path = temp_path("armed");
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_match_rules(&[
                byte_rule(
                    "begin",
                    b"BEGIN",
                    vec![MatchAction::Record {
                        target: RecordTarget::Raw,
                        control: RecordControl::Begin,
                    }],
                ),
                byte_rule(
                    "stop",
                    b"STOP",
                    vec![MatchAction::Record {
                        target: RecordTarget::Raw,
                        control: RecordControl::Stop,
                    }],
                ),
            ])
            .with_recording_settings(RawRecordingSettings {
                destination: path.clone(),
                channel_name: "armed".to_string(),
                overwrite: OverwritePolicy::Refuse,
                extra: RawExtra { timestamps: false },
                file_rotation: FileRotationPolicy::None,
                queue_budget: DEFAULT_QUEUE_BUDGET,
                size_cap: DEFAULT_SIZE_CAP,
            });

        // Before the match: nothing on disk, nothing recorded.
        p.ingest(bytes_chunk(cid, b"before "));
        p.apply_pending_records().await;
        assert!(p.raw_recording_state().is_none());

        // The BEGIN chunk fires the rule; recording starts at the match, so
        // the trigger is recorded. Nothing before it is (§158).
        p.ingest(bytes_chunk(cid, b"BEGIN"));
        p.apply_pending_records().await;
        assert_eq!(p.raw_recording_state(), Some(RecordingState::Enabled));
        p.ingest(bytes_chunk(cid, b"captured"));

        // STOP finalizes; later data is not written.
        p.ingest(bytes_chunk(cid, b"STOP"));
        p.apply_pending_records().await;
        assert!(p.raw_recording_state().is_none());
        p.ingest(bytes_chunk(cid, b"after"));
        p.finish().await;

        let written = tokio::fs::read(&path).await.unwrap();
        assert_eq!(written, b"BEGINcapturedSTOP");
        let _ = tokio::fs::remove_file(&path).await;
    }

    /// Feed `reads` through a pipeline whose BEGIN and STOP rules drive both
    /// recordings, and return what the Raw and Display recordings hold.
    /// `stop_rule_first` lists the Stop rule ahead of the Begin rule.
    async fn record_through_triggers(
        name: &str,
        reads: &[&[u8]],
        stop_rule_first: bool,
    ) -> (Vec<u8>, String) {
        let cid = ChannelId::new();
        let raw_path = temp_path(&format!("{name}-raw"));
        let disp_path = temp_path(&format!("{name}-disp"));
        let record = |control| {
            vec![MatchAction::Record {
                target: RecordTarget::Both,
                control,
            }]
        };
        let mut rules = vec![
            byte_rule("begin", b"BEGIN", record(RecordControl::Begin)),
            byte_rule("stop", b"STOP", record(RecordControl::Stop)),
        ];
        if stop_rule_first {
            rules.reverse();
        }
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_match_rules(&rules)
            .with_recording_settings(RawRecordingSettings {
                destination: raw_path.clone(),
                channel_name: name.to_string(),
                overwrite: OverwritePolicy::Refuse,
                extra: RawExtra { timestamps: false },
                file_rotation: FileRotationPolicy::None,
                queue_budget: DEFAULT_QUEUE_BUDGET,
                size_cap: DEFAULT_SIZE_CAP,
            })
            .with_display_recording_settings(DisplayRecordingSettings {
                destination: disp_path.clone(),
                channel_name: name.to_string(),
                overwrite: OverwritePolicy::Refuse,
                file_rotation: FileRotationPolicy::None,
                queue_budget: DEFAULT_QUEUE_BUDGET,
                size_cap: DEFAULT_SIZE_CAP,
                extra: DisplayExtra {
                    renderer: DisplayView::default(),
                    mark_gaps: false,
                },
            });
        for read in reads {
            p.ingest(bytes_chunk(cid, read));
            p.apply_pending_records().await;
        }
        p.finish().await;
        let raw = tokio::fs::read(&raw_path).await.unwrap_or_default();
        let disp = tokio::fs::read_to_string(&disp_path)
            .await
            .unwrap_or_default();
        let _ = tokio::fs::remove_file(&raw_path).await;
        let _ = tokio::fs::remove_file(&disp_path).await;
        (raw, disp)
    }

    #[tokio::test]
    async fn a_triggered_recording_does_not_depend_on_how_the_stream_was_read() {
        // §50.2: the same stream records the same bytes whatever the reads
        // were: both triggers and what lies between them, nothing else.
        let stream: &[u8] = b"before BEGINcapturedSTOPafter";
        let bytewise: Vec<&[u8]> = stream.chunks(1).collect();
        let splits: [(&str, Vec<&[u8]>); 5] = [
            ("one-read", vec![stream]),
            ("bytewise", bytewise),
            // Both triggers split across reads.
            (
                "mid-trigger",
                vec![b"before BEG", b"INcapturedST", b"OPafter"],
            ),
            // Each trigger alone in its read.
            (
                "alone",
                vec![b"before ", b"BEGIN", b"captured", b"STOP", b"after"],
            ),
            // The Begin ends a read and the Stop starts the next.
            ("abutting", vec![b"before BEGIN", b"capturedSTOPafter"]),
        ];
        for (name, reads) in splits {
            let (raw, disp) = record_through_triggers(name, &reads, false).await;
            assert_eq!(
                String::from_utf8_lossy(&raw),
                "BEGINcapturedSTOP",
                "raw, {name}"
            );
            assert_eq!(disp, "BEGINcapturedSTOP", "display, {name}");
        }
    }

    #[tokio::test]
    async fn record_actions_in_one_read_apply_in_stream_order_not_rule_order() {
        // A Stop that comes first in the stream finds nothing to stop, then
        // the Begin records to the end; the rules' order does not matter.
        for (name, stop_rule_first) in [("begin-rule-first", false), ("stop-rule-first", true)] {
            let (raw, disp) =
                record_through_triggers(name, &[b"xSTOPyBEGINz"], stop_rule_first).await;
            assert_eq!(String::from_utf8_lossy(&raw), "BEGINz", "raw, {name}");
            assert_eq!(disp, "BEGINz", "display, {name}");

            // Two recordings in one read share one file here (Refuse would
            // fault the second), so only the first span is checked: it ends
            // with its Stop trigger and resumes at the next Begin.
            let (raw, _) = record_through_triggers(name, &[b"BEGINaSTOPb"], stop_rule_first).await;
            assert_eq!(String::from_utf8_lossy(&raw), "BEGINaSTOP", "raw, {name}");
        }
    }

    #[tokio::test]
    async fn a_read_cut_off_at_the_firing_limit_warns_once() {
        let cid = ChannelId::new();
        let rules: Vec<MatchRule> = (0..64)
            .map(|i| byte_rule(&i.to_string(), b"A", vec![]))
            .collect();
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&rules);
        let read = vec![b'A'; 1_000];
        p.ingest(bytes_chunk(cid, &read));
        p.ingest(bytes_chunk(cid, &read));
        let snapshot = p.snapshot();
        let warnings = &snapshot.diagnostics.warnings;
        let cut_off: Vec<_> = warnings
            .iter()
            .filter(|d| d.message.contains("more than 4,096 times"))
            .collect();
        assert_eq!(cut_off.len(), 1, "{warnings:?}");
    }

    #[tokio::test]
    async fn record_action_display_target_begins_and_stops_display_recording() {
        // §50.2/§54: Record { target: Display } drives the .disp — lazily created
        // at BEGIN from the spawn-time settings, finalized at STOP — while the
        // Raw side is untouched (no raw recorder ever attaches).
        let cid = ChannelId::new();
        let path = temp_path("armed-disp");
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_match_rules(&[
                byte_rule(
                    "begin",
                    b"BEGIN",
                    vec![MatchAction::Record {
                        target: RecordTarget::Display,
                        control: RecordControl::Begin,
                    }],
                ),
                byte_rule(
                    "stop",
                    b"STOP",
                    vec![MatchAction::Record {
                        target: RecordTarget::Display,
                        control: RecordControl::Stop,
                    }],
                ),
            ])
            .with_display_recording_settings(DisplayRecordingSettings {
                destination: path.clone(),
                channel_name: "armed-disp".to_string(),
                overwrite: OverwritePolicy::Refuse,
                file_rotation: FileRotationPolicy::None,
                queue_budget: DEFAULT_QUEUE_BUDGET,
                size_cap: DEFAULT_SIZE_CAP,
                extra: DisplayExtra {
                    renderer: DisplayView::default(),
                    mark_gaps: false,
                },
            });

        p.ingest(bytes_chunk(cid, b"before "));
        p.apply_pending_records().await;
        assert!(p.display_recording_state().is_none());

        p.ingest(bytes_chunk(cid, b"BEGIN"));
        p.apply_pending_records().await;
        assert_eq!(p.display_recording_state(), Some(RecordingState::Enabled));
        assert!(p.raw_recording_state().is_none(), "Raw is untouched");
        p.ingest(bytes_chunk(cid, b"captured"));

        p.ingest(bytes_chunk(cid, b"STOP"));
        p.apply_pending_records().await;
        assert!(p.display_recording_state().is_none());
        p.ingest(bytes_chunk(cid, b"after"));
        p.finish().await;

        let written = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(written.contains("captured"), "{written:?}");
        assert!(
            !written.contains("before") && !written.contains("after"),
            "{written:?}"
        );
        let _ = tokio::fs::remove_file(&path).await;
    }

    /// §50.2 Placement: a Begin trigger that started in bytes released by an
    /// earlier read, an hour earlier, records them, and the byte that read
    /// held, in order, in the file the Begin opened, with its own read's
    /// bytes. A new recording's first file is for the current hour, and
    /// rotation only moves forward, so the arrival time the reach-back bytes
    /// are given cannot move them to another file: this proves where they
    /// land, not which time they carry, which no file records.
    #[tokio::test]
    async fn bytes_a_begin_reaches_back_for_go_into_the_file_it_opens() {
        let cid = ChannelId::new();
        let folder = temp_path("reach-back");
        std::fs::create_dir_all(&folder).unwrap();
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_match_rules(&[
                byte_rule(
                    "begin",
                    b"XY$G",
                    vec![MatchAction::Record {
                        target: RecordTarget::Display,
                        control: RecordControl::Begin,
                    }],
                ),
                // Holds back a `$` at the end of a read: it may start `$GP`.
                byte_rule("gp", b"$GP", vec![MatchAction::Mark { timestamp: None }]),
            ])
            .with_display_recording_settings(DisplayRecordingSettings {
                destination: folder.clone(),
                channel_name: "reach".to_string(),
                overwrite: OverwritePolicy::AppendIfExists,
                file_rotation: FileRotationPolicy::Hourly,
                queue_budget: DEFAULT_QUEUE_BUDGET,
                size_cap: DEFAULT_SIZE_CAP,
                extra: DisplayExtra {
                    renderer: DisplayView::default(),
                    mark_gaps: false,
                },
            });
        let second = ChunkTime::now();
        let mut first = second;
        first.wall_clock = second.wall_clock - Duration::from_secs(3600);
        let read = |payload: &[u8], received_at| ReceivedData {
            channel_id: cid,
            payload: payload.to_vec(),
            received_at,
        };
        // `aXY` is released unrecorded and `$` held; the next read completes
        // the Begin trigger, which reaches back for `XY`.
        p.ingest(read(b"aXY$", first));
        p.apply_pending_records().await;
        p.ingest(read(b"Gzz", second));
        p.apply_pending_records().await;
        p.finish().await;

        let mut files: Vec<_> = std::fs::read_dir(&folder)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "disp"))
            .collect();
        files.sort();
        let texts: Vec<String> = files
            .iter()
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect();
        let _ = std::fs::remove_dir_all(&folder);
        assert_eq!(texts, ["XY$Gzz"], "{files:?}");
    }

    #[tokio::test]
    async fn p1_repeated_begin_keeps_all_spans() {
        for mode in [
            OverwritePolicy::Overwrite,
            OverwritePolicy::Refuse,
            OverwritePolicy::AppendIfExists,
        ] {
            let cid = ChannelId::new();
            let path = temp_path("spans");
            let mut settings = raw_settings(&path);
            settings.overwrite = mode;
            let mut p = pipeline(cid, PipelineCapacities::default())
                .with_match_rules(&[
                    byte_rule("begin", b"ABC", begin(RecordTarget::Both)),
                    byte_rule(
                        "stop",
                        b"X",
                        vec![MatchAction::Record {
                            target: RecordTarget::Both,
                            control: RecordControl::Stop,
                        }],
                    ),
                ])
                .with_recording_settings(settings)
                .with_display_recording_settings(DisplayRecordingSettings {
                    destination: path.with_extension("disp"),
                    channel_name: "spans".into(),
                    overwrite: mode,
                    file_rotation: FileRotationPolicy::None,
                    queue_budget: DEFAULT_QUEUE_BUDGET,
                    size_cap: DEFAULT_SIZE_CAP,
                    extra: DisplayExtra {
                        renderer: DisplayView::default(),
                        mark_gaps: false,
                    },
                });
            for data in [b"ABC1X", b"ABC2X", b"ABC3X"] {
                p.ingest(bytes_chunk(cid, data));
                p.apply_pending_records().await;
            }
            p.finish().await;
            assert_eq!(std::fs::read(&path).unwrap(), b"ABC1XABC2XABC3X");
            assert_eq!(
                std::fs::read(path.with_extension("disp")).unwrap(),
                b"ABC1XABC2XABC3X"
            );
            std::fs::remove_file(path.with_extension("disp")).unwrap();
            std::fs::remove_file(path).unwrap();
        }
    }

    #[tokio::test]
    async fn p1_unrelated_retirement_does_not_delay_raw() {
        let mut p = pipeline(ChannelId::new(), PipelineCapacities::default());
        p.retiring.spawn(std::future::pending());
        let path = temp_path("independent");
        tokio::time::timeout(
            Duration::from_millis(500),
            p.set_recording(true, Some(raw_settings(&path))),
        )
        .await
        .unwrap();
        p.retiring.abort_all();
        p.finish().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test(start_paused = true)]
    async fn p1_retirement_wait_has_one_cancellable_budget() {
        let mut p = pipeline(ChannelId::new(), PipelineCapacities::default());
        let key = PathBuf::from("busy.raw.lock");
        let job = p.retiring.spawn(std::future::pending());
        p.closing_files.push((key.clone(), job));
        let start = tokio::time::Instant::now();
        p.retirement_deadline = Some(start + RETIRE_WAIT);
        for _ in 0..20 {
            assert!(p.land_retiring_before_begin(Some(key.clone())).await);
        }
        assert!(start.elapsed() <= RETIRE_WAIT + Duration::from_millis(5));
        p.cancellation.cancel();
        assert!(!p.land_retiring_before_begin(Some(key)).await);
        p.retiring.abort_all();
    }

    #[tokio::test]
    async fn p1_lost_retirement_is_incomplete() {
        let mut p = pipeline(ChannelId::new(), PipelineCapacities::default());
        p.retiring
            .spawn(async { panic!("injected retirement failure") });
        p.finish().await;
        assert!(p.stats().incomplete_recording_evidence);
        assert!(p.finalization_abandoned());
    }

    // The real lazy-open path must replay the earlier annotation even
    // when a later read completes the Begin. Exhaust the trigger's partitions.
    #[tokio::test]
    async fn integrated_partition_begin_and_stop() {
        let mut at = ChunkTime::now();
        at.wall_clock = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        let mut reference = None;
        for mask in 0..32 {
            let mode = OverwritePolicy::Refuse;
            let cid = ChannelId::new();
            let path = temp_path("spans");
            let mut settings = raw_settings(&path);
            settings.overwrite = mode;
            let mut p = pipeline(cid, PipelineCapacities::default())
                .with_match_rules(&[
                    byte_rule(
                        "mark",
                        b"A",
                        vec![MatchAction::Mark {
                            timestamp: Some(crate::config::MarkTimestamp {
                                position: MarkPosition::After,
                                style: Default::default(),
                                format: Default::default(),
                                separator: "!".into(),
                            }),
                        }],
                    ),
                    byte_rule("begin", b"ABC", begin(RecordTarget::Both)),
                    byte_rule(
                        "stop",
                        b"X",
                        vec![MatchAction::Record {
                            target: RecordTarget::Both,
                            control: RecordControl::Stop,
                        }],
                    ),
                ])
                .with_recording_settings(settings)
                .with_display_recording_settings(DisplayRecordingSettings {
                    destination: path.with_extension("disp"),
                    channel_name: "spans".into(),
                    overwrite: mode,
                    file_rotation: FileRotationPolicy::None,
                    queue_budget: DEFAULT_QUEUE_BUDGET,
                    size_cap: DEFAULT_SIZE_CAP,
                    extra: DisplayExtra {
                        renderer: DisplayView::default(),
                        mark_gaps: false,
                    },
                });

            let mut start = 0;
            for end in 1..=6 {
                if end != 6 && mask & (1 << (end - 1)) == 0 {
                    continue;
                }
                let mut item = bytes_chunk(cid, &b"ABC1Xz"[start..end]);
                item.received_at = at;
                p.ingest(item);
                p.apply_pending_records().await;
                if (3..5).contains(&end) {
                    assert!(
                        p.raw_recording_state().is_some() && p.display_recording_state().is_some()
                    );
                }
                start = end;
            }
            assert!(p.raw_recording_state().is_none() && p.display_recording_state().is_none());
            p.finish().await;
            let raw = std::fs::read(&path).unwrap();
            let display = std::fs::read_to_string(path.with_extension("disp")).unwrap();
            std::fs::remove_file(path.with_extension("disp")).unwrap();
            std::fs::remove_file(path).unwrap();
            assert_eq!(raw, b"ABC1X");
            assert!(
                display.starts_with('A') && display.ends_with("!BC1X"),
                "{display:?}"
            );
            assert_eq!(&display, reference.get_or_insert_with(|| display.clone()));
        }
    }

    #[tokio::test]
    async fn p1_display_begin_keeps_prior_marks() {
        for mask in 0..8 {
            let cid = ChannelId::new();
            let path = temp_path("mark-split");
            let mut p = pipeline(cid, PipelineCapacities::default())
                .with_match_rules(&[
                    byte_rule("begin", b"ABC", begin(RecordTarget::Display)),
                    byte_rule(
                        "mark",
                        b"A",
                        vec![MatchAction::Mark {
                            timestamp: Some(crate::config::MarkTimestamp {
                                position: MarkPosition::After,
                                style: Default::default(),
                                format: crate::core::TimestampConfig::default(),
                                separator: "!".into(),
                            }),
                        }],
                    ),
                ])
                .with_display_recording_settings(DisplayRecordingSettings {
                    destination: path.clone(),
                    channel_name: "annotations".into(),
                    overwrite: OverwritePolicy::Refuse,
                    file_rotation: FileRotationPolicy::None,
                    queue_budget: DEFAULT_QUEUE_BUDGET,
                    size_cap: DEFAULT_SIZE_CAP,
                    extra: DisplayExtra {
                        renderer: DisplayView::default(),
                        mark_gaps: false,
                    },
                });
            let mut start = 0;
            for end in 1..=4 {
                if end < 4 && mask & (1 << (end - 1)) == 0 {
                    continue;
                }
                p.ingest(bytes_chunk(cid, &b"ABC1"[start..end]));
                start = end;
                p.apply_pending_records().await;
            }
            p.finish().await;
            let output = std::fs::read_to_string(&path).unwrap();
            assert!(
                output.starts_with('A') && output.ends_with("!BC1"),
                "{output}"
            );
            std::fs::remove_file(path).unwrap();
        }
    }

    #[tokio::test]
    async fn record_action_both_target_drives_raw_and_display_together() {
        // §50.2: Record { target: Both } begins/stops the byte-exact .raw and the
        // rendered .disp in one firing — each via its own lazy-create settings.
        let cid = ChannelId::new();
        let raw_path = temp_path("both-raw");
        let disp_path = temp_path("both-disp");
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_match_rules(&[
                byte_rule(
                    "begin",
                    b"BEGIN",
                    vec![MatchAction::Record {
                        target: RecordTarget::Both,
                        control: RecordControl::Begin,
                    }],
                ),
                byte_rule(
                    "stop",
                    b"STOP",
                    vec![MatchAction::Record {
                        target: RecordTarget::Both,
                        control: RecordControl::Stop,
                    }],
                ),
            ])
            .with_recording_settings(RawRecordingSettings {
                destination: raw_path.clone(),
                channel_name: "both".to_string(),
                overwrite: OverwritePolicy::Refuse,
                extra: RawExtra { timestamps: false },
                file_rotation: FileRotationPolicy::None,
                queue_budget: DEFAULT_QUEUE_BUDGET,
                size_cap: DEFAULT_SIZE_CAP,
            })
            .with_display_recording_settings(DisplayRecordingSettings {
                destination: disp_path.clone(),
                channel_name: "both".to_string(),
                overwrite: OverwritePolicy::Refuse,
                file_rotation: FileRotationPolicy::None,
                queue_budget: DEFAULT_QUEUE_BUDGET,
                size_cap: DEFAULT_SIZE_CAP,
                extra: DisplayExtra {
                    renderer: DisplayView::default(),
                    mark_gaps: false,
                },
            });

        p.ingest(bytes_chunk(cid, b"BEGIN"));
        p.apply_pending_records().await;
        assert_eq!(p.raw_recording_state(), Some(RecordingState::Enabled));
        assert_eq!(p.display_recording_state(), Some(RecordingState::Enabled));
        p.ingest(bytes_chunk(cid, b"captured"));

        p.ingest(bytes_chunk(cid, b"STOP"));
        p.apply_pending_records().await;
        assert!(p.raw_recording_state().is_none());
        assert!(p.display_recording_state().is_none());
        p.finish().await;

        // Raw is byte-exact from the first trigger's first byte to the second
        // trigger's last; the .disp rendered the same span.
        assert_eq!(
            tokio::fs::read(&raw_path).await.unwrap(),
            b"BEGINcapturedSTOP"
        );
        let disp = tokio::fs::read_to_string(&disp_path).await.unwrap();
        assert_eq!(disp, "BEGINcapturedSTOP");
        let _ = tokio::fs::remove_file(&raw_path).await;
        let _ = tokio::fs::remove_file(&disp_path).await;
    }

    #[tokio::test]
    async fn a_raw_retry_after_a_failed_begin_uses_the_latest_settings() {
        // A recording that could not begin still occupies the recorder slot;
        // Begin must be the user's retry, not a silent "already recording"
        // no-op that forces a channel restart. Refuse over an existing file
        // cannot begin, and retrying on its own cannot fix it (§55).
        let cid = ChannelId::new();
        let first_path = temp_path("refault-first");
        let retry_path = temp_path("refault-retry");
        tokio::fs::write(&first_path, b"keep").await.unwrap();
        let first_settings = RawRecordingSettings {
            destination: first_path.clone(),
            channel_name: "refault".to_string(),
            overwrite: OverwritePolicy::Refuse,
            extra: RawExtra { timestamps: false },
            file_rotation: FileRotationPolicy::None,
            queue_budget: DEFAULT_QUEUE_BUDGET,
            size_cap: DEFAULT_SIZE_CAP,
        };
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
        let mut p = pipeline(cid, PipelineCapacities::default()).with_event_sender(event_tx);
        p.set_recording(true, Some(first_settings.clone())).await;
        settle(&mut p, "the refused begin", |p| {
            p.raw_recording_state() == Some(RecordingState::Faulted)
        })
        .await;
        let error = p.diagnostics().errors().last().unwrap().message.clone();
        assert!(
            error.starts_with("could not begin Raw recording to") && error.contains("Refuse"),
            "the reason reaches the diagnostics: {error}"
        );
        assert!(std::iter::from_fn(|| event_rx.try_recv().ok())
            .any(|e| matches!(e, RuntimeEvent::RecordingFaulted(_, RecordingTap::Raw))));

        // The editor changed after the fault. Begin again must drop the dead
        // recorder and recreate it from the click-time settings, not reopen
        // the old destination merely because its handle still occupied the slot.
        let retry_settings = RawRecordingSettings {
            destination: retry_path.clone(),
            ..first_settings
        };
        p.set_recording(true, Some(retry_settings)).await;
        assert_eq!(p.raw_recording_state(), Some(RecordingState::Enabled));
        p.ingest(bytes_chunk(cid, b"recovered"));

        p.finish().await;
        assert_eq!(
            tokio::fs::read(&retry_path).await.unwrap(),
            b"recovered",
            "the retry must use the latest destination"
        );
        assert_eq!(tokio::fs::read(&first_path).await.unwrap(), b"keep");
        let _ = tokio::fs::remove_file(&first_path).await;
        let _ = tokio::fs::remove_file(&retry_path).await;
    }

    #[tokio::test]
    async fn set_recording_begins_and_stops_raw_recording_live() {
        // ADR-012: live Record begin/stop without a restart, driven by set_recording
        // (no match rules). Shares the lazy begin / clean finalize path with the
        // match-rule Record action, so capture starts from the toggle forward and a
        // Stop finalizes byte-exactly.
        let cid = ChannelId::new();
        let path = temp_path("live");
        let mut p = pipeline(cid, PipelineCapacities::default()).with_recording_settings(
            RawRecordingSettings {
                destination: path.clone(),
                channel_name: "live".to_string(),
                overwrite: OverwritePolicy::Refuse,
                extra: RawExtra { timestamps: false },
                file_rotation: FileRotationPolicy::None,
                queue_budget: DEFAULT_QUEUE_BUDGET,
                size_cap: DEFAULT_SIZE_CAP,
            },
        );

        // Before enabling: nothing on disk, nothing recorded.
        p.ingest(bytes_chunk(cid, b"before "));
        assert!(p.raw_recording_state().is_none());

        // Live Begin: recording starts from here forward.
        p.set_recording(true, None).await;
        assert_eq!(p.raw_recording_state(), Some(RecordingState::Enabled));
        p.ingest(bytes_chunk(cid, b"captured"));

        // Begin is idempotent — a second enable while recording is a no-op.
        p.set_recording(true, None).await;
        assert_eq!(p.raw_recording_state(), Some(RecordingState::Enabled));
        p.ingest(bytes_chunk(cid, b"more"));

        // Live Stop finalizes; later data is not written.
        p.set_recording(false, None).await;
        assert!(p.raw_recording_state().is_none());
        p.ingest(bytes_chunk(cid, b"after"));
        p.finish().await;

        let written = tokio::fs::read(&path).await.unwrap();
        assert_eq!(written, b"capturedmore");
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn recorder_stop_retires_detached_and_still_reports_the_outcome() {
        // §142's never-block-the-producer rule: a live Stop must not make the
        // acquisition loop wait for the recorder's backlog drain + file close.
        // The stop detaches; state reads "off" immediately, ingest continues,
        // and the honest outcome note (§56.1) lands via the loop's
        // non-blocking reap — not synchronously inside the stop.
        let cid = ChannelId::new();
        let path = temp_path("detached-stop");
        let mut p = pipeline(cid, PipelineCapacities::default()).with_recording_settings(
            RawRecordingSettings {
                destination: path.clone(),
                channel_name: "detached".to_string(),
                overwrite: OverwritePolicy::Refuse,
                extra: RawExtra { timestamps: false },
                file_rotation: FileRotationPolicy::None,
                queue_budget: DEFAULT_QUEUE_BUDGET,
                size_cap: DEFAULT_SIZE_CAP,
            },
        );
        p.set_recording(true, None).await;
        p.ingest(bytes_chunk(cid, b"data"));
        p.set_recording(false, None).await;

        // The stop returned with the retirement possibly still in flight:
        // the recording already reads off, and ingest keeps flowing.
        assert!(p.raw_recording_state().is_none());
        let queue = p
            .snapshot()
            .raw_recording_queue
            .expect("queue peak survives recorder teardown");
        assert!(queue.peak >= 1);
        assert_eq!(queue.capacity, DEFAULT_QUEUE_BUDGET);
        p.ingest(bytes_chunk(cid, b"while closing"));

        // The outcome is reported through the reap path.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            p.reap_retired_recordings();
            let noted = p
                .snapshot()
                .diagnostics
                .events
                .iter()
                .any(|d| d.message.contains("Raw recording stopped"));
            if noted {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "detached stop outcome never reported"
            );
            tokio::task::yield_now().await;
        }
        let written = tokio::fs::read(&path).await.unwrap();
        assert_eq!(written, b"data", "capture ends exactly at the stop");
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn two_rules_with_interleaved_offsets_both_splice_into_disp() {
        // apply_fired_rules collects annotations rule-major, so two timestamped Mark rules firing in one chunk can
        // interleave offsets (rule ZZ at 5 collected before rule AA at 2). Both
        // timestamps must land in the .disp — the renderer sorts internally.
        use crate::config::{MarkPosition, MarkTimestamp};
        use crate::core::TimestampConfig;
        use crate::record::{start_display_recording, DisplayFileRecorder};
        let cid = ChannelId::new();
        let disp_path = temp_path("interleaved-marks");
        let disp = DisplayFileRecorder::create(&disp_path, OverwritePolicy::Refuse)
            .await
            .unwrap();
        let mark = |sep: &str| MatchAction::Mark {
            timestamp: Some(MarkTimestamp {
                position: MarkPosition::Before,
                style: Default::default(),
                format: TimestampConfig::default(), // HH:MM:SS
                separator: sep.to_string(),
            }),
        };
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[
            byte_rule("zz", b"ZZ", vec![mark("|z|")]),
            byte_rule("aa", b"AA", vec![mark("|a|")]),
        ]);
        p.set_display_recorder(
            DisplayView::default(),
            start_display_recording(disp, DEFAULT_QUEUE_BUDGET),
        );

        // "AA" at offset 1 fires the SECOND rule; "ZZ" at offset 4 fires the
        // first — collected order [ZZ@4, AA@1], i.e. offsets out of order.
        p.ingest(bytes_chunk(cid, b"xAAxZZx"));
        p.finish().await;

        let disp_written = tokio::fs::read_to_string(&disp_path).await.unwrap();
        assert!(
            disp_written.contains("|a|AA"),
            "the lower-offset rule's timestamp splices too: {disp_written:?}"
        );
        assert!(disp_written.contains("|z|ZZ"), "{disp_written:?}");
        let _ = tokio::fs::remove_file(&disp_path).await;
    }

    #[tokio::test]
    async fn after_mark_splices_after_the_complete_multibyte_match() {
        use crate::config::{MarkPosition, MarkTimestamp};
        use crate::core::TimestampConfig;
        use crate::record::{start_display_recording, DisplayFileRecorder};

        let cid = ChannelId::new();
        let disp_path = temp_path("after-complete-match");
        let disp = DisplayFileRecorder::create(&disp_path, OverwritePolicy::Refuse)
            .await
            .unwrap();
        let mark = MatchAction::Mark {
            timestamp: Some(MarkTimestamp {
                position: MarkPosition::After,
                style: Default::default(),
                format: TimestampConfig::default(),
                separator: "|".to_string(),
            }),
        };
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[byte_rule(
            "abc",
            b"ABC",
            vec![mark],
        )]);
        p.set_display_recorder(
            DisplayView::default(),
            start_display_recording(disp, DEFAULT_QUEUE_BUDGET),
        );

        p.ingest(bytes_chunk(cid, b"xABCy"));
        let snapshot = p.snapshot();
        p.finish().await;

        let mark = snapshot.matches[0].marks.first().unwrap();
        assert_eq!(snapshot.matches[0].byte_offset, Some(1));
        assert_eq!(snapshot.matches[0].view_offset, Some(1));
        assert_eq!(mark.view_offset, Some(3));
        let written = tokio::fs::read_to_string(&disp_path).await.unwrap();
        assert!(
            written.starts_with("xABC"),
            "after mark split the match: {written:?}"
        );
        assert!(
            written.contains('|'),
            "timestamp separator missing: {written:?}"
        );
        let _ = tokio::fs::remove_file(&disp_path).await;
    }

    #[tokio::test]
    async fn after_mark_on_a_boundary_split_lands_in_the_completing_chunk() {
        use crate::config::{MarkPosition, MarkTimestamp};
        use crate::core::TimestampConfig;
        use crate::record::{start_display_recording, DisplayFileRecorder};

        let cid = ChannelId::new();
        let disp_path = temp_path("after-boundary-match");
        let disp = DisplayFileRecorder::create(&disp_path, OverwritePolicy::Refuse)
            .await
            .unwrap();
        let mark = MatchAction::Mark {
            timestamp: Some(MarkTimestamp {
                position: MarkPosition::After,
                style: Default::default(),
                format: TimestampConfig::default(),
                separator: "|".to_string(),
            }),
        };
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[byte_rule(
            "abc",
            b"ABC",
            vec![mark],
        )]);
        p.set_display_recorder(
            DisplayView::default(),
            start_display_recording(disp, DEFAULT_QUEUE_BUDGET),
        );

        p.ingest(bytes_chunk(cid, b"xAB"));
        p.ingest(bytes_chunk(cid, b"Cy"));
        p.finish().await;

        let written = tokio::fs::read_to_string(&disp_path).await.unwrap();
        assert!(
            written.starts_with("xABC"),
            "split match was not kept whole: {written:?}"
        );
        assert!(
            written.contains('|'),
            "boundary mark was dropped: {written:?}"
        );
        let _ = tokio::fs::remove_file(&disp_path).await;
    }

    #[tokio::test]
    async fn set_display_recording_begins_and_stops_display_recording_live() {
        // §54/ADR-012: the Display sibling of the live Raw toggle — lazy begin
        // from click-time settings, clean finalize on stop; the .disp captures
        // only the span in between.
        let cid = ChannelId::new();
        let path = temp_path("disp-live");
        let mut p = pipeline(cid, PipelineCapacities::default());

        p.ingest(bytes_chunk(cid, b"before "));
        assert!(p.display_recording_state().is_none());

        let settings = DisplayRecordingSettings {
            destination: path.clone(),
            channel_name: "disp-live".to_string(),
            overwrite: OverwritePolicy::Refuse,
            file_rotation: FileRotationPolicy::None,
            queue_budget: DEFAULT_QUEUE_BUDGET,
            size_cap: DEFAULT_SIZE_CAP,
            extra: DisplayExtra {
                renderer: DisplayView::default(),
                mark_gaps: false,
            },
        };
        p.set_display_recording(true, Some(settings)).await;
        assert_eq!(p.display_recording_state(), Some(RecordingState::Enabled));
        p.ingest(bytes_chunk(cid, b"captured"));

        // Begin is idempotent — a second enable while recording is a no-op.
        p.set_display_recording(true, None).await;
        assert_eq!(p.display_recording_state(), Some(RecordingState::Enabled));

        // Stop finalizes; later data is not written.
        p.set_display_recording(false, None).await;
        assert!(p.display_recording_state().is_none());
        p.ingest(bytes_chunk(cid, b"after"));
        p.finish().await;

        let written = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(written.contains("captured"), "{written:?}");
        assert!(
            !written.contains("before") && !written.contains("after"),
            "only the toggled span is recorded: {written:?}"
        );
        let _ = tokio::fs::remove_file(&path).await;
    }

    /// LC-2: a recording fault is counted even when its event cannot be
    /// delivered; this pipeline has no event queue at all.
    #[tokio::test]
    async fn a_recording_fault_is_counted_without_its_event() {
        let cid = ChannelId::new();
        let tally = super::super::channel::RecordingFaultTally::default();
        let mut p =
            pipeline(cid, PipelineCapacities::default()).with_recording_fault_tally(tally.clone());
        p.set_display_recording(true, None).await;
        p.set_display_recording(true, None).await;
        assert_eq!(tally.counts(), [0, 2]);
    }

    #[tokio::test]
    async fn display_begin_without_destination_reports_clean_setup_instruction() {
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default());

        p.set_display_recording(true, None).await;

        assert_eq!(p.display_recording_state(), Some(RecordingState::Faulted));
        let error = p
            .diagnostics()
            .errors()
            .last()
            .expect("missing destination should report an error");
        assert_eq!(
            error.message,
            "can't begin Display recording: no destination is set"
        );
    }

    #[tokio::test]
    async fn a_display_retry_after_a_failed_begin_uses_the_latest_settings() {
        // Display has the same retry contract as Raw: a recording that could
        // not begin is inactive, so click-time settings may replace its old
        // destination.
        let cid = ChannelId::new();
        let first_path = temp_path("disp-refault-first");
        let retry_path = temp_path("disp-refault-retry");
        tokio::fs::write(&first_path, b"keep").await.unwrap();
        let first_settings = DisplayRecordingSettings {
            destination: first_path.clone(),
            channel_name: "disp-refault".to_string(),
            overwrite: OverwritePolicy::Refuse,
            file_rotation: FileRotationPolicy::None,
            queue_budget: DEFAULT_QUEUE_BUDGET,
            size_cap: DEFAULT_SIZE_CAP,
            extra: DisplayExtra {
                renderer: DisplayView::default(),
                mark_gaps: false,
            },
        };
        let mut p = pipeline(cid, PipelineCapacities::default());
        p.set_display_recording(true, Some(first_settings.clone()))
            .await;
        settle(&mut p, "the refused begin", |p| {
            p.display_recording_state() == Some(RecordingState::Faulted)
        })
        .await;

        let retry_settings = DisplayRecordingSettings {
            destination: retry_path.clone(),
            ..first_settings
        };
        p.set_display_recording(true, Some(retry_settings)).await;
        assert_eq!(p.display_recording_state(), Some(RecordingState::Enabled));
        p.ingest(bytes_chunk(cid, b"recovered"));
        p.finish().await;

        let written = tokio::fs::read_to_string(&retry_path).await.unwrap();
        assert!(
            written.contains("recovered"),
            "the Display retry must use the latest destination: {written:?}"
        );
        assert_eq!(tokio::fs::read(&first_path).await.unwrap(), b"keep");
        let _ = tokio::fs::remove_file(&first_path).await;
        let _ = tokio::fs::remove_file(&retry_path).await;
    }

    #[tokio::test]
    async fn mark_action_annotates_the_display_recording_not_the_raw_stream() {
        // §50.2: Mark writes a marker into the display recording (`.disp`) but
        // never the raw byte stream, which stays byte-exact.
        use crate::record::{start_display_recording, DisplayFileRecorder};
        let cid = ChannelId::new();
        let raw_path = temp_path("mark-raw");
        let disp_path = temp_path("mark-disp");
        let raw = RawFileRecorder::create(&raw_path, OverwritePolicy::Refuse, false)
            .await
            .unwrap();
        let disp = DisplayFileRecorder::create(&disp_path, OverwritePolicy::Refuse)
            .await
            .unwrap();
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_raw_recorder(start_raw_recording(raw, DEFAULT_QUEUE_BUDGET))
            .with_match_rules(&[byte_rule(
                "mark",
                b"HERE",
                vec![MatchAction::Mark { timestamp: None }],
            )]);
        p.set_display_recorder(
            DisplayView::default(),
            start_display_recording(disp, DEFAULT_QUEUE_BUDGET),
        );

        p.ingest(bytes_chunk(cid, b"data HERE data"));
        p.finish().await;

        let raw_written = tokio::fs::read(&raw_path).await.unwrap();
        assert_eq!(raw_written, b"data HERE data"); // byte-exact, no marker
        let disp_written = tokio::fs::read_to_string(&disp_path).await.unwrap();
        assert!(disp_written.contains("MARK rule="));
        let _ = tokio::fs::remove_file(&raw_path).await;
        let _ = tokio::fs::remove_file(&disp_path).await;
    }

    #[tokio::test]
    async fn a_bare_mark_lands_at_its_match_in_the_recording_however_the_stream_was_read() {
        // The review's case: Begin, bare Mark on X, Stop, all on the Display
        // recording. One read used to lose the marker; two reads put it in.
        let cid_rules = |control| {
            vec![MatchAction::Record {
                target: RecordTarget::Display,
                control,
            }]
        };
        for (name, reads) in [
            ("bare-mark-one", vec![&b"BEGINXSTOP"[..]]),
            ("bare-mark-two", vec![&b"BEGIN"[..], &b"XSTOP"[..]]),
        ] {
            let cid = ChannelId::new();
            let disp_path = temp_path(name);
            let mut p = pipeline(cid, PipelineCapacities::default())
                .with_match_rules(&[
                    byte_rule("begin", b"BEGIN", cid_rules(RecordControl::Begin)),
                    byte_rule("mark", b"X", vec![MatchAction::Mark { timestamp: None }]),
                    byte_rule("stop", b"STOP", cid_rules(RecordControl::Stop)),
                ])
                .with_display_recording_settings(DisplayRecordingSettings {
                    destination: disp_path.clone(),
                    channel_name: name.to_string(),
                    overwrite: OverwritePolicy::Refuse,
                    file_rotation: FileRotationPolicy::None,
                    queue_budget: DEFAULT_QUEUE_BUDGET,
                    size_cap: DEFAULT_SIZE_CAP,
                    extra: DisplayExtra {
                        renderer: DisplayView::default(),
                        mark_gaps: false,
                    },
                });
            for read in reads {
                p.ingest(bytes_chunk(cid, read));
                p.apply_pending_records().await;
            }
            p.finish().await;
            let disp = tokio::fs::read_to_string(&disp_path).await.unwrap();
            let _ = tokio::fs::remove_file(&disp_path).await;
            let (before, after) = disp
                .split_once("\u{2039}MARK rule=")
                .unwrap_or_else(|| panic!("{name}: no marker in {disp:?}"));
            assert_eq!(before, "BEGIN\n", "{name}");
            assert!(
                after.ends_with(" offset=5\u{203a}\nXSTOP"),
                "{name}: {disp:?}"
            );
        }
    }

    #[tokio::test]
    async fn timestamped_mark_splices_inline_time_into_disp_not_raw() {
        // §50.2: a Mark carrying a timestamp splices the local arrival time inline,
        // before the matched pattern, into the display recording — never `.raw`.
        use crate::config::{MarkPosition, MarkTimestamp};
        use crate::core::TimestampConfig;
        use crate::record::{start_display_recording, DisplayFileRecorder};
        let cid = ChannelId::new();
        let raw_path = temp_path("tsmark-raw");
        let disp_path = temp_path("tsmark-disp");
        let raw = RawFileRecorder::create(&raw_path, OverwritePolicy::Refuse, false)
            .await
            .unwrap();
        let disp = DisplayFileRecorder::create(&disp_path, OverwritePolicy::Refuse)
            .await
            .unwrap();
        let mark = MatchAction::Mark {
            timestamp: Some(MarkTimestamp {
                position: MarkPosition::Before,
                style: Default::default(),
                format: TimestampConfig::default(), // HH:MM:SS
                separator: String::new(),
            }),
        };
        // The default Display view is Raw/Native, so the disp render is the bytes
        // verbatim with the timestamp spliced before the '$'.
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_raw_recorder(start_raw_recording(raw, DEFAULT_QUEUE_BUDGET))
            .with_match_rules(&[byte_rule("gga", b"$GPGGA", vec![mark])]);
        p.set_display_recorder(
            DisplayView::default(),
            start_display_recording(disp, DEFAULT_QUEUE_BUDGET),
        );

        p.ingest(bytes_chunk(cid, b"xx$GPGGA,1"));
        let snap = p.snapshot();
        p.finish().await;

        // Raw is byte-exact — no timestamp, no marker.
        assert_eq!(tokio::fs::read(&raw_path).await.unwrap(), b"xx$GPGGA,1");

        // The disp has an inline HH:MM:SS immediately before "$GPGGA".
        let disp_written = tokio::fs::read_to_string(&disp_path).await.unwrap();
        let at = disp_written.find("$GPGGA").expect("GGA rendered");
        let prefix = &disp_written[..at];
        // The 8 chars before "$GPGGA" look like a time (HH:MM:SS).
        let ts = &prefix[prefix.len() - 8..];
        let bytes = ts.as_bytes();
        assert!(
            bytes[2] == b':' && bytes[5] == b':',
            "expected HH:MM:SS, got {ts:?}"
        );

        // The snapshot carries the same inline mark for the live view.
        let mark = snap
            .matches
            .iter()
            .find_map(|m| m.marks.first())
            .expect("mark render in snapshot");
        assert!(mark.before);
        assert_eq!(mark.text, ts);

        let _ = tokio::fs::remove_file(&raw_path).await;
        let _ = tokio::fs::remove_file(&disp_path).await;
    }

    #[tokio::test]
    async fn zda_mark_splices_valid_custom_sentence_and_newline_only_into_display() {
        use crate::config::{MarkPosition, MarkTimestamp, MarkTimestampStyle};
        use crate::core::{zda_sentence, TimestampConfig};
        use crate::record::{start_display_recording, DisplayFileRecorder};

        let cid = ChannelId::new();
        let raw_path = temp_path("zda-mark-raw");
        let disp_path = temp_path("zda-mark-disp");
        let raw = RawFileRecorder::create(&raw_path, OverwritePolicy::Refuse, false)
            .await
            .unwrap();
        let disp = DisplayFileRecorder::create(&disp_path, OverwritePolicy::Refuse)
            .await
            .unwrap();
        let mark = MatchAction::Mark {
            timestamp: Some(MarkTimestamp {
                position: MarkPosition::Before,
                style: MarkTimestampStyle::NmeaZda {
                    talker: "RECEIVER_A".to_string(),
                },
                format: TimestampConfig {
                    include_millis: true,
                    ..Default::default()
                },
                separator: "\r\n".to_string(),
            }),
        };
        let mut pipeline = pipeline(cid, PipelineCapacities::default())
            .with_raw_recorder(start_raw_recording(raw, DEFAULT_QUEUE_BUDGET))
            .with_match_rules(&[byte_rule("zda", b"$GP", vec![mark])]);
        pipeline.set_display_recorder(
            DisplayView::default(),
            start_display_recording(disp, DEFAULT_QUEUE_BUDGET),
        );
        let arrival = ChunkTime {
            monotonic: Instant::now(),
            wall_clock: std::time::UNIX_EPOCH + Duration::from_millis(1_784_282_096_789),
            wall_clock_source: crate::core::ArrivalTimestampSource::PostRead,
        };
        pipeline.ingest(ReceivedData {
            channel_id: cid,
            payload: b"xx$GPGGA,1".to_vec(),
            received_at: arrival,
        });
        let snapshot = pipeline.snapshot();
        pipeline.finish().await;

        assert_eq!(tokio::fs::read(&raw_path).await.unwrap(), b"xx$GPGGA,1");
        let annotation = format!(
            "{}\r\n",
            zda_sentence("RECEIVER_A", arrival.wall_clock, true).unwrap()
        );
        assert_eq!(
            tokio::fs::read_to_string(&disp_path).await.unwrap(),
            format!("xx{annotation}$GPGGA,1")
        );
        let mark = snapshot
            .matches
            .iter()
            .find_map(|matched| matched.marks.first())
            .expect("ZDA mark render in snapshot");
        assert_eq!(mark.text, annotation);
        // A long custom talker is built, not parsed (talker ADR-079): check
        // the checksum over the text instead.
        let sentence = mark.text.trim_end_matches(['\r', '\n']);
        let (body, sum) = sentence[1..].split_once('*').expect("a checksum");
        assert_eq!(
            nmea0183::checksum::from_hex(&format!("*{sum}")),
            Some(nmea0183::checksum::xor(body.as_bytes()))
        );

        let _ = tokio::fs::remove_file(&raw_path).await;
        let _ = tokio::fs::remove_file(&disp_path).await;
    }

    #[tokio::test]
    async fn transport_to_pipeline_queue_is_bounded() {
        // §99: the ingest queue is the bounded backpressure edge; try_send on a
        // full queue is refused rather than growing without bound.
        let (tx, _rx) = tokio::sync::mpsc::channel::<ReceivedData>(2);
        let cid = ChannelId::new();
        assert!(tx.try_send(bytes_chunk(cid, b"1")).is_ok());
        assert!(tx.try_send(bytes_chunk(cid, b"2")).is_ok());
        assert!(tx.try_send(bytes_chunk(cid, b"3")).is_err());
    }

    // ---- core redesign step 3: shared pipeline cases from the comparison
    // (`evidence/step3_comparison_codex/`) that the native suite lacks.

    struct LateFinalize(Option<tokio::sync::oneshot::Receiver<()>>);

    #[async_trait::async_trait]
    impl crate::record::RawRecorder for LateFinalize {
        async fn write_chunk(
            &mut self,
            _chunk: &ReceivedData,
        ) -> Result<(), crate::core::RecordError> {
            Ok(())
        }
        async fn flush(&mut self) -> Result<(), crate::core::RecordError> {
            Ok(())
        }
        async fn finalize(&mut self) -> Result<(), crate::core::RecordError> {
            if let Some(release) = self.0.take() {
                let _ = release.await;
            }
            Err(crate::core::RecordError::Io(std::io::Error::other(
                "the drive went away",
            )))
        }
    }

    /// A20, the part step 3 keeps: a stop that outlives its time limit is
    /// never reported as a clean finalize.
    #[tokio::test(start_paused = true)]
    async fn a20_a_stop_that_times_out_is_not_reported_clean() {
        let cid = ChannelId::new();
        let (_never, held) = tokio::sync::oneshot::channel();
        let recording = start_raw_recording(LateFinalize(Some(held)), DEFAULT_QUEUE_BUDGET);
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_channel_name("GPS")
            .with_raw_recorder(recording);
        p.ingest(bytes_chunk(cid, b"x"));
        p.finish().await;

        assert!(p.finalization_abandoned());
        assert!(p.diagnostics().errors().any(|e| e
            .message
            .starts_with("finalization incomplete on channel GPS")));
        assert!(
            !p.diagnostics()
                .events()
                .any(|e| e.message == "Raw recording stopped"),
            "a stop that did not finish is not a clean stop"
        );
    }

    /// A21: after a Stop and a Record on the same tap, the new recording
    /// begins while the old one is still finalizing. The old one's late
    /// failure is reported, but it is not the new recording's fault.
    #[tokio::test(start_paused = true)]
    async fn a21_a_late_stop_of_the_previous_recording_does_not_fault_the_new_one() {
        let cid = ChannelId::new();
        let path = temp_path("late-retire");
        let (release, held) = tokio::sync::oneshot::channel();
        let old = start_raw_recording(LateFinalize(Some(held)), DEFAULT_QUEUE_BUDGET);
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(64);
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_channel_name("GPS")
            .with_raw_recorder(old)
            .with_recording_settings(raw_settings(&path))
            .with_event_sender(event_tx);
        let mut started = async |p: &mut ChannelPipeline, what: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                p.poll_recorders();
                if std::iter::from_fn(|| event_rx.try_recv().ok())
                    .any(|e| matches!(e, RuntimeEvent::RecordingStarted(_, RecordingTap::Raw)))
                {
                    return;
                }
                assert!(Instant::now() < deadline, "{what} never started");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };

        started(&mut p, "the old recording").await;
        p.set_recording(false, None).await; // the old one retires, detached
        p.set_recording(true, None).await; // the new one begins after the wait
        started(&mut p, "the new recording").await;

        let _ = release.send(()); // the old one's finalize now fails
        let deadline = Instant::now() + Duration::from_secs(5);
        while !p
            .diagnostics()
            .errors()
            .any(|e| e.message.contains("faulted while stopping"))
        {
            assert!(Instant::now() < deadline, "the old stop was never reported");
            p.reap_retired_recordings();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let late: Vec<RuntimeEvent> = std::iter::from_fn(|| event_rx.try_recv().ok()).collect();

        assert!(
            !late
                .iter()
                .any(|e| matches!(e, RuntimeEvent::RecordingFaulted(_, RecordingTap::Raw))),
            "the new recording is not faulted by the old one: {late:?}"
        );
        assert_eq!(p.raw_recording_state(), Some(RecordingState::Enabled));
        p.finish().await;
        let _ = tokio::fs::remove_file(&path).await;
    }

    /// Poll the recorders for `wait`, so any begin a firing started has time
    /// to report.
    async fn poll_for(p: &mut ChannelPipeline, wait: Duration) {
        let until = Instant::now() + wait;
        while Instant::now() < until {
            p.poll_recorders();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn errors_starting(p: &ChannelPipeline, start: &str) -> usize {
        p.diagnostics()
            .errors()
            .filter(|e| e.message.starts_with(start))
            .count()
    }

    fn begin(target: RecordTarget) -> Vec<MatchAction> {
        vec![MatchAction::Record {
            target,
            control: RecordControl::Begin,
        }]
    }

    /// A22 and A23: a byte rule's Begin, firing again and again, does not
    /// retry a recording that could not begin; the user's Record does, and so
    /// does the rule once the user has stopped the recording.
    #[tokio::test]
    async fn a22_a_begin_rule_does_not_retry_a_refused_raw_recording() {
        let cid = ChannelId::new();
        let path = temp_path("rule-refused");
        tokio::fs::write(&path, b"keep").await.unwrap();
        let settings = RawRecordingSettings {
            overwrite: OverwritePolicy::Refuse,
            ..raw_settings(&path)
        };
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_match_rules(&[byte_rule("begin", b"BEGIN", begin(RecordTarget::Raw))])
            .with_recording_settings(settings);
        let refused = |p: &ChannelPipeline| errors_starting(p, "could not begin Raw recording");

        p.ingest(bytes_chunk(cid, b"BEGIN"));
        p.apply_pending_records().await;
        settle(&mut p, "the refusal", |p| refused(p) == 1).await;
        for _ in 0..3 {
            p.ingest(bytes_chunk(cid, b"BEGIN"));
            p.apply_pending_records().await;
        }
        poll_for(&mut p, Duration::from_millis(300)).await;
        assert_eq!(refused(&p), 1, "the rule does not retry it");
        assert_eq!(
            p.snapshot().matches.len(),
            4,
            "every firing is still counted"
        );

        // A23: the user's Record is a retry.
        p.set_recording(true, None).await;
        settle(&mut p, "the user's retry", |p| refused(p) == 2).await;

        // A23: once the user stops it, the rule may begin it again.
        p.set_recording(false, None).await;
        p.ingest(bytes_chunk(cid, b"BEGIN"));
        p.apply_pending_records().await;
        settle(&mut p, "the rule's begin after a stop", |p| refused(p) == 3).await;
        p.finish().await;
        let _ = tokio::fs::remove_file(&path).await;
    }

    /// A22: an Idle rule's Begin with no destination set reports once, however
    /// often it fires; the user's Record reports again.
    #[tokio::test]
    async fn a22_an_idle_begin_rule_reports_a_missing_destination_once() {
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[MatchRule {
            name: "quiet".to_string(),
            condition: MatchCondition::Idle { timeout_ms: 500 },
            actions: begin(RecordTarget::Raw),
            enabled: true,
        }]);
        let missing = |p: &ChannelPipeline| errors_starting(p, "can't begin Raw recording");

        for _ in 0..3 {
            p.ingest(bytes_chunk(cid, b"x"));
            p.evaluate_idle_rules(Instant::now() + Duration::from_millis(600));
            p.apply_pending_records().await;
        }
        assert_eq!(p.snapshot().matches.len(), 3, "every firing is counted");
        assert_eq!(missing(&p), 1);

        p.set_recording(true, None).await;
        assert_eq!(missing(&p), 2, "the user's Record reports it again");
    }

    /// A22: the same for a byte rule beginning a Display recording.
    #[tokio::test]
    async fn a22_a_display_begin_rule_reports_a_missing_destination_once() {
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[byte_rule(
            "begin",
            b"BEGIN",
            begin(RecordTarget::Display),
        )]);
        let missing = |p: &ChannelPipeline| errors_starting(p, "can't begin Display recording");

        for _ in 0..3 {
            p.ingest(bytes_chunk(cid, b"BEGIN"));
            p.apply_pending_records().await;
        }
        assert_eq!(p.snapshot().matches.len(), 3, "every firing is counted");
        assert_eq!(missing(&p), 1);

        p.set_display_recording(true, None).await;
        assert_eq!(missing(&p), 2, "the user's Record reports it again");
    }

    #[test]
    fn x04_incomplete_evidence_survives_into_the_exported_summary() {
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default()).with_channel_name("comparison");
        p.note_recorder_report(
            RecordingTap::Raw,
            RecorderReport::MissingNotices { total: 3 },
        );
        let snapshot = p.snapshot();
        let now = std::time::SystemTime::now();
        let summary = crate::runtime::run_summary::ListenerRunSummary::completed(
            crate::runtime::run_summary::RunId::mint(),
            cid,
            "comparison".into(),
            "udp".into(),
            now,
            now,
            Duration::ZERO,
            crate::runtime::run_summary::RunEndReason::StopRequested,
            Some(&snapshot),
            true,
        );
        assert!(
            summary
                .to_report_text()
                .contains("incomplete_recording_evidence=true"),
            "lost evidence must survive without relying on the event log: {}",
            summary.to_report_text()
        );
    }

    #[test]
    fn a30_new_report_details_reach_the_real_event_log_once() {
        let text = crate::diagnostics::test_support::capture(|| {
            let mut p = pipeline(ChannelId::new(), PipelineCapacities::default())
                .with_channel_name("comparison");
            p.note_recorder_report(
                RecordingTap::Raw,
                RecorderReport::GapDetail {
                    reason: crate::core::GapReason::WriteFailed,
                    detail: "shared close failure detail".into(),
                },
            );
            p.note_recorder_report(
                RecordingTap::Raw,
                RecorderReport::GapEndedByRefusal {
                    reason: crate::core::GapReason::DestinationMissing,
                    start: Some(StreamPos {
                        offset: 50,
                        at: std::time::SystemTime::now(),
                    }),
                },
            );
            p.note_recorder_report(
                RecordingTap::Display,
                RecorderReport::MissingNotices { total: 3 },
            );
        });
        assert_eq!(
            text.matches("shared close failure detail").count(),
            1,
            "{text}"
        );
        assert_eq!(
            text.lines()
                .filter(|line| line.contains("comparison")
                    && line.contains("first affected stream offset: Some(50)"))
                .count(),
            1,
            "{text}"
        );
        assert_eq!(
            text.lines()
                .filter(|line| line.contains("comparison")
                    && line.contains("incomplete")
                    && line.contains("3 notices lost"))
                .count(),
            1,
            "{text}"
        );
    }
}

/// Step 11 (ADR-102): one annotated stream. The view and the Display
/// recording take bytes only once they are released, so a Mark lands in the
/// same place in both, however the input was split into reads.
#[cfg(test)]
mod placement_tests {
    use super::*;
    use crate::config::{MarkTimestamp, MatchCondition};
    use crate::core::TimestampConfig;
    use crate::record::{start_display_recording, start_raw_recording, DisplayRecorder};
    use proptest::prelude::*;
    use std::sync::Mutex;
    use std::time::SystemTime;

    /// Every write a Display recording was given, with its arrival time.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<Write>>>);

    /// One write: its text and its arrival time.
    type Write = (String, Option<SystemTime>);

    impl Captured {
        fn text(&self) -> String {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|(t, _)| t.as_str())
                .collect()
        }
        fn writes(&self) -> Vec<Write> {
            self.0.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl DisplayRecorder for Captured {
        async fn write_rendered(
            &mut self,
            output: &RenderedOutput,
        ) -> Result<(), crate::core::RecordError> {
            self.0
                .lock()
                .unwrap()
                .push((output.text.clone(), output.timestamp.map(|t| t.wall_clock)));
            Ok(())
        }
        async fn flush(&mut self) -> Result<(), crate::core::RecordError> {
            Ok(())
        }
        async fn finalize(&mut self) -> Result<(), crate::core::RecordError> {
            Ok(())
        }
    }

    /// The bytes a Raw recording was given.
    #[derive(Clone, Default)]
    struct RawCaptured(Arc<Mutex<Vec<u8>>>);

    #[async_trait::async_trait]
    impl crate::record::RawRecorder for RawCaptured {
        async fn write_chunk(
            &mut self,
            chunk: &ReceivedData,
        ) -> Result<(), crate::core::RecordError> {
            self.0.lock().unwrap().extend_from_slice(&chunk.payload);
            Ok(())
        }
        async fn flush(&mut self) -> Result<(), crate::core::RecordError> {
            Ok(())
        }
        async fn finalize(&mut self) -> Result<(), crate::core::RecordError> {
            Ok(())
        }
    }

    fn rule(name: &str, pattern: &[u8], actions: Vec<MatchAction>) -> MatchRule {
        MatchRule {
            name: name.to_owned(),
            condition: MatchCondition::BytePattern {
                pattern: pattern.to_vec(),
            },
            actions,
            enabled: true,
        }
    }

    fn timestamp(position: MarkPosition) -> MatchAction {
        MatchAction::Mark {
            timestamp: Some(MarkTimestamp {
                position,
                style: Default::default(),
                format: TimestampConfig::default(),
                separator: "|".to_owned(),
            }),
        }
    }

    fn marker() -> MatchAction {
        MatchAction::Mark { timestamp: None }
    }

    fn read(cid: ChannelId, bytes: &[u8], at: ChunkTime) -> ReceivedData {
        ReceivedData {
            channel_id: cid,
            payload: bytes.to_vec(),
            received_at: at,
        }
    }

    /// A pipeline with `rules` and a Display recording captured in memory.
    fn recorded(cid: ChannelId, rules: &[MatchRule]) -> (ChannelPipeline, Captured) {
        let captured = Captured::default();
        let mut p = ChannelPipeline::new(
            cid,
            PipelineCapacities::default(),
            crate::record::physical::test_run(),
        )
        .with_match_rules(rules);
        p.set_display_recorder(
            DisplayView::default(),
            start_display_recording(captured.clone(), DEFAULT_QUEUE_BUDGET),
        );
        (p, captured)
    }

    /// What the view shows: its bytes with their marks, rendered as the
    /// Display recording renders them.
    fn view_text(p: &ChannelPipeline) -> String {
        let delta = p.stream_delta(0);
        let mut marks = delta.marks.clone();
        marks.sort_by_key(|m| m.offset);
        let annotations: Vec<RenderAnnotation> = marks
            .iter()
            .map(|m| RenderAnnotation {
                offset: (m.offset - delta.base_offset) as usize,
                placement: if m.before {
                    AnnotationPlacement::Before
                } else {
                    AnnotationPlacement::After
                },
                text: m.text.clone(),
            })
            .collect();
        let mut renderer = StreamRenderer::new(DisplayView::default());
        let mut text = renderer.render_chunk(&delta.bytes, &annotations);
        text.push_str(&renderer.finish());
        text
    }

    /// Feed `stream` in reads of the given sizes (the last size repeats),
    /// all arriving at `at`, and end the run: what the Display recording
    /// and the view hold.
    async fn split_run(
        rules: &[MatchRule],
        stream: &[u8],
        sizes: &[usize],
        at: ChunkTime,
    ) -> (String, String) {
        let cid = ChannelId::new();
        let (mut p, captured) = recorded(cid, rules);
        let mut rest = stream;
        let mut i = 0;
        while !rest.is_empty() {
            let size = sizes.get(i).or(sizes.last()).copied().unwrap_or(1).max(1);
            let (now, later) = rest.split_at(size.min(rest.len()));
            p.ingest(read(cid, now, at));
            p.apply_pending_records().await;
            rest = later;
            i += 1;
        }
        p.finish().await;
        (captured.text(), view_text(&p))
    }

    // Both recorders are in memory. The idle instant and each arrival
    // are fixed, so only read boundaries differ between executions.
    async fn integrated_partition_run(
        input: &[u8],
        sizes: &[usize],
        at: ChunkTime,
    ) -> (Vec<u8>, String, Vec<Option<u64>>) {
        let cid = ChannelId::new();
        let raw = RawCaptured::default();
        let rules = [
            rule("short", b"A", vec![timestamp(MarkPosition::After)]),
            rule("long", b"ABC", vec![timestamp(MarkPosition::After)]),
            MatchRule {
                name: "quiet".into(),
                condition: MatchCondition::Idle { timeout_ms: 100 },
                actions: vec![marker()],
                enabled: true,
            },
            rule(
                "stop",
                b"X",
                vec![MatchAction::Record {
                    target: RecordTarget::Both,
                    control: RecordControl::Stop,
                }],
            ),
        ];
        let (p, captured) = recorded(cid, &rules);
        let mut p = p.with_raw_recorder(start_raw_recording(raw.clone(), DEFAULT_QUEUE_BUDGET));
        for (index, part) in [input, &b"Xtail"[..]].into_iter().enumerate() {
            let mut rest = part;
            let mut times = at;
            if index == 1 {
                p.evaluate_idle_rules(at.monotonic + Duration::from_millis(200));
                times.monotonic += Duration::from_millis(250);
            }
            for n in sizes.iter().cycle() {
                if rest.is_empty() {
                    break;
                }
                let (chunk, next) = rest.split_at((*n).min(rest.len()));
                p.ingest(read(cid, chunk, times));
                p.apply_pending_records().await;
                rest = next;
            }
        }
        assert!(p.raw_recording_state().is_none() && p.display_recording_state().is_none());
        p.finish().await;
        let bytes = raw.0.lock().unwrap().clone();
        assert_eq!(bytes, [input, b"X"].concat());
        let disp = captured.text();
        assert!(disp.contains("MARK") && disp.ends_with('X'), "{disp:?}");
        (
            bytes,
            disp,
            p.recent_matches.iter().map(|m| m.byte_offset).collect(),
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(if cfg!(debug_assertions) { 48 } else { 1024 }))]
        #[test]
        fn integrated_partition_idle_and_stop(
            data in proptest::collection::vec(prop::sample::select(b"ABC\t1".to_vec()),0..40),
            sizes in proptest::collection::vec(1usize..6,1..18)
        ){
            let at=ChunkTime::now();
            let input=[b"ABC".as_slice(),&data,"é".as_bytes()].concat();
            let baseline=block_on(integrated_partition_run(&input,&[128],at));
            let split=block_on(integrated_partition_run(&input,&sizes,at));
            prop_assert_eq!(baseline,split);
        }
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Test 1: for any split into reads, the Display recording holds what
        /// one whole read gives it, and the view shows the same text.
        #[test]
        fn any_split_places_every_annotation_as_one_read_does(
            stream in proptest::collection::vec(prop::sample::select(b"$GAx\n".to_vec()), 0..48),
            rules in proptest::collection::vec(
                (proptest::collection::vec(prop::sample::select(b"$GA".to_vec()), 1..4), 0u8..3),
                1..4,
            ),
            sizes in proptest::collection::vec(1usize..6, 1..24),
        ) {
            let rules: Vec<MatchRule> = rules
                .iter()
                .enumerate()
                .map(|(i, (pattern, kind))| {
                    let action = match kind {
                        0 => timestamp(MarkPosition::Before),
                        1 => timestamp(MarkPosition::After),
                        _ => marker(),
                    };
                    rule(&format!("r{i}"), pattern, vec![action])
                })
                .collect();
            let at = ChunkTime::now();
            let (whole, _) = block_on(split_run(&rules, &stream, &[stream.len().max(1)], at));
            let (disp, view) = block_on(split_run(&rules, &stream, &sizes, at));
            prop_assert_eq!(&disp, &whole, "the split moved an annotation");
            prop_assert_eq!(&view, &disp, "the view and the .disp differ");
        }
    }

    /// Test 2 (LR-1): a Before timestamp on a match split across reads is in
    /// the `.disp` where the view shows it, before the match's first byte.
    #[tokio::test]
    async fn a_before_timestamp_on_a_split_match_is_in_the_disp() {
        let rules = [rule(
            "gga",
            b"$GPGGA",
            vec![timestamp(MarkPosition::Before)],
        )];
        let at = ChunkTime::now();
        let (disp, view) = split_run(&rules, b"x$GPGGA,1\n", &[5, 5], at).await;
        let (whole, _) = split_run(&rules, b"x$GPGGA,1\n", &[10], at).await;
        assert_eq!(disp, whole);
        assert_eq!(view, disp);
        assert!(
            disp.starts_with('x') && disp.contains("|$GPGGA"),
            "{disp:?}"
        );
    }

    /// Test 3: a match whose first bytes were released before it completed
    /// puts its Before timestamp at the start of the read that completed
    /// it: released at the hold's time limit, by a Pause, or by a quiet-time
    /// firing.
    #[tokio::test]
    async fn a_match_released_early_is_marked_where_it_completed() {
        let gga = rule("gga", b"$GPGGA", vec![timestamp(MarkPosition::Before)]);

        // The time limit.
        let cid = ChannelId::new();
        let (mut p, captured) = recorded(cid, std::slice::from_ref(&gga));
        let first = ChunkTime::now();
        p.ingest(read(cid, b"$GPG", first));
        assert_eq!(
            p.release_deadline(),
            Some(first.monotonic + super::super::release::HOLD_LIMIT)
        );
        p.release_held();
        p.ingest(read(cid, b"GA", ChunkTime::now()));
        p.finish().await;
        let disp = captured.text();
        assert!(
            disp.starts_with("$GPG") && disp.ends_with("|GA"),
            "{disp:?}"
        );
        assert_eq!(view_text(&p), disp);

        // A Pause.
        let pause = rule("pause", b"x", vec![MatchAction::PauseDisplay {}]);
        let (mut p, captured) = recorded(cid, &[pause, gga.clone()]);
        p.ingest(read(cid, b"x$GPG", ChunkTime::now()));
        p.ingest(read(cid, b"GA", ChunkTime::now()));
        p.finish().await;
        let disp = captured.text();
        assert!(
            disp.starts_with("x$GPG") && disp.ends_with("|GA"),
            "{disp:?}"
        );

        // A quiet-time firing, whose marker line follows the held bytes.
        let quiet = MatchRule {
            name: "quiet".to_owned(),
            condition: MatchCondition::Idle { timeout_ms: 100 },
            actions: vec![marker()],
            enabled: true,
        };
        let (mut p, captured) = recorded(cid, &[quiet, gga]);
        p.ingest(read(cid, b"$GPG", ChunkTime::now()));
        p.evaluate_idle_rules(Instant::now() + Duration::from_secs(1));
        p.ingest(read(cid, b"GA", ChunkTime::now()));
        p.finish().await;
        let disp = captured.text();
        let line = disp.find("MARK").expect("the quiet-time line");
        assert!(disp.starts_with("$GPG") && line > 4, "{disp:?}");
        assert!(disp.ends_with("|GA"), "{disp:?}");
    }

    /// Test 4: nothing is held forever. Held bytes are not shown until
    /// released, the run loop releases them by their time limit, and the
    /// end of the run writes them.
    #[tokio::test]
    async fn held_bytes_are_released_by_the_limit_and_by_the_end_of_the_run() {
        let rules = [rule(
            "gga",
            b"$GPGGA",
            vec![timestamp(MarkPosition::Before)],
        )];
        let cid = ChannelId::new();
        let (mut p, captured) = recorded(cid, &rules);
        p.ingest(read(cid, b"ab$GP", ChunkTime::now()));
        assert_eq!(
            &p.stream_delta(0).bytes[..],
            b"ab",
            "the possible start waits"
        );
        assert!(p.release_deadline().is_some());
        p.release_held();
        assert_eq!(&p.stream_delta(0).bytes[..], b"ab$GP");
        assert_eq!(p.release_deadline(), None);

        p.ingest(read(cid, b"x$G", ChunkTime::now()));
        p.finish().await;
        assert_eq!(captured.text(), "ab$GPx$G", "the end of the run lets go");
    }

    /// Test 4, through the run loop: a held byte reaches the view within
    /// the time limit, with no further read to release it.
    #[tokio::test]
    async fn the_run_loop_releases_held_bytes_at_their_time_limit() {
        let rules = [rule(
            "gga",
            b"$GPGGA",
            vec![timestamp(MarkPosition::Before)],
        )];
        let cid = ChannelId::new();
        let p = ChannelPipeline::new(
            cid,
            PipelineCapacities::default(),
            crate::record::physical::test_run(),
        )
        .with_match_rules(&rules);
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let (req_tx, req_rx) = tokio::sync::mpsc::channel(4);
        let (_notice_tx, notice_rx) = tokio::sync::mpsc::channel(4);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_channel(rx, req_rx, notice_rx, p, cancel.clone()));
        tx.send(read(cid, b"$GP", ChunkTime::now())).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let (reply, answer) = tokio::sync::oneshot::channel();
            req_tx
                .send(PipelineRequest::StreamDelta { since: 0, reply })
                .await
                .unwrap();
            if &answer.await.unwrap().bytes[..] == b"$GP" {
                break;
            }
            assert!(Instant::now() < deadline, "never released");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cancel.cancel();
        let _ = task.await;
    }

    /// Test 5 (LR-5): marks travel with their bytes, so every timestamp the
    /// view still holds bytes for reaches it, not just the newest 256.
    #[tokio::test]
    async fn every_mark_the_view_holds_bytes_for_is_sent_with_them() {
        let rules = [rule(
            "gga",
            b"$GPGGA",
            vec![timestamp(MarkPosition::Before)],
        )];
        let cid = ChannelId::new();
        let (mut p, _) = recorded(cid, &rules);
        for _ in 0..1000 {
            p.ingest(read(cid, b"$GPGGA\n", ChunkTime::now()));
        }
        assert_eq!(p.stream_delta(0).marks.len(), 1000);
        p.finish().await;
    }

    /// Test 6 (LR-7): a mark on the byte just after a Display Stop trigger
    /// is not written at the end of the stopped `.disp`.
    #[tokio::test]
    async fn a_mark_after_a_stop_trigger_is_not_in_the_stopped_disp() {
        let stop = rule(
            "stop",
            b"END",
            vec![MatchAction::Record {
                target: RecordTarget::Display,
                control: RecordControl::Stop,
            }],
        );
        let dollar = rule("dollar", b"$", vec![timestamp(MarkPosition::Before)]);
        let cid = ChannelId::new();
        let (mut p, captured) = recorded(cid, &[stop, dollar]);
        p.ingest(read(cid, b"a END$GPGGA", ChunkTime::now()));
        p.apply_pending_records().await;
        p.finish().await;
        assert_eq!(captured.text(), "a END");
    }

    /// Test 7: released bytes keep their own arrival time, so a rotating
    /// recording files them in the period they arrived in.
    #[tokio::test]
    async fn held_bytes_keep_the_arrival_time_of_their_read() {
        let rules = [rule(
            "gga",
            b"$GPGGA",
            vec![timestamp(MarkPosition::Before)],
        )];
        let cid = ChannelId::new();
        let (mut p, captured) = recorded(cid, &rules);
        let first = ChunkTime::now();
        let mut second = ChunkTime::now();
        second.wall_clock = first.wall_clock + Duration::from_secs(3600);
        p.ingest(read(cid, b"$GP", first));
        p.ingest(read(cid, b"GGA", second));
        p.finish().await;
        let writes = captured.writes();
        assert!(writes[0].0.ends_with("|$GP"), "{writes:?}");
        assert_eq!(writes[0].1, Some(first.wall_clock));
        assert_eq!(writes[1], ("GGA".to_owned(), Some(second.wall_clock)));
    }

    /// Test 7, when the read that releases the held bytes also drives the
    /// Display recording: the held bytes still keep their own arrival time,
    /// on either side of the Stop.
    #[tokio::test]
    async fn held_bytes_keep_their_arrival_when_the_next_read_stops_the_recording() {
        let rules = [
            rule("gga", b"$GPGGA", vec![marker()]),
            rule(
                "end",
                b"END",
                vec![MatchAction::Record {
                    target: RecordTarget::Display,
                    control: RecordControl::Stop,
                }],
            ),
        ];
        let cid = ChannelId::new();
        let (mut p, captured) = recorded(cid, &rules);
        let first = ChunkTime::now();
        let mut second = first;
        second.wall_clock = first.wall_clock + Duration::from_secs(3600);
        p.ingest(read(cid, b"$GP", first));
        p.ingest(read(cid, b"GGA END", second));
        p.apply_pending_records().await;
        p.finish().await;
        let writes = captured.writes();
        let held = writes.iter().find(|(text, _)| text.contains("$GP"));
        assert_eq!(
            held.map(|w| w.1),
            Some(Some(first.wall_clock)),
            "{writes:?}"
        );
        assert!(
            writes
                .iter()
                .filter(|(text, _)| text.contains("GGA"))
                .all(|w| w.1 == Some(second.wall_clock)),
            "{writes:?}"
        );
        assert!(captured.text().ends_with("$GPGGA END"), "{writes:?}");
    }

    #[tokio::test]
    async fn lc13_idle_breaks_reset_columns_and_keep_pending_characters() {
        use crate::display::DisplayMode::{Hex, Rendered};
        for (mode, before, after, expected) in [
            (Hex, &b"A"[..], &b"B"[..], "41\nM\n42"),
            (Rendered, b"A", b"\tB", "A\nM\n        B"),
            (Rendered, b"\xe2", b"\x82\xac", "\nM\n€"),
        ] {
            let cid = ChannelId::new();
            let captured = Captured::default();
            let raw = RawCaptured::default();
            let mut p = ChannelPipeline::new(
                cid,
                PipelineCapacities::default(),
                crate::record::physical::test_run(),
            )
            .with_raw_recorder(start_raw_recording(raw.clone(), DEFAULT_QUEUE_BUDGET));
            p.set_display_recorder(
                DisplayView {
                    mode,
                    ..Default::default()
                },
                start_display_recording(captured.clone(), DEFAULT_QUEUE_BUDGET),
            );
            p.write_mark("\nM\n");
            p.write_mark("\nM\n");
            p.ingest(read(cid, before, ChunkTime::now()));
            p.write_mark("\nM\n");
            p.ingest(read(cid, after, ChunkTime::now()));
            p.finish().await;
            assert_eq!(captured.text(), format!("\nM\n\nM\n{expected}"));
            assert_eq!(*raw.0.lock().unwrap(), [before, after].concat());
        }
    }

    /// Test 8: the `.raw` never waits, and an After timestamp never holds
    /// anything back.
    #[tokio::test]
    async fn the_raw_and_an_after_timestamp_are_never_held() {
        let cid = ChannelId::new();
        let raw = RawCaptured::default();
        let rules = [rule(
            "gga",
            b"$GPGGA",
            vec![timestamp(MarkPosition::Before)],
        )];
        let mut p = ChannelPipeline::new(
            cid,
            PipelineCapacities::default(),
            crate::record::physical::test_run(),
        )
        .with_match_rules(&rules)
        .with_raw_recorder(start_raw_recording(raw.clone(), DEFAULT_QUEUE_BUDGET));
        p.ingest(read(cid, b"x$G", ChunkTime::now()));
        p.ingest(read(cid, b"PGGA", ChunkTime::now()));
        p.finish().await;
        assert_eq!(&raw.0.lock().unwrap()[..], b"x$GPGGA");

        let rules = [rule("gga", b"$GPGGA", vec![timestamp(MarkPosition::After)])];
        let (mut p, _) = recorded(cid, &rules);
        p.ingest(read(cid, b"x$G", ChunkTime::now()));
        assert_eq!(&p.stream_delta(0).bytes[..], b"x$G");
        assert_eq!(p.release_deadline(), None);
        p.finish().await;
    }
}
