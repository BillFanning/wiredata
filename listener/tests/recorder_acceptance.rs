//! Core redesign step 3: the recorder's acceptance cases
//! (`evidence/core_redesign_step3/`, its amendments first), as reconciled in
//! the step 3 comparison (`evidence/step3_comparison_codex/`). They use only
//! the recorder's public surface — [`start_recording`], the [`Recording`]
//! handle, its reports and its [`Accounts`] — so they hold whatever its
//! internals become.
//!
//! The fixtures script the file below the recorder one operation at a time:
//! an open, a gap line, a write, a flush, a finalize. Each can succeed, fail,
//! keep part of a write and then fail, or wait until the case releases it, so
//! every case reaches its failure without a busy disk or a real-time sleep.
//! Time is Tokio's paused clock: `sleep(d)` in a case lets exactly `d` of
//! recorder time pass, and waiting for the recorder otherwise lets none pass.

#![allow(clippy::disallowed_methods)] // a test spawns tasks freely

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{sleep, Instant};

use listener::core::{
    ArrivalTimestampSource, ChannelId, ChunkTime, GapReason, RecordError, RecordingState,
};
use listener::record::controller::{
    start_recording, Accounts, Finalized, OpenError, OpenKind, OpenRequest, RecorderReport,
    Recording, SegmentSource, StreamPos, Timings, DEFAULT_QUEUE_BUDGET, PER_ITEM_OVERHEAD,
};
use listener::record::{GapMark, RecorderWriter};
use listener::transport::ReceivedData;

type Item = Arc<ReceivedData>;

// ---- the scripted file ----

/// A file operation the recorder asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Open,
    MarkGap,
    Write,
    Flush,
    Finalize,
}

/// One operation the recorder asked for, in the order it asked.
#[derive(Clone, Debug)]
struct Op {
    kind: Kind,
    /// The open attempt that made the segment, counted from 1. An open's is
    /// its own attempt.
    segment: u32,
    /// What an open was for, and the period it asked for.
    open: Option<(OpenKind, Option<String>)>,
    /// The stream offset of the item a write carried, or where a gap line
    /// says recording resumed.
    offset: Option<u64>,
    /// When it began, on the paused clock.
    at: Instant,
    outcome: Outcome,
    completed: bool,
}

/// How a scripted operation ends.
#[derive(Clone, Copy, Debug)]
enum Outcome {
    Ok,
    /// Fails, having written nothing.
    Fail,
    /// A write keeps its first `n` bytes, then fails.
    Prefix(usize),
    /// A write keeps every byte, then fails: the raw file took the bytes and
    /// its index did not.
    AllThenFail,
    /// An open fails in a way that may work later.
    Retry(GapReason),
    /// An open fails in a way retrying cannot fix.
    Terminal,
}

/// What one operation does: how it ends, whether it first waits for the case
/// to release it, and how long it takes.
#[derive(Clone, Copy, Debug)]
struct Plan {
    outcome: Outcome,
    hold: bool,
    takes: Duration,
}

impl Plan {
    fn ends(outcome: Outcome) -> Self {
        Self {
            outcome,
            hold: false,
            takes: Duration::ZERO,
        }
    }

    fn fail() -> Self {
        Self::ends(Outcome::Fail)
    }

    /// Wait for [`Io::release`], then succeed.
    fn hold() -> Self {
        Self::hold_then(Outcome::Ok)
    }

    /// Wait for [`Io::release`], then end with `outcome`.
    fn hold_then(outcome: Outcome) -> Self {
        Self {
            hold: true,
            ..Self::ends(outcome)
        }
    }

    fn takes(takes: Duration) -> Self {
        Self {
            takes,
            ..Self::ends(Outcome::Ok)
        }
    }
}

/// Which operations a plan applies to.
struct Rule {
    kind: Kind,
    /// Only this segment's operations, when set.
    segment: Option<u32>,
    /// Only the nth operation of this kind (in the segment, when one is
    /// set), counted from 1; every one, when not.
    nth: Option<usize>,
    plan: Plan,
}

/// The bytes one segment holds.
#[derive(Clone, Debug, Default)]
struct File {
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Script {
    ops: Vec<Op>,
    rules: Vec<Rule>,
    opens: u32,
    files: HashMap<u32, File>,
    /// The operation waiting for the case to release it.
    held: Option<(Kind, oneshot::Sender<()>)>,
    /// Each offered item's stream offset, by the item's address: a writer
    /// sees only the item.
    offsets: HashMap<usize, u64>,
}

/// The scripted file system, shared by the source, its writers and the case.
#[derive(Clone, Default)]
struct Io(Arc<Mutex<Script>>);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Io {
    fn new() -> Self {
        Self::default()
    }

    fn script(&self) -> std::sync::MutexGuard<'_, Script> {
        lock(&self.0)
    }

    /// The `nth` operation of `kind`, counted from 1 across the recording.
    fn on(&self, kind: Kind, nth: usize, plan: Plan) {
        self.script().rules.push(Rule {
            kind,
            segment: None,
            nth: Some(nth),
            plan,
        });
    }

    /// The `nth` operation of `kind` in `segment`.
    fn on_segment(&self, kind: Kind, segment: u32, nth: usize, plan: Plan) {
        self.script().rules.push(Rule {
            kind,
            segment: Some(segment),
            nth: Some(nth),
            plan,
        });
    }

    /// Every operation of `kind` that no narrower rule covers.
    fn always(&self, kind: Kind, plan: Plan) {
        self.script().rules.push(Rule {
            kind,
            segment: None,
            nth: None,
            plan,
        });
    }

    /// Run one operation: log it, then end it as planned.
    async fn run(
        &self,
        kind: Kind,
        segment: u32,
        open: Option<(OpenKind, Option<String>)>,
        offset: Option<u64>,
    ) -> Outcome {
        let plan = {
            let mut script = self.script();
            let overall = script.ops.iter().filter(|op| op.kind == kind).count() + 1;
            let in_segment = script
                .ops
                .iter()
                .filter(|op| op.kind == kind && op.segment == segment)
                .count()
                + 1;
            let matches = |rule: &&Rule| {
                rule.kind == kind
                    && rule.segment.is_none_or(|s| s == segment)
                    && rule.nth.is_none_or(|nth| {
                        nth == if rule.segment.is_some() {
                            in_segment
                        } else {
                            overall
                        }
                    })
            };
            // A rule naming one operation wins over one covering every one.
            let plan = script
                .rules
                .iter()
                .filter(|rule| rule.nth.is_some())
                .find(matches)
                .or_else(|| {
                    script
                        .rules
                        .iter()
                        .filter(|rule| rule.nth.is_none())
                        .find(matches)
                })
                .map_or(Plan::ends(Outcome::Ok), |rule| rule.plan);
            script.ops.push(Op {
                kind,
                segment,
                open,
                offset,
                at: Instant::now(),
                outcome: plan.outcome,
                completed: false,
            });
            plan
        };
        if !plan.takes.is_zero() {
            sleep(plan.takes).await;
        }
        if plan.hold {
            let (release, released) = oneshot::channel();
            self.script().held = Some((kind, release));
            let _ = released.await;
        }
        self.script().ops.last_mut().unwrap().completed = true;
        plan.outcome
    }

    /// Let the held operation finish as planned.
    fn release(&self) {
        let (_, release) = self
            .script()
            .held
            .take()
            .expect("an operation is waiting to be released");
        let _ = release.send(());
    }

    fn held(&self) -> Option<Kind> {
        self.script().held.as_ref().map(|(kind, _)| *kind)
    }

    fn ops(&self) -> Vec<Op> {
        self.script().ops.clone()
    }

    fn count(&self, kind: Kind) -> usize {
        self.script()
            .ops
            .iter()
            .filter(|op| op.kind == kind)
            .count()
    }

    /// Why each open was asked for, in order.
    fn open_kinds(&self) -> Vec<OpenKind> {
        self.ops()
            .iter()
            .filter_map(|op| op.open.as_ref().map(|(kind, _)| *kind))
            .collect()
    }

    /// The wait before each open after the first, in whole seconds.
    fn open_waits(&self) -> Vec<u64> {
        let at: Vec<Instant> = self
            .ops()
            .iter()
            .filter(|op| op.kind == Kind::Open)
            .map(|op| op.at)
            .collect();
        at.windows(2)
            .map(|pair| (pair[1].duration_since(pair[0]).as_millis() as u64 + 500) / 1000)
            .collect()
    }

    /// The operations on `segment`, its open first.
    fn kinds_in(&self, segment: u32) -> Vec<Kind> {
        self.ops()
            .iter()
            .filter(|op| op.segment == segment)
            .map(|op| op.kind)
            .collect()
    }

    /// The offsets of the items each opened segment was asked to write.
    fn writes(&self) -> Vec<Vec<u64>> {
        let script = self.script();
        let mut segments: Vec<u32> = script.files.keys().copied().collect();
        segments.sort_unstable();
        segments
            .iter()
            .map(|segment| {
                script
                    .ops
                    .iter()
                    .filter(|op| op.kind == Kind::Write && op.segment == *segment)
                    .filter_map(|op| op.offset)
                    .collect()
            })
            .collect()
    }

    /// The bytes `segment` holds.
    fn file_len(&self, segment: u32) -> usize {
        self.script()
            .files
            .get(&segment)
            .map_or(0, |file| file.bytes.len())
    }

    fn name(&self, item: &Item, offset: u64) {
        self.script()
            .offsets
            .insert(Arc::as_ptr(item) as usize, offset);
    }

    fn offset_of(&self, item: &Item) -> Option<u64> {
        self.script()
            .offsets
            .get(&(Arc::as_ptr(item) as usize))
            .copied()
    }
}

fn scripted_error(what: &str) -> RecordError {
    RecordError::Io(std::io::Error::other(format!("scripted: {what}")))
}

struct Writer {
    io: Io,
    segment: u32,
    path: PathBuf,
}

#[async_trait::async_trait]
impl RecorderWriter<Item> for Writer {
    async fn write(&mut self, item: &Item) -> Result<(), RecordError> {
        let offset = self.io.offset_of(item);
        let outcome = self.io.run(Kind::Write, self.segment, None, offset).await;
        let kept = match outcome {
            Outcome::Ok | Outcome::AllThenFail => item.payload.len(),
            Outcome::Prefix(n) => n.min(item.payload.len()),
            _ => 0,
        };
        self.io
            .script()
            .files
            .entry(self.segment)
            .or_default()
            .bytes
            .extend_from_slice(&item.payload[..kept]);
        match outcome {
            Outcome::Ok => Ok(()),
            _ => Err(scripted_error("the write failed")),
        }
    }

    async fn flush(&mut self) -> Result<(), RecordError> {
        match self.io.run(Kind::Flush, self.segment, None, None).await {
            Outcome::Ok => Ok(()),
            _ => Err(scripted_error("the flush failed")),
        }
    }

    async fn mark_gap(&mut self, gap: &GapMark) -> Result<(), RecordError> {
        match self
            .io
            .run(Kind::MarkGap, self.segment, None, Some(gap.end.offset))
            .await
        {
            Outcome::Ok => Ok(()),
            _ => Err(scripted_error("the gap line failed")),
        }
    }

    async fn finalize(&mut self) -> Result<(), RecordError> {
        match self.io.run(Kind::Finalize, self.segment, None, None).await {
            Outcome::Ok => Ok(()),
            _ => Err(scripted_error("the final write failed")),
        }
    }

    fn bytes_written(&self) -> u64 {
        self.io.file_len(self.segment) as u64
    }

    fn path(&self) -> Option<&std::path::Path> {
        Some(&self.path)
    }
}

/// Opens scripted segments.
struct Source {
    io: Io,
    cap: Option<u64>,
    period: Option<fn(SystemTime) -> Option<String>>,
}

impl Source {
    fn new(io: &Io) -> Self {
        Self {
            io: io.clone(),
            cap: None,
            period: None,
        }
    }

    fn capped(mut self, cap: u64) -> Self {
        self.cap = Some(cap);
        self
    }

    fn rotating(mut self, period: fn(SystemTime) -> Option<String>) -> Self {
        self.period = Some(period);
        self
    }
}

#[async_trait::async_trait]
impl SegmentSource<Item> for Source {
    fn period_of(&self, at: SystemTime) -> Option<String> {
        self.period.and_then(|period| period(at))
    }

    fn size_cap(&self) -> Option<u64> {
        self.cap
    }

    async fn open(
        &mut self,
        request: OpenRequest,
    ) -> Result<Box<dyn RecorderWriter<Item>>, OpenError> {
        let segment = {
            let mut script = self.io.script();
            script.opens += 1;
            script.opens
        };
        let outcome = self
            .io
            .run(
                Kind::Open,
                segment,
                Some((request.kind, request.period)),
                None,
            )
            .await;
        match outcome {
            Outcome::Ok => {
                self.io.script().files.insert(segment, File::default());
                Ok(Box::new(Writer {
                    io: self.io.clone(),
                    segment,
                    path: PathBuf::from(format!("segment-{segment}")),
                }))
            }
            Outcome::Retry(reason) => Err(OpenError::Retry {
                reason,
                error: scripted_error("the open failed"),
            }),
            Outcome::Terminal => Err(OpenError::Terminal(scripted_error("the open is refused"))),
            Outcome::Fail | Outcome::Prefix(_) | Outcome::AllThenFail => Err(OpenError::Retry {
                reason: GapReason::OpenFailed,
                error: scripted_error("the open failed"),
            }),
        }
    }
}

// ---- the recording under test ----

/// Item times are far in the future, so a period chosen from the real clock
/// is always earlier than an item's.
fn at(offset: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(4_102_444_800) + Duration::from_millis(offset)
}

/// Rotation into period "b" at the time of offset 105.
fn switch_at_105(time: SystemTime) -> Option<String> {
    Some(if time >= at(105) { "b" } else { "a" }.to_owned())
}

/// One period for every item: rotation is on, but never happens.
fn one_period(_: SystemTime) -> Option<String> {
    Some("a".to_owned())
}

/// Default timings, without the periodic flush: a case that compares a
/// segment's operations, or plans its flushes, sees only the flushes the
/// recorder asks for itself.
fn quiet() -> Timings {
    Timings {
        flush: Duration::from_secs(3600),
        ..Timings::default()
    }
}

/// The queue budget that holds exactly `items` items of `len` bytes.
fn room_for(items: usize, len: usize) -> usize {
    items * (len + PER_ITEM_OVERHEAD)
}

/// A recording whose offered bytes are all settled.
fn settled(offered: u64, confirmed: u64, discarded: u64, uncertain: u64) -> Accounts {
    Accounts {
        offered: offered.into(),
        confirmed: confirmed.into(),
        discarded: discarded.into(),
        uncertain: uncertain.into(),
        ..Accounts::default()
    }
}

/// A gap report, reduced to what the cases compare.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Gap {
    Opened(GapReason),
    Detail(GapReason),
    Closed {
        reason: GapReason,
        start: Option<u64>,
        end: u64,
    },
    EndedByStop {
        reason: GapReason,
        start: Option<u64>,
    },
    EndedByRefusal {
        reason: GapReason,
        start: Option<u64>,
    },
}

use Gap::{Closed, Detail, EndedByRefusal, EndedByStop, Opened};
use GapReason::{DestinationMissing, QueueOverflow, WriteFailed};

struct Rig {
    recording: Option<Recording<Item>>,
    io: Io,
    seen: Vec<RecorderReport>,
}

impl Rig {
    fn start(io: &Io, budget: usize) -> Self {
        Self::with(Source::new(io), budget, Timings::default())
    }

    /// As [`start`](Self::start), without the periodic flush.
    fn quiet(io: &Io, budget: usize) -> Self {
        Self::with(Source::new(io), budget, quiet())
    }

    fn with(source: Source, budget: usize, timings: Timings) -> Self {
        let io = source.io.clone();
        Self {
            recording: Some(start_recording(source, budget, timings)),
            io,
            seen: Vec::new(),
        }
    }

    fn recording(&self) -> &Recording<Item> {
        self.recording.as_ref().expect("the recording is running")
    }

    fn offer(&mut self, offset: u64, len: usize) {
        self.offer_at(offset, len, at(offset));
    }

    fn offer_at(&mut self, offset: u64, len: usize, time: SystemTime) {
        let item = Arc::new(ReceivedData {
            channel_id: ChannelId::new(),
            payload: vec![(offset % 251) as u8; len],
            received_at: ChunkTime {
                monotonic: std::time::Instant::now(),
                wall_clock: time,
                wall_clock_source: ArrivalTimestampSource::PostRead,
            },
        });
        self.io.name(&item, offset);
        self.recording
            .as_mut()
            .expect("the recording is running")
            .try_record(item, StreamPos { offset, at: time });
    }

    /// Every report so far.
    fn reports(&mut self) -> &[RecorderReport] {
        if let Some(recording) = &self.recording {
            self.seen.extend(recording.take_reports());
        }
        &self.seen
    }

    /// Every gap report so far, in order.
    fn gaps(&mut self) -> Vec<Gap> {
        self.reports()
            .iter()
            .filter_map(|report| match report {
                RecorderReport::GapOpened { reason, .. } => Some(Opened(*reason)),
                RecorderReport::GapDetail { reason, .. } => Some(Detail(*reason)),
                RecorderReport::GapClosed { reason, start, end } => Some(Closed {
                    reason: *reason,
                    start: start.map(|s| s.offset),
                    end: end.offset,
                }),
                RecorderReport::GapEndedByStop { reason, start } => Some(EndedByStop {
                    reason: *reason,
                    start: start.map(|s| s.offset),
                }),
                RecorderReport::GapEndedByRefusal { reason, start } => Some(EndedByRefusal {
                    reason: *reason,
                    start: start.map(|s| s.offset),
                }),
                _ => None,
            })
            .collect()
    }

    /// The gap reports, without the added detail a case does not pin down.
    fn gaps_without_detail(&mut self) -> Vec<Gap> {
        self.gaps()
            .into_iter()
            .filter(|gap| !matches!(gap, Detail(_)))
            .collect()
    }

    /// The added details, with their text.
    fn details(&mut self) -> Vec<(GapReason, String)> {
        self.reports()
            .iter()
            .filter_map(|report| match report {
                RecorderReport::GapDetail { reason, detail } => Some((*reason, detail.clone())),
                _ => None,
            })
            .collect()
    }

    fn count(&mut self, wanted: fn(&RecorderReport) -> bool) -> usize {
        self.reports().iter().filter(|r| wanted(r)).count()
    }

    /// Wait, letting no recorder time pass, until `ready`.
    async fn until(&mut self, what: &str, mut ready: impl FnMut(&mut Self) -> bool) {
        for _ in 0..100_000 {
            if ready(self) {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("the recorder never reached this: {what}");
    }

    /// Wait for the scripted operation `kind` to be held.
    async fn held(&mut self, kind: Kind) {
        self.until(&format!("a held {kind:?}"), |rig| {
            rig.io.held() == Some(kind)
        })
        .await;
    }

    /// Wait, letting recorder time pass in 10 ms steps, until `ready`.
    async fn until_time(&mut self, what: &str, mut ready: impl FnMut(&mut Self) -> bool) {
        let limit = Instant::now() + Duration::from_secs(3600);
        while !ready(self) {
            assert!(
                Instant::now() < limit,
                "the recorder never reached this: {what}"
            );
            sleep(Duration::from_millis(10)).await;
        }
    }

    /// Stop, and wait for the recording to end.
    async fn stop(&mut self) -> Finalized {
        let stopping = self.stop_in_background();
        self.finish(stopping).await
    }

    /// Stop, without waiting for the recording to end.
    fn stop_in_background(&mut self) -> JoinHandle<Finalized> {
        if let Some(recording) = &self.recording {
            self.seen.extend(recording.take_reports());
        }
        let recording = self.recording.take().expect("the recording is running");
        tokio::spawn(recording.finalize())
    }

    async fn finish(&mut self, stopping: JoinHandle<Finalized>) -> Finalized {
        let finalized = stopping.await.expect("the stop does not panic");
        self.seen.extend(finalized.reports.iter().cloned());
        finalized
    }
}

/// A write that fails on the first item, at offset 0, puts the recording in
/// a gap; this waits for the recovery segment to open.
async fn gap_then_reopen(rig: &mut Rig) {
    rig.offer(0, 10);
    rig.until("the first gap opens", |rig| {
        rig.gaps().contains(&Opened(WriteFailed))
    })
    .await;
    sleep(Duration::from_secs(1)).await;
    rig.until("the recovery segment opens", |rig| {
        rig.io.open_kinds() == [OpenKind::First, OpenKind::Recovery]
    })
    .await;
}

// ---- A01–A02: admission around the first open ----

/// A01: the first open is pending while offers fill the budget.
#[tokio::test(start_paused = true)]
async fn a01_offers_fill_the_budget_while_the_first_open_is_pending() {
    let io = Io::new();
    io.on(Kind::Open, 1, Plan::hold());
    let mut rig = Rig::start(&io, room_for(3, 10));
    rig.held(Kind::Open).await;
    for offset in [0, 10, 20, 30, 40, 50] {
        rig.offer(offset, 10);
    }
    io.release();
    rig.until("the accepted prefix is written", |rig| {
        rig.io.writes() == [vec![0, 10, 20]]
    })
    .await;
    // The open succeeded, but admission stays closed while the accepted
    // prefix drains: this offer is omitted too.
    rig.offer(60, 10);
    sleep(Duration::from_secs(2)).await;
    rig.until("recording resumes", |rig| rig.io.count(Kind::Open) == 2)
        .await;
    rig.offer(100, 10);
    let finalized = rig.stop().await;

    assert_eq!(finalized.fault, None);
    assert_eq!(io.open_kinds(), [OpenKind::First, OpenKind::Recovery]);
    assert_eq!(io.writes(), [vec![0, 10, 20], vec![100]]);
    assert_eq!(
        rig.gaps(),
        [
            Opened(QueueOverflow),
            Closed {
                reason: QueueOverflow,
                start: Some(30),
                end: 100
            }
        ]
    );
    assert_eq!(finalized.accounts, settled(80, 40, 40, 0));
}

/// A02: an overflow while the first open is pending, and one just after it
/// completed, have the same outcome; the open's completion never clears it.
/// (An overflow inside the open's own commit is the gate's concern, covered
/// by its interleaving cases and the Loom model.)
async fn overflow_near_the_first_open(held: Kind) {
    let io = Io::new();
    io.on(held, 1, Plan::hold());
    let mut rig = Rig::start(&io, room_for(3, 10));
    rig.offer(0, 10);
    rig.held(held).await;
    rig.offer(10, 10);
    rig.offer(20, 10);
    // The item at 0 still holds its place in the budget, waiting or in flight.
    rig.offer(30, 10);
    assert_eq!(
        rig.gaps(),
        [Opened(QueueOverflow)],
        "the loss is reported at once, while the file is stuck"
    );
    io.release();
    rig.until("the accepted items are written", |rig| {
        rig.io.writes() == [vec![0, 10, 20]]
    })
    .await;
    rig.offer(40, 10);
    sleep(Duration::from_secs(2)).await;
    rig.until("recording resumes", |rig| rig.io.count(Kind::Open) == 2)
        .await;
    rig.offer(100, 10);
    let finalized = rig.stop().await;

    assert_eq!(io.writes(), [vec![0, 10, 20], vec![100]]);
    assert_eq!(
        rig.gaps(),
        [
            Opened(QueueOverflow),
            Closed {
                reason: QueueOverflow,
                start: Some(30),
                end: 100
            }
        ]
    );
    assert_eq!(finalized.accounts, settled(60, 40, 20, 0));
}

#[tokio::test(start_paused = true)]
async fn a02_an_overflow_while_the_first_open_is_pending() {
    overflow_near_the_first_open(Kind::Open).await;
}

#[tokio::test(start_paused = true)]
async fn a02_an_overflow_just_after_the_first_open() {
    overflow_near_the_first_open(Kind::Write).await;
}

// ---- A03–A05: a first open that fails ----

/// A03: two minutes of failed first opens are one gap, every retry is still a
/// first open, and retrying is not instability.
#[tokio::test(start_paused = true)]
async fn a03_a_first_open_failing_for_two_minutes_is_one_gap() {
    let io = Io::new();
    io.always(Kind::Open, Plan::ends(Outcome::Retry(DestinationMissing)));
    let mut rig = Rig::start(&io, DEFAULT_QUEUE_BUDGET);
    sleep(Duration::from_secs(120)).await;

    assert_eq!(io.open_kinds(), [OpenKind::First; 8]);
    assert_eq!(io.open_waits(), [1, 2, 4, 8, 16, 30, 30]);
    assert!(!rig.recording().is_unstable());
    assert_eq!(
        rig.count(|r| matches!(r, RecorderReport::Unstable { .. })),
        0
    );
    assert_eq!(rig.gaps(), [Opened(DestinationMissing)]);
    rig.stop().await;
    assert_eq!(
        rig.gaps(),
        [
            Opened(DestinationMissing),
            EndedByStop {
                reason: DestinationMissing,
                start: None
            }
        ]
    );
}

/// A04: a first open that works on its third try is a first open, asks for
/// its period like any other in a rotating recording, and the gap before it
/// closes once the first item is confirmed.
#[tokio::test(start_paused = true)]
async fn a04_a_first_open_that_works_late_is_still_a_first_open() {
    let io = Io::new();
    io.on(
        Kind::Open,
        1,
        Plan::ends(Outcome::Retry(DestinationMissing)),
    );
    io.on(
        Kind::Open,
        2,
        Plan::ends(Outcome::Retry(DestinationMissing)),
    );
    let mut rig = Rig::with(
        Source::new(&io).rotating(one_period),
        DEFAULT_QUEUE_BUDGET,
        quiet(),
    );
    sleep(Duration::from_millis(500)).await;
    rig.offer(50, 10); // omitted: the recording is in a gap
    sleep(Duration::from_secs(3)).await;
    rig.until("the third open", |rig| rig.io.count(Kind::Open) == 3)
        .await;
    assert_eq!(io.open_kinds(), [OpenKind::First; 3]);
    assert!(io
        .ops()
        .iter()
        .filter_map(|op| op.open.as_ref())
        .all(|(_, period)| period.as_deref() == Some("a")));

    rig.offer(100, 10);
    // No time passes: the flush after the first recovered write confirms it.
    rig.until("the gap closes", |rig| {
        rig.gaps().iter().any(|gap| matches!(gap, Closed { .. }))
    })
    .await;
    assert_eq!(
        io.kinds_in(3),
        [Kind::Open, Kind::MarkGap, Kind::Write, Kind::Flush]
    );
    assert_eq!(
        rig.gaps(),
        [
            Opened(DestinationMissing),
            Closed {
                reason: DestinationMissing,
                start: Some(50),
                end: 100
            }
        ]
    );
    rig.stop().await;
}

/// A05: a first open that turns from retrying to refused ends its gap with
/// the refusal, once, and is not tried again.
#[tokio::test(start_paused = true)]
async fn a05_a_first_open_refused_after_retrying_ends_its_gap() {
    let io = Io::new();
    io.on(
        Kind::Open,
        1,
        Plan::ends(Outcome::Retry(DestinationMissing)),
    );
    io.on(Kind::Open, 2, Plan::ends(Outcome::Terminal));
    let mut rig = Rig::start(&io, DEFAULT_QUEUE_BUDGET);
    sleep(Duration::from_millis(500)).await;
    rig.offer(50, 10);
    sleep(Duration::from_secs(2)).await;

    assert_eq!(rig.recording().state(), RecordingState::Faulted);
    assert_eq!(
        rig.gaps(),
        [
            Opened(DestinationMissing),
            EndedByRefusal {
                reason: DestinationMissing,
                start: Some(50)
            }
        ]
    );
    let refusals = |r: &RecorderReport| matches!(r, RecorderReport::CouldNotBegin { .. });
    assert_eq!(rig.count(refusals), 1);
    sleep(Duration::from_secs(60)).await;
    assert_eq!(io.open_kinds(), [OpenKind::First, OpenKind::First]);

    let finalized = rig.stop().await;
    assert_eq!(rig.gaps().len(), 2, "no episode is left open to end again");
    assert_eq!(rig.count(refusals), 1);
    assert_eq!(finalized.accounts, settled(10, 0, 10, 0));
}

// ---- A06–A07: an overflow, then a failure of older bytes ----

/// A06: an overflow, then a failed write of bytes accepted before it: the
/// gap moves back to the oldest byte in doubt, keeps its reason, and stays
/// one gap.
#[tokio::test(start_paused = true)]
async fn a06_an_older_failure_moves_an_overflow_gap_back() {
    let io = Io::new();
    io.on(Kind::Write, 2, Plan::hold_then(Outcome::Fail));
    let mut rig = Rig::start(&io, room_for(3, 10));
    rig.offer(100, 10);
    rig.until("the first write", |rig| rig.io.count(Kind::Write) == 1)
        .await;
    rig.offer(200, 10);
    rig.held(Kind::Write).await;
    rig.offer(210, 10);
    rig.offer(220, 10);
    rig.offer(300, 10); // over budget
    assert_eq!(rig.gaps(), [Opened(QueueOverflow)]);
    io.release(); // the write of 200 fails; 100 was never confirmed
    sleep(Duration::from_secs(2)).await;
    rig.until("recording resumes", |rig| rig.io.count(Kind::Open) == 2)
        .await;
    rig.offer(400, 10);
    let finalized = rig.stop().await;

    assert_eq!(
        rig.gaps_without_detail(),
        [
            Opened(QueueOverflow),
            Closed {
                reason: QueueOverflow,
                start: Some(100),
                end: 400
            }
        ]
    );
    assert!(rig
        .details()
        .iter()
        .any(|(reason, _)| *reason == WriteFailed));
    assert_eq!(finalized.accounts, settled(60, 10, 30, 20));
}

/// A07: the close at the end of an overflow fails. What it held becomes
/// uncertain, and the failure is reported once, in the same gap.
#[tokio::test(start_paused = true)]
async fn a07_a_failed_close_after_an_overflow_is_reported_once() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::hold());
    io.on(Kind::Finalize, 1, Plan::fail());
    let mut rig = Rig::start(&io, room_for(3, 10));
    rig.offer(0, 10);
    rig.held(Kind::Write).await;
    rig.offer(10, 10);
    rig.offer(20, 10);
    rig.offer(30, 10); // over budget
    io.release();
    sleep(Duration::from_secs(2)).await;
    rig.until("recording resumes", |rig| rig.io.count(Kind::Open) == 2)
        .await;
    rig.offer(100, 10);
    let finalized = rig.stop().await;

    assert_eq!(
        rig.gaps_without_detail(),
        [
            Opened(QueueOverflow),
            Closed {
                reason: QueueOverflow,
                start: Some(0),
                end: 100
            }
        ]
    );
    let details = rig.details();
    assert_eq!(details.len(), 1, "{details:?}");
    assert!(
        details[0].1.contains("the final write failed"),
        "{details:?}"
    );
    assert_eq!(finalized.accounts, settled(50, 10, 10, 30));
    assert_eq!(finalized.fault, None);
}

// ---- A08–A13: recovery is confirmed, not assumed ----

/// A08: the recovery candidate waits behind its gap line when the queue
/// overflows; it is then confirmed. The old gap closes at the candidate and
/// the overflow becomes a gap of its own.
#[tokio::test(start_paused = true)]
async fn a08_an_overflow_before_the_candidate_is_written_is_a_later_gap() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::fail());
    io.on(Kind::MarkGap, 1, Plan::hold());
    let mut rig = Rig::quiet(&io, room_for(3, 10));
    gap_then_reopen(&mut rig).await;
    rig.offer(100, 10); // the candidate: its gap line is held
    rig.held(Kind::MarkGap).await;
    rig.offer(110, 10);
    rig.offer(120, 10);
    rig.offer(130, 10); // over budget
    assert_eq!(
        rig.gaps(),
        [Opened(WriteFailed), Detail(QueueOverflow)],
        "the overflow is noted at once, but is not a second gap yet"
    );
    io.release();
    rig.until("the old gap closes", |rig| {
        rig.gaps().iter().any(|gap| matches!(gap, Closed { .. }))
    })
    .await;
    rig.until("the backlog drains", |rig| {
        rig.io.writes() == [vec![0], vec![100, 110, 120]]
    })
    .await;
    sleep(Duration::from_secs(2)).await;
    rig.until("recording resumes", |rig| rig.io.count(Kind::Open) == 3)
        .await;
    rig.offer(200, 10);
    let finalized = rig.stop().await;

    assert_eq!(
        rig.gaps_without_detail(),
        [
            Opened(WriteFailed),
            Closed {
                reason: WriteFailed,
                start: Some(0),
                end: 100
            },
            Opened(QueueOverflow),
            Closed {
                reason: QueueOverflow,
                start: Some(130),
                end: 200
            }
        ]
    );
    assert!(!finalized
        .reports
        .iter()
        .any(|r| matches!(r, RecorderReport::Unstable { .. })));
    assert_eq!(finalized.accounts, settled(60, 40, 10, 10));
}

/// A09: the candidate is being written when the queue overflows, and the
/// write fails. Nothing was recovered, so the overflow joins the original
/// gap, and the retry keeps backing off.
#[tokio::test(start_paused = true)]
async fn a09_a_failed_candidate_write_merges_the_overflow() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::fail());
    io.on(Kind::Write, 2, Plan::hold_then(Outcome::Fail));
    let mut rig = Rig::quiet(&io, room_for(3, 10));
    gap_then_reopen(&mut rig).await;
    rig.offer(100, 10);
    rig.held(Kind::Write).await;
    rig.offer(110, 10);
    rig.offer(120, 10);
    rig.offer(130, 10); // over budget: the candidate still holds its place
    io.release();
    sleep(Duration::from_secs(3)).await;
    rig.until("recording resumes", |rig| rig.io.count(Kind::Open) == 3)
        .await;
    rig.offer(200, 10);
    let finalized = rig.stop().await;

    assert_eq!(io.open_waits(), [1, 2], "an open is not a recovery");
    assert_eq!(
        rig.gaps_without_detail(),
        [
            Opened(WriteFailed),
            Closed {
                reason: WriteFailed,
                start: Some(0),
                end: 200
            }
        ]
    );
    assert_eq!(finalized.accounts, settled(60, 10, 30, 20));
}

/// A09: as above, but the candidate is written and its confirmation fails.
#[tokio::test(start_paused = true)]
async fn a09_a_failed_candidate_confirmation_merges_the_overflow() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::fail());
    io.on_segment(Kind::Flush, 2, 1, Plan::hold_then(Outcome::Fail));
    let mut rig = Rig::quiet(&io, room_for(3, 10));
    gap_then_reopen(&mut rig).await;
    rig.offer(100, 10);
    rig.held(Kind::Flush).await;
    rig.offer(110, 10);
    rig.offer(120, 10);
    rig.offer(130, 10);
    rig.offer(140, 10); // over budget
    io.release();
    sleep(Duration::from_secs(3)).await;
    rig.until("recording resumes", |rig| rig.io.count(Kind::Open) == 3)
        .await;
    rig.offer(200, 10);
    let finalized = rig.stop().await;

    assert_eq!(io.open_waits(), [1, 2]);
    assert_eq!(
        rig.gaps_without_detail(),
        [
            Opened(WriteFailed),
            Closed {
                reason: WriteFailed,
                start: Some(0),
                end: 200
            }
        ]
    );
    assert_eq!(finalized.accounts, settled(70, 10, 40, 20));
}

/// A10: after the candidate is written, it is confirmed before the next item
/// is written, and its gap line is written once.
#[tokio::test(start_paused = true)]
async fn a10_the_candidate_is_confirmed_before_the_next_write() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::fail());
    io.on(Kind::Write, 2, Plan::hold());
    let mut rig = Rig::quiet(&io, DEFAULT_QUEUE_BUDGET);
    gap_then_reopen(&mut rig).await;
    rig.offer(100, 10);
    rig.held(Kind::Write).await;
    for offset in [110, 120, 130] {
        rig.offer(offset, 10);
    }
    io.release();
    rig.until("the backlog is written", |rig| {
        rig.io.writes() == [vec![0], vec![100, 110, 120, 130]]
    })
    .await;

    assert_eq!(
        io.kinds_in(2),
        [
            Kind::Open,
            Kind::MarkGap,
            Kind::Write,
            Kind::Flush,
            Kind::Write,
            Kind::Write,
            Kind::Write
        ]
    );
    assert_eq!(
        rig.gaps(),
        [
            Opened(WriteFailed),
            Closed {
                reason: WriteFailed,
                start: Some(0),
                end: 100
            }
        ]
    );
    rig.stop().await;
}

/// A11: the candidate is confirmed by the close at a size cap or a period
/// change, exactly as by a flush.
async fn candidate_confirmed_by_a_boundary(
    source: Source,
    next: (u64, SystemTime),
    opens: OpenKind,
) {
    let io = source.io.clone();
    io.on(Kind::Write, 1, Plan::fail());
    io.on(Kind::Write, 2, Plan::hold());
    let mut rig = Rig::with(source, DEFAULT_QUEUE_BUDGET, Timings::default());
    gap_then_reopen(&mut rig).await;
    rig.offer(100, 10);
    rig.held(Kind::Write).await;
    rig.offer_at(next.0, 10, next.1);
    io.release();
    rig.until("the next segment is written", |rig| {
        rig.io.writes() == [vec![0], vec![100], vec![next.0]]
    })
    .await;
    assert_eq!(
        io.open_kinds(),
        [OpenKind::First, OpenKind::Recovery, opens]
    );
    let closed_at_100 = vec![
        Opened(WriteFailed),
        Closed {
            reason: WriteFailed,
            start: Some(0),
            end: 100,
        },
    ];
    assert_eq!(rig.gaps(), closed_at_100);
    sleep(Duration::from_secs(2)).await; // a periodic flush adds nothing
    rig.stop().await;
    assert_eq!(rig.gaps(), closed_at_100);
}

#[tokio::test(start_paused = true)]
async fn a11_a_size_cap_close_confirms_the_candidate() {
    let io = Io::new();
    candidate_confirmed_by_a_boundary(
        Source::new(&io).capped(15),
        (110, at(110)),
        OpenKind::SizeCap,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a11_a_period_close_confirms_the_candidate() {
    let io = Io::new();
    candidate_confirmed_by_a_boundary(
        Source::new(&io).rotating(switch_at_105),
        (110, at(110)),
        OpenKind::Rotation,
    )
    .await;
}

/// A12: a stop before the candidate is confirmed. A finalize that succeeds
/// confirms it, so the gap closes before the stop.
#[tokio::test(start_paused = true)]
async fn a12_a_stop_confirms_the_candidate_when_its_finalize_succeeds() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::fail());
    io.on(Kind::Write, 2, Plan::hold());
    let mut rig = Rig::quiet(&io, DEFAULT_QUEUE_BUDGET);
    gap_then_reopen(&mut rig).await;
    rig.offer(100, 10);
    rig.held(Kind::Write).await;
    let stopping = rig.stop_in_background();
    tokio::task::yield_now().await;
    io.release();
    let finalized = rig.finish(stopping).await;

    assert_eq!(finalized.fault, None);
    assert_eq!(
        rig.gaps(),
        [
            Opened(WriteFailed),
            Closed {
                reason: WriteFailed,
                start: Some(0),
                end: 100
            }
        ]
    );
    assert_eq!(finalized.accounts, settled(20, 10, 0, 10));
}

/// A12: as above, but the finalize fails: the candidate stays in doubt, the
/// gap ends with the stop, and the stop is not clean.
#[tokio::test(start_paused = true)]
async fn a12_a_stop_whose_finalize_fails_leaves_the_gap_open() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::fail());
    io.on(Kind::Write, 2, Plan::hold());
    io.on_segment(Kind::Flush, 2, 1, Plan::fail());
    io.on_segment(Kind::Finalize, 2, 1, Plan::fail());
    let mut rig = Rig::quiet(&io, DEFAULT_QUEUE_BUDGET);
    gap_then_reopen(&mut rig).await;
    rig.offer(100, 10);
    rig.held(Kind::Write).await;
    let stopping = rig.stop_in_background();
    tokio::task::yield_now().await;
    io.release();
    let finalized = rig.finish(stopping).await;

    assert!(finalized.fault.is_some());
    assert_eq!(
        rig.gaps_without_detail(),
        [
            Opened(WriteFailed),
            EndedByStop {
                reason: WriteFailed,
                start: Some(0)
            }
        ]
    );
    assert_eq!(finalized.accounts, settled(20, 0, 0, 20));
}

/// A13: a flush during an overflow's drain confirms the older backlog without
/// closing the gap that begins after it.
#[tokio::test(start_paused = true)]
async fn a13_a_flush_while_draining_an_overflow_closes_no_gap() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::hold());
    let mut rig = Rig::start(&io, room_for(3, 10));
    rig.offer(0, 10);
    rig.held(Kind::Write).await;
    rig.offer(10, 10);
    rig.offer(20, 10);
    rig.offer(30, 10); // over budget
    sleep(Duration::from_millis(1500)).await; // a flush falls due meanwhile
    io.release();
    rig.until("the segment ends", |rig| rig.io.count(Kind::Finalize) == 1)
        .await;

    assert_eq!(
        io.kinds_in(1)[..4],
        [Kind::Open, Kind::Write, Kind::Flush, Kind::Write],
        "the due flush comes before the next write"
    );
    assert_eq!(rig.gaps(), [Opened(QueueOverflow)]);
    let finalized = rig.stop().await;
    assert_eq!(
        rig.gaps(),
        [
            Opened(QueueOverflow),
            EndedByStop {
                reason: QueueOverflow,
                start: Some(30)
            }
        ]
    );
    assert_eq!(finalized.accounts, settled(40, 30, 10, 0));
}

// ---- A14–A16: what a failure leaves in doubt ----

/// A14 and A15: a write that kept part or all of its item, then failed. The
/// item may be in the file, so it is uncertain, never discarded.
async fn a_failed_write_leaves_its_item_uncertain(outcome: Outcome, kept: usize) {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::ends(outcome));
    let mut rig = Rig::start(&io, DEFAULT_QUEUE_BUDGET);
    rig.offer(0, 100);
    rig.until("the gap opens", |rig| {
        rig.gaps().contains(&Opened(WriteFailed))
    })
    .await;
    assert_eq!(io.file_len(1), kept);
    sleep(Duration::from_secs(1)).await;
    rig.until("recording resumes", |rig| rig.io.count(Kind::Open) == 2)
        .await;
    rig.offer(200, 10);
    let finalized = rig.stop().await;

    assert_eq!(
        rig.gaps_without_detail(),
        [
            Opened(WriteFailed),
            Closed {
                reason: WriteFailed,
                start: Some(0),
                end: 200
            }
        ]
    );
    assert_eq!(finalized.accounts, settled(110, 10, 0, 100));
}

#[tokio::test(start_paused = true)]
async fn a14_a_write_that_kept_a_prefix_leaves_its_item_uncertain() {
    a_failed_write_leaves_its_item_uncertain(Outcome::Prefix(40), 40).await;
}

#[tokio::test(start_paused = true)]
async fn a15_a_raw_write_whose_index_failed_leaves_its_item_uncertain() {
    a_failed_write_leaves_its_item_uncertain(Outcome::AllThenFail, 100).await;
}

/// A16: the gap line fails before the candidate is written. The candidate
/// and the items behind it were never attempted, so they are discarded.
#[tokio::test(start_paused = true)]
async fn a16_a_failed_gap_line_discards_the_candidate() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::fail());
    io.on(Kind::MarkGap, 1, Plan::hold_then(Outcome::Fail));
    let mut rig = Rig::quiet(&io, DEFAULT_QUEUE_BUDGET);
    gap_then_reopen(&mut rig).await;
    rig.offer(100, 10);
    rig.held(Kind::MarkGap).await;
    rig.offer(110, 10);
    rig.offer(120, 10);
    io.release();
    sleep(Duration::from_secs(3)).await;
    rig.until("recording resumes", |rig| rig.io.count(Kind::Open) == 3)
        .await;
    rig.offer(200, 10);
    let finalized = rig.stop().await;

    assert_eq!(io.writes(), [vec![0], vec![], vec![200]]);
    assert_eq!(
        rig.gaps_without_detail(),
        [
            Opened(WriteFailed),
            Closed {
                reason: WriteFailed,
                start: Some(0),
                end: 200
            }
        ]
    );
    assert_eq!(finalized.accounts, settled(50, 10, 30, 10));
}

// ---- A17: flushes keep their place ----

/// A17: a queue that never empties does not postpone a flush that is due.
#[tokio::test(start_paused = true)]
async fn a17_a_backlog_spanning_several_flushes_still_flushes() {
    let io = Io::new();
    io.always(Kind::Write, Plan::takes(Duration::from_millis(400)));
    let mut rig = Rig::start(&io, DEFAULT_QUEUE_BUDGET);
    for offset in (0..200).step_by(10) {
        rig.offer(offset, 10);
    }
    sleep(Duration::from_secs(10)).await;
    rig.until("every item is written", |rig| {
        rig.io.count(Kind::Write) == 20
    })
    .await;

    let mut longest = 0;
    let mut run = 0;
    for kind in io.kinds_in(1) {
        match kind {
            Kind::Write => run += 1,
            Kind::Flush | Kind::Finalize => run = 0,
            Kind::Open | Kind::MarkGap => {}
        }
        longest = longest.max(run);
    }
    assert!(
        longest <= 3,
        "{longest} writes of 400 ms ran without a 1 s flush: {:?}",
        io.kinds_in(1)
    );
    assert!(io.count(Kind::Flush) >= 5);
    rig.stop().await;
}

// ---- A18–A19: stopping ----

/// A18: a stop while the first open waits to retry tries no more opens.
#[tokio::test(start_paused = true)]
async fn a18_a_stop_while_the_first_open_waits_to_retry() {
    let io = Io::new();
    io.always(Kind::Open, Plan::ends(Outcome::Retry(DestinationMissing)));
    let mut rig = Rig::start(&io, DEFAULT_QUEUE_BUDGET);
    sleep(Duration::from_millis(500)).await;
    rig.offer(50, 10);
    let finalized = rig.stop().await;
    sleep(Duration::from_secs(10)).await;

    assert_eq!(io.count(Kind::Open), 1);
    assert_eq!(
        rig.gaps(),
        [
            Opened(DestinationMissing),
            EndedByStop {
                reason: DestinationMissing,
                start: Some(50)
            }
        ]
    );
    assert_eq!(finalized.accounts, settled(10, 0, 10, 0));
    assert_eq!(finalized.fault, None);
}

/// A18: a stop while the first open is pending writes what was accepted.
#[tokio::test(start_paused = true)]
async fn a18_a_stop_while_the_first_open_is_pending() {
    let io = Io::new();
    io.on(Kind::Open, 1, Plan::hold());
    let mut rig = Rig::start(&io, DEFAULT_QUEUE_BUDGET);
    rig.offer(0, 10);
    rig.offer(10, 10);
    rig.held(Kind::Open).await;
    let stopping = rig.stop_in_background();
    tokio::task::yield_now().await;
    io.release();
    let finalized = rig.finish(stopping).await;

    assert_eq!(finalized.fault, None);
    assert_eq!(io.writes(), [vec![0, 10]]);
    assert_eq!(rig.gaps(), []);
    assert_eq!(finalized.accounts, settled(20, 20, 0, 0));
}

/// A18: a stop while recovery waits to retry tries no recovery.
#[tokio::test(start_paused = true)]
async fn a18_a_stop_while_recovery_waits() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::fail());
    let mut rig = Rig::start(&io, DEFAULT_QUEUE_BUDGET);
    rig.offer(0, 10);
    rig.until("the gap opens", |rig| {
        rig.gaps().contains(&Opened(WriteFailed))
    })
    .await;
    let finalized = rig.stop().await;
    sleep(Duration::from_secs(10)).await;

    assert!(finalized.fault.is_some());
    assert_eq!(finalized.accounts, settled(10, 0, 0, 10));
    assert_eq!(io.count(Kind::Open), 1);
    assert_eq!(
        rig.gaps_without_detail(),
        [
            Opened(WriteFailed),
            EndedByStop {
                reason: WriteFailed,
                start: Some(0)
            }
        ]
    );
}

/// A18: a stop while a recovery open is pending lets it finish, writes
/// nothing to it, and does not try again whichever way it ends.
async fn stop_while_recovery_opens(outcome: Outcome) {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::fail());
    io.on(Kind::Open, 2, Plan::hold_then(outcome));
    let mut rig = Rig::start(&io, DEFAULT_QUEUE_BUDGET);
    rig.offer(0, 10);
    rig.until("the gap opens", |rig| {
        rig.gaps().contains(&Opened(WriteFailed))
    })
    .await;
    sleep(Duration::from_secs(1)).await;
    rig.held(Kind::Open).await;
    let stopping = rig.stop_in_background();
    tokio::task::yield_now().await;
    io.release();
    rig.finish(stopping).await;
    sleep(Duration::from_secs(10)).await;

    assert_eq!(io.count(Kind::Open), 2);
    assert_eq!(io.count(Kind::Write), 1);
    assert_eq!(
        rig.gaps_without_detail(),
        [
            Opened(WriteFailed),
            EndedByStop {
                reason: WriteFailed,
                start: Some(0)
            }
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a18_a_stop_while_a_recovery_open_succeeds() {
    stop_while_recovery_opens(Outcome::Ok).await;
}

#[tokio::test(start_paused = true)]
async fn a18_a_stop_while_a_recovery_open_fails() {
    stop_while_recovery_opens(Outcome::Retry(DestinationMissing)).await;
}

/// A18: a stop while an item is being written writes the backlog too.
#[tokio::test(start_paused = true)]
async fn a18_a_stop_while_writing() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::hold());
    let mut rig = Rig::start(&io, DEFAULT_QUEUE_BUDGET);
    rig.offer(0, 10);
    rig.held(Kind::Write).await;
    rig.offer(10, 10);
    let stopping = rig.stop_in_background();
    tokio::task::yield_now().await;
    io.release();
    let finalized = rig.finish(stopping).await;

    assert_eq!(finalized.fault, None);
    assert_eq!(io.writes(), [vec![0, 10]]);
    assert_eq!(finalized.accounts, settled(20, 20, 0, 0));
}

/// A18: a stop while a segment closes at its size cap opens the next segment
/// for the backlog.
#[tokio::test(start_paused = true)]
async fn a18_a_stop_while_closing_at_the_size_cap() {
    let io = Io::new();
    io.on(Kind::Finalize, 1, Plan::hold());
    let mut rig = Rig::with(
        Source::new(&io).capped(15),
        DEFAULT_QUEUE_BUDGET,
        Timings::default(),
    );
    rig.offer(0, 10);
    rig.offer(10, 10);
    rig.held(Kind::Finalize).await;
    let stopping = rig.stop_in_background();
    tokio::task::yield_now().await;
    io.release();
    let finalized = rig.finish(stopping).await;

    assert_eq!(finalized.fault, None);
    assert_eq!(io.open_kinds(), [OpenKind::First, OpenKind::SizeCap]);
    assert_eq!(io.writes(), [vec![0], vec![10]]);
    assert_eq!(finalized.accounts, settled(20, 20, 0, 0));
}

/// A18: a stop while an overflow drains writes the accepted items and tries
/// no recovery.
#[tokio::test(start_paused = true)]
async fn a18_a_stop_while_an_overflow_drains() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::hold());
    let mut rig = Rig::start(&io, room_for(3, 10));
    rig.offer(0, 10);
    rig.held(Kind::Write).await;
    rig.offer(10, 10);
    rig.offer(20, 10);
    rig.offer(30, 10); // over budget
    let stopping = rig.stop_in_background();
    tokio::task::yield_now().await;
    io.release();
    let finalized = rig.finish(stopping).await;
    sleep(Duration::from_secs(10)).await;

    assert_eq!(io.count(Kind::Open), 1);
    assert_eq!(io.writes(), [vec![0, 10, 20]]);
    assert_eq!(
        rig.gaps(),
        [
            Opened(QueueOverflow),
            EndedByStop {
                reason: QueueOverflow,
                start: Some(30)
            }
        ]
    );
    assert_eq!(finalized.accounts, settled(40, 30, 10, 0));
}

/// A18: a stop while waiting to reopen after an overflow whose close failed
/// fails the stop. The gap is still open and lost accepted bytes: the close
/// left them uncertain.
#[tokio::test(start_paused = true)]
async fn a18_a_stop_after_a_failed_overflow_close_fails_the_stop() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::hold());
    io.on(Kind::Finalize, 1, Plan::fail());
    let mut rig = Rig::start(&io, room_for(3, 10));
    rig.offer(0, 10);
    rig.held(Kind::Write).await;
    rig.offer(10, 10);
    rig.offer(20, 10);
    rig.offer(30, 10); // over budget
    io.release();
    rig.until("the close fails", |rig| !rig.details().is_empty())
        .await;
    let finalized = rig.stop().await;
    sleep(Duration::from_secs(10)).await;

    assert!(finalized.fault.is_some());
    assert_eq!(io.count(Kind::Open), 1);
    assert_eq!(
        rig.gaps_without_detail(),
        [
            Opened(QueueOverflow),
            EndedByStop {
                reason: QueueOverflow,
                start: Some(0)
            }
        ]
    );
    assert_eq!(finalized.accounts, settled(40, 0, 10, 30));
}

/// A18: a stop while waiting to reopen after an overflow whose close worked
/// is clean. The gap is still open, but it only omitted bytes at admission;
/// its line records them.
#[tokio::test(start_paused = true)]
async fn a18_a_stop_after_an_overflow_close_is_clean() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::hold());
    let mut rig = Rig::start(&io, room_for(3, 10));
    rig.offer(0, 10);
    rig.held(Kind::Write).await;
    rig.offer(10, 10);
    rig.offer(20, 10);
    rig.offer(30, 10); // over budget
    io.release();
    rig.until("the segment closes", |rig| {
        rig.io.count(Kind::Finalize) == 1
    })
    .await;
    let finalized = rig.stop().await;
    sleep(Duration::from_secs(10)).await;

    assert_eq!(finalized.fault, None);
    assert_eq!(io.count(Kind::Open), 1);
    assert_eq!(
        rig.gaps(),
        [
            Opened(QueueOverflow),
            EndedByStop {
                reason: QueueOverflow,
                start: Some(30)
            }
        ]
    );
    assert_eq!(finalized.accounts, settled(40, 30, 10, 0));
}

/// A18: a stop while waiting to reopen after a size-cap open failed fails
/// the stop. The failed open discarded the accepted backlog.
#[tokio::test(start_paused = true)]
async fn a18_a_stop_after_a_failed_open_discarded_the_backlog_fails_the_stop() {
    let io = Io::new();
    io.on(
        Kind::Open,
        2,
        Plan::ends(Outcome::Retry(GapReason::OpenFailed)),
    );
    let mut rig = Rig::with(
        Source::new(&io).capped(15),
        DEFAULT_QUEUE_BUDGET,
        Timings::default(),
    );
    rig.offer(0, 10);
    rig.offer(10, 10);
    rig.until("the gap opens", |rig| {
        rig.gaps().contains(&Opened(GapReason::OpenFailed))
    })
    .await;
    let finalized = rig.stop().await;
    sleep(Duration::from_secs(10)).await;

    assert!(finalized.fault.is_some());
    assert_eq!(io.count(Kind::Open), 2);
    assert_eq!(finalized.accounts, settled(20, 10, 10, 0));
}

/// A19: a write that fails while a stop drains the backlog makes the stop
/// fail, discards the rest, and is not retried.
#[tokio::test(start_paused = true)]
async fn a19_a_write_failing_during_a_stop_fails_the_stop() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::hold_then(Outcome::Fail));
    let mut rig = Rig::start(&io, DEFAULT_QUEUE_BUDGET);
    rig.offer(0, 10);
    rig.held(Kind::Write).await;
    rig.offer(10, 10);
    rig.offer(20, 10);
    let stopping = rig.stop_in_background();
    tokio::task::yield_now().await;
    io.release();
    let finalized = rig.finish(stopping).await;
    sleep(Duration::from_secs(10)).await;

    assert!(finalized.fault.is_some());
    assert_eq!(io.count(Kind::Open), 1);
    assert_eq!(io.writes(), [vec![0]]);
    assert_eq!(finalized.accounts, settled(30, 0, 20, 10));
}

/// A19: a size-cap open that fails while a stop drains the backlog makes the
/// stop fail and is not retried.
#[tokio::test(start_paused = true)]
async fn a19_an_open_failing_during_a_stop_fails_the_stop() {
    let io = Io::new();
    io.on(Kind::Finalize, 1, Plan::hold());
    io.on(
        Kind::Open,
        2,
        Plan::ends(Outcome::Retry(GapReason::OpenFailed)),
    );
    let mut rig = Rig::with(
        Source::new(&io).capped(15),
        DEFAULT_QUEUE_BUDGET,
        Timings::default(),
    );
    rig.offer(0, 10);
    rig.offer(10, 10);
    rig.held(Kind::Finalize).await;
    let stopping = rig.stop_in_background();
    tokio::task::yield_now().await;
    io.release();
    let finalized = rig.finish(stopping).await;
    sleep(Duration::from_secs(10)).await;

    assert!(finalized.fault.is_some());
    assert_eq!(io.count(Kind::Open), 2);
    assert_eq!(finalized.accounts, settled(20, 10, 10, 0));
}

// ---- A24–A25: bounds and clocks ----

/// A24: an empty item still costs its overhead, so empty items alone can
/// fill the budget.
#[tokio::test(start_paused = true)]
async fn a24_empty_items_are_bounded_by_their_overhead() {
    let io = Io::new();
    io.on(Kind::Open, 1, Plan::hold());
    let mut rig = Rig::start(&io, room_for(3, 0));
    for _ in 0..3 {
        rig.offer(0, 0);
    }
    assert_eq!(rig.gaps(), []);
    rig.offer(0, 0);
    assert_eq!(rig.gaps(), [Opened(QueueOverflow)]);
    rig.held(Kind::Open).await;
    io.release();
    rig.until("the empty items are written", |rig| {
        rig.io.writes() == [vec![0, 0, 0]]
    })
    .await;
    rig.stop().await;
}

/// A24: a budget filled exactly is not exceeded.
#[tokio::test(start_paused = true)]
async fn a24_a_budget_filled_exactly_admits_every_item() {
    let io = Io::new();
    io.on(Kind::Open, 1, Plan::hold());
    let mut rig = Rig::start(&io, room_for(3, 10));
    for offset in [0, 10, 20] {
        rig.offer(offset, 10);
    }
    assert_eq!(rig.gaps(), []);
    rig.offer(30, 0); // even an empty item costs its overhead
    assert_eq!(rig.gaps(), [Opened(QueueOverflow)]);
    rig.held(Kind::Open).await;
    io.release();
    rig.until("the accepted items are written", |rig| {
        rig.io.writes() == [vec![0, 10, 20]]
    })
    .await;
    rig.stop().await;
}

/// A24: an item larger than the whole budget is omitted, even into an empty
/// queue.
#[tokio::test(start_paused = true)]
async fn a24_an_item_larger_than_the_budget_is_omitted() {
    let io = Io::new();
    let mut rig = Rig::start(&io, room_for(1, 10));
    rig.offer(0, 20);
    assert_eq!(rig.gaps(), [Opened(QueueOverflow)]);
    let finalized = rig.stop().await;
    assert_eq!(io.count(Kind::Write), 0);
    assert_eq!(
        rig.gaps(),
        [
            Opened(QueueOverflow),
            EndedByStop {
                reason: QueueOverflow,
                start: Some(0)
            }
        ]
    );
    assert_eq!(finalized.accounts, settled(20, 0, 20, 0));
}

/// A24: the size cap stays soft: an item larger than the cap is written
/// whole, alone in its segment.
#[tokio::test(start_paused = true)]
async fn a24_an_item_larger_than_the_size_cap_is_written_whole() {
    let io = Io::new();
    let mut rig = Rig::with(
        Source::new(&io).capped(15),
        DEFAULT_QUEUE_BUDGET,
        Timings::default(),
    );
    rig.offer(0, 20);
    rig.offer(20, 10);
    let finalized = rig.stop().await;
    assert_eq!(finalized.fault, None);
    assert_eq!(io.writes(), [vec![0], vec![20]]);
    assert_eq!(io.file_len(1), 20);
}

/// A25: rotation only moves forward: an item stamped before the current
/// period, from a clock stepped back, stays in the current file.
#[tokio::test(start_paused = true)]
async fn a25_a_clock_stepped_back_does_not_rotate_backward() {
    let io = Io::new();
    let mut rig = Rig::with(
        Source::new(&io).rotating(switch_at_105),
        DEFAULT_QUEUE_BUDGET,
        Timings::default(),
    );
    rig.offer_at(0, 10, at(0));
    rig.offer_at(10, 10, at(200)); // period "b"
    rig.offer_at(20, 10, at(50)); // stepped back into "a"
    rig.stop().await;
    assert_eq!(io.open_kinds(), [OpenKind::First, OpenKind::Rotation]);
    assert_eq!(io.writes(), [vec![0], vec![10, 20]]);
}

/// A25: where a loss begins is chosen by stream offset, and carries that
/// item's own time, even when the clock stepped back between items.
#[tokio::test(start_paused = true)]
async fn a25_a_loss_begins_at_the_earliest_offset_whatever_the_clock() {
    let io = Io::new();
    io.on(Kind::Write, 2, Plan::fail());
    let mut rig = Rig::start(&io, DEFAULT_QUEUE_BUDGET);
    rig.offer_at(100, 10, at(500));
    rig.offer_at(200, 10, at(300)); // the clock stepped back; this write fails
    rig.until("the gap opens", |rig| {
        rig.gaps().contains(&Opened(WriteFailed))
    })
    .await;
    sleep(Duration::from_secs(1)).await;
    rig.until("recording resumes", |rig| rig.io.count(Kind::Open) == 2)
        .await;
    rig.offer_at(300, 10, at(600));
    rig.until("the gap closes", |rig| {
        rig.gaps().iter().any(|gap| matches!(gap, Closed { .. }))
    })
    .await;
    let closed = rig
        .reports()
        .iter()
        .find_map(|report| match report {
            RecorderReport::GapClosed { start, .. } => Some(*start),
            _ => None,
        })
        .expect("the gap closed");
    assert_eq!(
        closed,
        Some(StreamPos {
            offset: 100,
            at: at(500)
        })
    );
    rig.stop().await;
}

/// A25: time passing with nothing to record opens no file.
#[tokio::test(start_paused = true)]
async fn a25_time_alone_opens_no_file() {
    let io = Io::new();
    let mut rig = Rig::with(
        Source::new(&io).rotating(switch_at_105),
        DEFAULT_QUEUE_BUDGET,
        Timings::default(),
    );
    sleep(Duration::from_secs(3 * 3600)).await;
    assert_eq!(io.count(Kind::Open), 1);
    assert_eq!(io.count(Kind::Write), 0);
    rig.stop().await;
}

// ---- A26–A27: what counts as a fault ----

/// A26: reopening works every time, but each candidate's confirmation fails.
/// That is one gap, the retry keeps backing off, and it is not instability.
#[tokio::test(start_paused = true)]
async fn a26_reopening_without_confirming_is_one_gap() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::fail());
    io.always(Kind::Flush, Plan::fail());
    let mut rig = Rig::quiet(&io, DEFAULT_QUEUE_BUDGET);
    rig.offer(0, 10);
    for n in 0..4u64 {
        let opens = n as usize + 2;
        rig.until_time("the next reopen", |rig| rig.io.count(Kind::Open) == opens)
            .await;
        rig.offer(100 * (n + 1), 10);
        rig.until("its confirmation fails", |rig| {
            rig.io.count(Kind::Flush) == n as usize + 1
        })
        .await;
    }

    assert_eq!(io.open_waits(), [1, 2, 4, 8]);
    assert_eq!(rig.gaps_without_detail(), [Opened(WriteFailed)]);
    assert!(!rig.recording().is_unstable());
    rig.stop().await;
}

/// A27: three separate gaps within ten minutes make the recording unstable;
/// retries then stay slow until it is stopped.
#[tokio::test(start_paused = true)]
async fn a27_three_separate_gaps_make_the_recording_unstable() {
    let io = Io::new();
    io.on_segment(Kind::Write, 1, 1, Plan::fail());
    for segment in 2..=4 {
        io.on_segment(Kind::Write, segment, 2, Plan::fail());
    }
    let mut rig = Rig::quiet(&io, DEFAULT_QUEUE_BUDGET);
    rig.offer(0, 10);
    for segment in 2..=4u32 {
        rig.until_time("the next reopen", |rig| {
            rig.io.count(Kind::Open) == segment as usize
        })
        .await;
        let base = 100 * u64::from(segment);
        rig.offer(base, 10); // the candidate: confirmed
        rig.offer(base + 10, 10); // fails: a new gap
        rig.until("the next gap opens", |rig| {
            rig.gaps()
                .iter()
                .filter(|gap| matches!(gap, Opened(_)))
                .count()
                == segment as usize
        })
        .await;
        if segment == 2 {
            assert!(!rig.recording().is_unstable(), "two gaps are not enough");
        }
    }
    rig.until_time("the fifth open", |rig| rig.io.count(Kind::Open) == 5)
        .await;

    assert!(rig.recording().is_unstable());
    assert_eq!(
        rig.count(|r| matches!(r, RecorderReport::Unstable { .. })),
        1
    );
    assert_eq!(io.open_waits(), [1, 1, 300, 300]);
    rig.stop().await;
}

// ---- A28–A29: what is reported ----

/// A28: reports nobody takes are dropped beyond a bound, but never silently:
/// the count of missed reports is kept, delivered, and in the final summary.
#[tokio::test(start_paused = true)]
async fn a28_missed_reports_are_counted_and_delivered() {
    let io = Io::new();
    let mut rig = Rig::with(
        Source::new(&io).capped(1),
        DEFAULT_QUEUE_BUDGET,
        Timings::default(),
    );
    for offset in (0..3000).step_by(10) {
        rig.offer(offset, 10); // each in a segment of its own
    }
    rig.until("every item is written", |rig| {
        rig.io.count(Kind::Write) == 300
    })
    .await;

    let missed = rig.recording().missing_notices();
    assert!(missed > 0);
    let reports = rig.recording().take_reports();
    // Where in the batch the notice comes is not part of the contract.
    assert!(reports.contains(&RecorderReport::MissingNotices { total: missed }));
    let finalized = rig.stop().await;
    assert_eq!(finalized.missing_notices, missed);
}

/// A29: a first open refused outright, with nothing offered, reports the
/// refusal alone: no gap, and no byte position.
#[tokio::test(start_paused = true)]
async fn a29_a_refused_first_open_with_nothing_offered_reports_only_that() {
    let io = Io::new();
    io.on(Kind::Open, 1, Plan::ends(Outcome::Terminal));
    let mut rig = Rig::start(&io, DEFAULT_QUEUE_BUDGET);
    rig.until("the refusal", |rig| {
        rig.recording().state() == RecordingState::Faulted
    })
    .await;
    rig.stop().await;
    assert!(
        matches!(rig.seen[..], [RecorderReport::CouldNotBegin { .. }]),
        "{:?}",
        rig.seen
    );
}

/// A29: a gap in which nothing was offered closes with no start and no gap
/// line.
#[tokio::test(start_paused = true)]
async fn a29_a_gap_that_lost_nothing_has_no_start_and_no_line() {
    let io = Io::new();
    io.on(
        Kind::Open,
        1,
        Plan::ends(Outcome::Retry(DestinationMissing)),
    );
    let mut rig = Rig::quiet(&io, DEFAULT_QUEUE_BUDGET);
    sleep(Duration::from_secs(1)).await;
    rig.until("the second open", |rig| rig.io.count(Kind::Open) == 2)
        .await;
    rig.offer(100, 10);
    rig.until("the gap closes", |rig| {
        rig.gaps().iter().any(|gap| matches!(gap, Closed { .. }))
    })
    .await;
    assert_eq!(io.kinds_in(2), [Kind::Open, Kind::Write, Kind::Flush]);
    assert_eq!(
        rig.gaps(),
        [
            Opened(DestinationMissing),
            Closed {
                reason: DestinationMissing,
                start: None,
                end: 100
            }
        ]
    );
    rig.stop().await;
}

// ---- the cost of confirming recovery ----

/// The extra flush is confined to recovery: healthy recording never flushes
/// per item, and each recovery adds exactly one flush. The queue never holds
/// more than its budget meanwhile.
#[tokio::test(start_paused = true)]
async fn the_recovery_flush_is_one_per_recovery_and_none_when_healthy() {
    let io = Io::new();
    // In each of the first five segments the second write fails, so
    // recoveries repeat.
    for segment in 1..=5 {
        io.on_segment(Kind::Write, segment, 2, Plan::fail());
    }
    let budget = room_for(4, 10);
    let mut rig = Rig::quiet(&io, budget);
    let mut offset = 0;
    for segment in 1..=5u32 {
        rig.until_time("the segment opens", |rig| {
            rig.io.count(Kind::Open) == segment as usize
        })
        .await;
        for _ in 0..2 {
            rig.offer(offset, 10);
            offset += 10;
        }
        rig.until("its second write fails", |rig| {
            rig.io.count(Kind::Write) == 2 * segment as usize
        })
        .await;
        let (_, peak, limit) = rig.recording().queue_depth();
        assert!(peak <= limit, "the queue stays within its budget");
    }
    // Four recoveries, each confirmed by one flush; the first segment was
    // never in a gap, so it was never flushed.
    assert_eq!(io.count(Kind::Flush), 4);
    assert!(io.kinds_in(1).iter().all(|kind| *kind != Kind::Flush));

    // Healthy recording: a hundred items, no flush until the stop.
    rig.until_time("the sixth segment opens", |rig| {
        rig.io.count(Kind::Open) == 6
    })
    .await;
    for _ in 0..100 {
        rig.offer(offset, 10);
        offset += 10;
        tokio::task::yield_now().await;
    }
    rig.until("the items are written", |rig| {
        rig.io.count(Kind::Write) == 10 + 100
    })
    .await;
    assert_eq!(
        io.count(Kind::Flush),
        5,
        "one flush confirms the sixth segment's recovery, and no more"
    );
    rig.stop().await;
}

// Further contract probes, added by the step 3 comparison.
#[tokio::test(start_paused = true)]
async fn x01_raw_capacity_is_charged_not_only_payload_length() {
    let io = Io::new();
    io.on(Kind::Open, 1, Plan::hold());
    let mut rig = Rig::quiet(&io, 128);
    rig.held(Kind::Open).await;
    let mut payload = Vec::with_capacity(4096);
    payload.push(7);
    let item = Arc::new(ReceivedData {
        channel_id: ChannelId::new(),
        payload,
        received_at: ChunkTime {
            monotonic: std::time::Instant::now(),
            wall_clock: at(0),
            wall_clock_source: ArrivalTimestampSource::PostRead,
        },
    });
    io.name(&item, 0);
    rig.recording.as_mut().unwrap().try_record(
        item,
        StreamPos {
            offset: 0,
            at: at(0),
        },
    );
    let accounts = rig.recording().accounts();
    assert_eq!(
        accounts.discarded, 1,
        "retained 4096-byte allocation cannot fit a 128-byte budget"
    );
    assert_eq!(accounts.queued, 0);
    io.release();
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn x02_empty_recovery_item_does_not_confirm_continuity() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::fail());
    let mut rig = Rig::quiet(&io, DEFAULT_QUEUE_BUDGET);
    gap_then_reopen(&mut rig).await;
    rig.offer(100, 0);
    rig.until("empty write finishes", |r| r.io.count(Kind::Write) == 2)
        .await;
    rig.stop().await;
    assert!(
        !rig.reports()
            .iter()
            .any(|r| matches!(r, RecorderReport::GapClosed { .. })),
        "zero payload cannot be the first recovered byte"
    );
    assert_eq!(
        io.count(Kind::MarkGap),
        0,
        "no gap annotation without a nonempty recovery candidate"
    );
}

struct HugeLength;
impl listener::record::RecordItem for HugeLength {
    fn byte_len(&self) -> usize {
        usize::MAX - 128
    }
}
struct NeverOpen;
#[async_trait::async_trait]
impl SegmentSource<HugeLength> for NeverOpen {
    async fn open(
        &mut self,
        _: OpenRequest,
    ) -> Result<Box<dyn RecorderWriter<HugeLength>>, OpenError> {
        std::future::pending().await
    }
}
#[tokio::test(start_paused = true)]
async fn x05_account_exhaustion_is_represented_or_explicitly_terminal() {
    // Synthetic logical lengths exercise lifetime-counter exhaustion without
    // allocating exabytes. No writer ever observes this test-only item.
    let mut recording = start_recording(NeverOpen, 0, quiet());
    let length = (usize::MAX - 128) as u128;
    recording.try_record(
        HugeLength,
        StreamPos {
            offset: 0,
            at: at(0),
        },
    );
    recording.try_record(
        HugeLength,
        StreamPos {
            offset: 1,
            at: at(1),
        },
    );
    let a = recording.accounts();
    assert!(
        a.offered == 2 * length || recording.state() == RecordingState::Faulted,
        "counter exhaustion must not silently erase an offer while remaining live: {a:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn x03_failed_write_closes_admission_before_cleanup_returns() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::fail());
    io.on(Kind::Finalize, 1, Plan::hold());
    let mut rig = Rig::quiet(&io, DEFAULT_QUEUE_BUDGET);
    rig.offer(0, 10);
    rig.held(Kind::Finalize).await;
    rig.offer(10, 10);
    let accounts = rig.recording().accounts();
    assert_eq!(
        accounts.uncertain, 10,
        "failed attempt is uncertain even if cleanup hangs"
    );
    assert_eq!(
        accounts.discarded, 10,
        "offers during failed-writer cleanup are omitted"
    );
    assert_eq!(accounts.queued, 0);
    io.release();
    rig.stop().await;
}

// A per-item oracle built from observed I/O outcomes, independent of either
// state machine. This checks settled accounting and event balance; it does
// not independently decide which offers admission should accept. The exact
// admission policy is tested by the deterministic boundary cases above.
#[tokio::test(start_paused = true)]
async fn y01_same_128_generated_traces_match_the_settled_item_oracle() {
    for seed in 1u64..=128 {
        let mut random = seed;
        let mut draw = || {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random
        };
        let io = Io::new();
        for kind in [
            Kind::Open,
            Kind::MarkGap,
            Kind::Write,
            Kind::Flush,
            Kind::Finalize,
        ] {
            for nth in 1..=100 {
                let fail = draw().is_multiple_of(7);
                let outcome = if fail {
                    if kind == Kind::Open {
                        Outcome::Retry(DestinationMissing)
                    } else {
                        Outcome::Fail
                    }
                } else {
                    Outcome::Ok
                };
                io.on(kind, nth, Plan::hold_then(outcome));
            }
            io.always(kind, Plan::hold());
        }
        let mut rig = Rig::with(
            Source::new(&io).capped(25),
            250,
            Timings {
                flush: Duration::from_millis(30),
                retry: listener::retry::Backoff {
                    first: Duration::from_millis(1),
                    max: Duration::from_millis(4),
                },
                unstable_after: usize::MAX,
                ..quiet()
            },
        );
        let mut lengths = std::collections::BTreeMap::new();
        for step in 0..160u64 {
            match draw() % 4 {
                0 | 1 => {
                    let len = (draw() % 17) as usize;
                    lengths.insert(step, len as u128);
                    rig.offer(step, len);
                }
                2 => {
                    if io.held().is_some() {
                        io.release();
                    }
                }
                _ => tokio::time::advance(Duration::from_millis(10)).await,
            }
            tokio::task::yield_now().await;
            let a = rig.recording().accounts();
            assert_eq!(
                a.offered,
                a.queued + a.in_flight + a.buffered + a.confirmed + a.discarded + a.uncertain,
                "seed {seed}, step {step}"
            );
            assert!(rig.recording().queue_depth().0 <= 250, "seed {seed}");
        }
        let stop = rig.stop_in_background();
        for _ in 0..2000 {
            if stop.is_finished() {
                break;
            }
            if io.held().is_some() {
                io.release();
            }
            tokio::task::yield_now().await;
        }
        assert!(stop.is_finished(), "seed {seed}: Stop did not settle");
        let final_state = rig.finish(stop).await;
        let mut fate: std::collections::BTreeMap<u64, u8> =
            lengths.keys().map(|id| (*id, 0)).collect();
        let mut last_write = None;
        for op in io.ops() {
            assert!(op.completed, "seed {seed}: unsettled effect");
            match op.kind {
                Kind::Write => {
                    let id = op.offset.unwrap();
                    assert_eq!(fate[&id], 0, "seed {seed}: duplicate payload attempt");
                    assert!(
                        last_write.is_none_or(|last| id > last),
                        "seed {seed}: reordered writes"
                    );
                    last_write = Some(id);
                    if matches!(op.outcome, Outcome::Ok) {
                        fate.insert(id, 1);
                    } else {
                        fate.insert(id, 3);
                        for state in fate.values_mut() {
                            if *state == 1 {
                                *state = 3;
                            }
                        }
                    }
                }
                Kind::Flush | Kind::Finalize => {
                    for state in fate.values_mut() {
                        if *state == 1 {
                            *state = if matches!(op.outcome, Outcome::Ok) {
                                2
                            } else {
                                3
                            };
                        }
                    }
                }
                _ => {}
            }
        }
        let sum = |state| {
            fate.iter()
                .filter(|(_, s)| **s == state)
                .map(|(id, _)| lengths[id])
                .sum::<u128>()
        };
        let expected = Accounts {
            offered: lengths.values().sum(),
            confirmed: sum(2),
            discarded: sum(0),
            uncertain: sum(3),
            ..Default::default()
        };
        assert_eq!(final_state.accounts, expected, "seed {seed}: item oracle");
        let gaps = rig.gaps_without_detail();
        assert_eq!(
            gaps.iter().filter(|g| matches!(g, Opened(_))).count(),
            gaps.iter()
                .filter(|g| matches!(
                    g,
                    Closed { .. } | EndedByStop { .. } | EndedByRefusal { .. }
                ))
                .count(),
            "seed {seed}: unmatched episode"
        );
    }
}
