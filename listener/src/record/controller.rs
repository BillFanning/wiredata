//! Recording continuity (listener ADR-093).
//!
//! A single gate owns admission, payload accounts, gap episodes and effect
//! completion. The worker alone owns the file writer and awaits one operation
//! at a time. No I/O runs under the gate. Queue reservations remain charged
//! until their payload allocations are released, including during writes.
//!
//! Reopening admits recovery candidates; only a successful flush or finalize
//! confirms continuity. A later overflow remains provisional until the candidate
//! is confirmed, so retries cannot manufacture extra gap episodes.
//!
//! Segment selection remains in [`SegmentSource`]. File buffering, sidecars,
//! and destination acquisition keep their existing implementations.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::{GapMark, RecorderWriter};
#[cfg(any(test, feature = "recorder-model"))]
#[doc(hidden)]
pub mod model;
mod state;
use crate::core::{GapReason, RecordError, RecordingState};
use crate::display::RenderedOutput;
use crate::transport::ReceivedData;
#[cfg(feature = "loom")]
use loom::sync::{Mutex as GateMutex, MutexGuard as GateGuard};
pub use state::Accounts;
#[cfg(not(feature = "loom"))]
use std::sync::{Mutex as GateMutex, MutexGuard as GateGuard};

/// Where an item sits in the Channel's received stream: the stream offset of
/// its first byte (§25) and its arrival wall-clock time. Gap records carry one
/// at each end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamPos {
    pub offset: u64,
    pub at: SystemTime,
}

/// What the controller needs to know about a queued item.
pub trait RecordItem: Send + Sync + 'static {
    /// Payload bytes this item adds to its file, used for payload accounting.
    fn byte_len(&self) -> usize;

    /// Backing allocation retained by this item, excluding the fixed item
    /// overhead. Custom item types with spare capacity should override this.
    fn retained_bytes(&self) -> usize {
        self.byte_len()
    }
}

impl RecordItem for Arc<ReceivedData> {
    fn byte_len(&self) -> usize {
        self.payload.len()
    }
    fn retained_bytes(&self) -> usize {
        self.payload.capacity()
    }
}

impl RecordItem for RenderedOutput {
    fn byte_len(&self) -> usize {
        self.text.len()
    }
    fn retained_bytes(&self) -> usize {
        self.text.capacity()
    }
}

/// Bookkeeping each queued item costs beyond its bytes, so a stream of tiny
/// chunks is bounded as honestly as a stream of large ones.
pub const PER_ITEM_OVERHEAD: usize = 64;

/// The default queue budget per recording, in bytes (ADR-043, §79).
pub const DEFAULT_QUEUE_BUDGET: usize = 8 * 1024 * 1024;

const OVERFLOW_DETAIL: &str = "the recording queue filled faster than the disk drained it";

/// Why a segment is being opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenKind {
    /// First file of an enable. Later enables in a run continue the recording (§55).
    First,
    /// A new rotation period began (§59).
    Rotation,
    /// The current file reached its size cap (§59).
    SizeCap,
    /// Recording resumes after a gap (§56.1).
    Recovery,
}

/// A request for the next segment.
#[derive(Clone, Debug)]
pub struct OpenRequest {
    pub kind: OpenKind,
    /// The rotation period the segment belongs to, when the recording rotates.
    pub period: Option<String>,
}

/// Why a segment could not be opened.
#[derive(Debug)]
pub enum OpenError {
    /// Retrying cannot fix it: the user must act (§55). Only meaningful for the
    /// first open of an enable.
    Terminal(RecordError),
    /// It may work later: the recording waits in a gap and tries again.
    Retry {
        reason: GapReason,
        error: RecordError,
    },
}

/// Where a recording's segments come from.
#[async_trait::async_trait]
pub trait SegmentSource<I: RecordItem>: Send + 'static {
    /// The rotation period of an item arriving at `at`; `None` when the
    /// recording does not rotate. Periods compare as strings in time order.
    fn period_of(&self, _at: SystemTime) -> Option<String> {
        None
    }

    /// The soft size cap per segment, in bytes (§59); `None` for no cap.
    fn size_cap(&self) -> Option<u64> {
        None
    }

    /// Open the next segment.
    async fn open(&mut self, request: OpenRequest)
        -> Result<Box<dyn RecorderWriter<I>>, OpenError>;

    /// Let go of what the source holds, such as its destination lock, and
    /// wait until it is closed. Called once, after the last segment has
    /// been dropped, before the recording reports its end, so a recording
    /// begun next can lock the destination again.
    async fn release(&mut self) {}
}

/// What a recording tells the pipeline, which turns each into a diagnostic and
/// an event-log line (§56.1).
#[derive(Clone, Debug, PartialEq)]
pub enum RecorderReport {
    /// More evidence for the current gap; does not count another episode.
    /// `reason` is this trouble's own cause.
    GapDetail { reason: GapReason, detail: String },
    /// A first-open refusal ended an existing episode.
    GapEndedByRefusal {
        reason: GapReason,
        start: Option<StreamPos>,
    },
    /// Continuity evidence was lost from the bounded report queue.
    MissingNotices { total: u64 },
    /// An accounting boundary could not be represented.
    AccountingFailed,
    /// A segment opened; `kind` says why.
    SegmentOpened {
        path: Option<PathBuf>,
        kind: OpenKind,
    },
    /// A gap began: bytes are being omitted.
    GapOpened { reason: GapReason, detail: String },
    /// A gap ended: recording resumed with the byte at `end`. `start` is the
    /// earliest affected offered position; uncertain bytes may exist on disk.
    GapClosed {
        reason: GapReason,
        start: Option<StreamPos>,
        end: StreamPos,
    },
    /// The recording ended while in a gap.
    GapEndedByStop {
        reason: GapReason,
        start: Option<StreamPos>,
    },
    /// Faults are repeating — `faults` of them within `window` — so retries
    /// slow to `retry`, and the recording stays marked unstable until it is
    /// stopped.
    Unstable {
        faults: usize,
        window: Duration,
        retry: Duration,
    },
    /// The first open failed in a way retrying cannot fix (§55).
    CouldNotBegin { detail: String },
    /// Opening a file to append repaired its timestamp index (§57).
    IndexRepaired {
        path: Option<PathBuf>,
        detail: String,
    },
}

/// How the controller paces retries and flushes. Tests shorten them.
#[derive(Clone, Copy, Debug)]
pub struct Timings {
    /// The wait after a fault, doubling to its longest (`crate::retry`).
    pub retry: crate::retry::Backoff,
    /// Faults within this window count toward instability.
    pub unstable_window: Duration,
    /// This many faults within the window mark the recording unstable.
    pub unstable_after: usize,
    /// The wait between retries once unstable.
    pub unstable_retry: Duration,
    /// How often buffered output is flushed to the OS (§56).
    pub flush: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            retry: crate::retry::Backoff::default(),
            unstable_window: Duration::from_secs(10 * 60),
            unstable_after: 3,
            unstable_retry: Duration::from_secs(5 * 60),
            flush: Duration::from_secs(1),
        }
    }
}

/// How a recording ended.
#[derive(Debug, Default)]
pub struct Finalized {
    /// Final payload classifications.
    pub accounts: Accounts,
    /// Episodes created, independently of report delivery.
    pub gap_episodes: u64,
    /// Lost reports; a nonzero count makes the continuity evidence incomplete.
    pub missing_notices: u64,
    /// Set when the stop was not clean — accepted data truncated, or the
    /// finalize failed — so it never reads as clean (§56.1).
    pub fault: Option<String>,
    /// A terminal Begin refusal already explains the discarded queue.
    /// Keep this fact even when its report was polled before retirement.
    pub refused: bool,
    /// Reports not yet taken, including any the stop itself made.
    pub reports: Vec<RecorderReport>,
}

/// Keep at most this many unread reports; older ones are dropped first. The
/// pipeline drains them every loop pass, so this bounds a wedged reader only.
const MAX_PENDING_REPORTS: usize = 256;

struct Queued<I> {
    item: I,
    ticket: state::Ticket,
}

enum Command {
    Overflowed,
}

struct Shared {
    gate: GateMutex<state::State>,
    file: Mutex<Option<PathBuf>>,
    file_len: AtomicU64,
    #[cfg(test)]
    hook: Mutex<Option<TestHook>>,
}

#[cfg(test)]
type TestHook = Arc<dyn Fn(Checkpoint) + Send + Sync>;

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Checkpoint {
    AfterAccepting,
    AfterOverflowed,
    AfterGapState,
    OpenAfterOverflowCheck,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn gate_lock<T>(mutex: &GateMutex<T>) -> GateGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Shared {
    fn new(timings: Timings) -> Self {
        Self {
            gate: GateMutex::new(state::State::new(timings)),
            file: Mutex::new(None),
            file_len: AtomicU64::new(0),
            #[cfg(test)]
            hook: Mutex::new(None),
        }
    }
    fn state(&self) -> RecordingState {
        gate_lock(&self.gate).state()
    }
    #[cfg(test)]
    fn accepting(&self) -> bool {
        gate_lock(&self.gate).accepting()
    }
    fn overflowed(&self) -> bool {
        gate_lock(&self.gate).overflowed()
    }
    #[cfg(test)]
    fn checkpoint(&self, point: Checkpoint) {
        let hook = lock(&self.hook).clone();
        if let Some(hook) = hook {
            hook(point);
        }
    }
    fn report(&self, report: RecorderReport) {
        gate_lock(&self.gate).report(report);
    }
}

/// A bounded, nonblocking producer handle. The gate commits admission and
/// queue ownership together; the worker alone owns the writer.
pub struct Recording<I: RecordItem> {
    items: mpsc::UnboundedSender<Queued<I>>,
    commands: mpsc::UnboundedSender<Command>,
    terminate: Option<oneshot::Sender<()>>,
    shared: Arc<Shared>,
    task: JoinHandle<Option<String>>,
    budget: usize,
}

impl<I: RecordItem> Recording<I> {
    pub fn state(&self) -> RecordingState {
        self.shared.state()
    }
    pub fn current_file(&self) -> Option<PathBuf> {
        lock(&self.shared.file).clone()
    }
    pub fn bytes_written(&self) -> u64 {
        self.shared.file_len.load(Ordering::Relaxed)
    }
    pub fn is_unstable(&self) -> bool {
        gate_lock(&self.shared.gate).unstable()
    }
    pub fn take_reports(&self) -> Vec<RecorderReport> {
        gate_lock(&self.shared.gate).take_reports()
    }
    /// Payload classifications for this recording session.
    pub fn accounts(&self) -> Accounts {
        gate_lock(&self.shared.gate).accounts()
    }
    /// Gap episodes created, independently of report delivery.
    pub fn gap_episodes(&self) -> u64 {
        gate_lock(&self.shared.gate).episodes()
    }
    /// Reports lost to the bounded notice queue. A nonzero value is permanent.
    pub fn missing_notices(&self) -> u64 {
        gate_lock(&self.shared.gate).missing_notices()
    }
    /// Retained item bytes plus overhead, including the current I/O item.
    pub fn queue_depth(&self) -> (usize, usize, usize) {
        let (current, peak) = gate_lock(&self.shared.gate).depth();
        (current, peak, self.budget)
    }
    pub fn try_record(&mut self, item: I, pos: StreamPos) {
        // byte_len is application code, so evaluate it outside the gate.
        let len = item.byte_len();
        let retained = item.retained_bytes();
        let mut gate = gate_lock(&self.shared.gate);
        let overflowed = gate.overflowed();
        let mut rejected_item = None;
        if let Some(ticket) = gate.offer(len, retained, pos, self.budget, Instant::now()) {
            if let Err(rejected) = self.items.send(Queued { item, ticket }) {
                gate.enqueue_failed(ticket, Instant::now());
                rejected_item = Some(rejected.0);
            }
        } else if !overflowed && gate.overflowed() {
            #[cfg(test)]
            {
                self.shared.checkpoint(Checkpoint::AfterAccepting);
                self.shared.checkpoint(Checkpoint::AfterOverflowed);
                self.shared.checkpoint(Checkpoint::AfterGapState);
            }
            let _ = self.commands.send(Command::Overflowed);
        }
        drop(gate);
        if let Some(queued) = rejected_item {
            let ticket = queued.ticket;
            // A RecordItem can implement Drop. Never invoke it under the gate,
            // and keep its reservation until the allocation has been released.
            drop(queued);
            gate_lock(&self.shared.gate).release(ticket);
        }
    }
    pub async fn finalize(mut self) -> Finalized {
        gate_lock(&self.shared.gate).request_stop();
        if let Some(terminate) = self.terminate.take() {
            let _ = terminate.send(());
        }
        drop(self.items);
        let joined = self.task.await;
        let completed = joined.is_ok();
        let mut fault = match joined {
            Ok(fault) => fault,
            Err(join) => {
                let mut gate = gate_lock(&self.shared.gate);
                gate.worker_failed();
                Some(format!("the recording task failed: {join}"))
            }
        };
        let mut gate = gate_lock(&self.shared.gate);
        if gate.stop_failed() && fault.is_none() {
            fault = Some("accepted recording work was not confirmed".to_owned());
        }
        let accounts = gate.accounts();
        let gap_episodes = gate.episodes();
        gate.finish();
        let missing_notices = gate.missing_notices();
        Finalized {
            fault,
            refused: gate.refused && completed,
            reports: gate.take_reports(),
            accounts,
            gap_episodes,
            missing_notices,
        }
    }
}

pub fn start_recording<I, S>(source: S, budget: usize, timings: Timings) -> Recording<I>
where
    I: RecordItem,
    S: SegmentSource<I>,
{
    let (items_tx, items_rx) = mpsc::unbounded_channel();
    let (commands_tx, commands_rx) = mpsc::unbounded_channel();
    let (terminate_tx, terminate_rx) = oneshot::channel();
    let shared = Arc::new(Shared::new(timings));
    let controller = Controller::new(source, Arc::clone(&shared), timings);
    #[expect(
        clippy::disallowed_methods,
        reason = "Recording's finish awaits it; a panic is reported as the recording task failing"
    )]
    let task = tokio::spawn(controller.run(items_rx, commands_rx, terminate_rx));
    Recording {
        items: items_tx,
        commands: commands_tx,
        terminate: Some(terminate_tx),
        shared,
        task,
        budget,
    }
}

/// Resource owner and serial I/O driver. Every effect completes before another
/// is dispatched, so operation identities are unnecessary inside this worker.
struct Controller<I: RecordItem, S: SegmentSource<I>> {
    source: S,
    shared: Arc<Shared>,
    timings: Timings,
    segment: Option<Box<dyn RecorderWriter<I>>>,
    period: Option<String>,
    backoff: Duration,
    retry_at: Option<Instant>,
    flush_at: Instant,
    last_fault: Option<String>,
}

enum Flow {
    Continue,
    Stop(Option<String>),
}

impl<I: RecordItem, S: SegmentSource<I>> Controller<I, S> {
    fn new(source: S, shared: Arc<Shared>, timings: Timings) -> Self {
        Self {
            source,
            shared,
            timings,
            segment: None,
            period: None,
            backoff: timings.retry.first,
            retry_at: Some(Instant::now()),
            flush_at: Instant::now() + timings.flush,
            last_fault: None,
        }
    }

    async fn run(
        mut self,
        mut items: mpsc::UnboundedReceiver<Queued<I>>,
        mut commands: mpsc::UnboundedReceiver<Command>,
        mut terminate: oneshot::Receiver<()>,
    ) -> Option<String> {
        let fault = self.drive(&mut items, &mut commands, &mut terminate).await;
        drop(self.segment.take());
        self.source.release().await;
        fault
    }

    async fn drive(
        &mut self,
        items: &mut mpsc::UnboundedReceiver<Queued<I>>,
        commands: &mut mpsc::UnboundedReceiver<Command>,
        terminate: &mut oneshot::Receiver<()>,
    ) -> Option<String> {
        loop {
            if gate_lock(&self.shared.gate).stopping() {
                return self.stop(items).await;
            }
            if self.segment.is_none() && self.retry_at.is_some_and(|at| Instant::now() >= at) {
                if let Flow::Stop(fault) = self.open_next(items).await {
                    return fault;
                }
                continue;
            }
            if self.segment.is_some() && Instant::now() >= self.flush_at {
                self.flush(items).await;
                continue;
            }
            let retry_at = self.retry_at.filter(|_| self.segment.is_none());
            tokio::select! {
                biased;
                _ = &mut *terminate => return self.stop(items).await,
                Some(command) = commands.recv() => self.on_command(command, items).await,
                _ = tokio::time::sleep_until(self.flush_at), if self.segment.is_some() => {},
                maybe = items.recv() => match maybe {
                    Some(queued) => self.on_item(queued, items).await,
                    None => return self.stop(items).await,
                },
                _ = tokio::time::sleep_until(retry_at.unwrap_or_else(Instant::now)), if retry_at.is_some() => {}
            }
        }
    }

    async fn open_next(&mut self, items: &mut mpsc::UnboundedReceiver<Queued<I>>) -> Flow {
        let kind = if gate_lock(&self.shared.gate).first() {
            OpenKind::First
        } else {
            OpenKind::Recovery
        };
        // A clock adjustment during an outage cannot move recording back to
        // a period this session has already left.
        let period = self
            .source
            .period_of(SystemTime::now())
            .max(self.period.clone());
        self.open(kind, period, items).await
    }

    async fn open(
        &mut self,
        kind: OpenKind,
        period: Option<String>,
        items: &mut mpsc::UnboundedReceiver<Queued<I>>,
    ) -> Flow {
        self.retry_at = None;
        gate_lock(&self.shared.gate).opening();
        match self
            .source
            .open(OpenRequest {
                kind,
                period: period.clone(),
            })
            .await
        {
            Ok(mut segment) => {
                let repaired = segment.take_open_note();
                let path = segment.path().map(PathBuf::from);
                *lock(&self.shared.file) = path.clone();
                self.shared
                    .file_len
                    .store(segment.bytes_written(), Ordering::Relaxed);
                self.segment = Some(segment);
                self.period = period.or(self.period.take());
                self.flush_at = Instant::now() + self.timings.flush;
                let mut gate = gate_lock(&self.shared.gate);
                #[cfg(test)]
                self.shared.checkpoint(Checkpoint::OpenAfterOverflowCheck);
                gate.opened();
                gate.report(RecorderReport::SegmentOpened {
                    path: path.clone(),
                    kind,
                });
                if let Some(detail) = repaired {
                    gate.report(RecorderReport::IndexRepaired { path, detail });
                }
                Flow::Continue
            }
            Err(OpenError::Terminal(error)) if gate_lock(&self.shared.gate).first() => {
                self.last_fault = Some(error.to_string());
                // Close admission before draining, including when the producer
                // is on another thread. Refusal is a completed session.
                gate_lock(&self.shared.gate).request_stop();
                self.discard_queue(items);
                gate_lock(&self.shared.gate).terminal_begin(error.to_string());
                Flow::Stop(None)
            }
            Err(OpenError::Terminal(error)) => {
                self.settle_failure(GapReason::OpenFailed, error.to_string(), None, items, true)
                    .await;
                Flow::Continue
            }
            Err(OpenError::Retry { reason, error }) => {
                self.settle_failure(reason, error.to_string(), None, items, true)
                    .await;
                Flow::Continue
            }
        }
    }

    fn discard_queue(&mut self, items: &mut mpsc::UnboundedReceiver<Queued<I>>) {
        while let Ok(queued) = items.try_recv() {
            let ticket = queued.ticket;
            drop(queued);
            let mut gate = gate_lock(&self.shared.gate);
            gate.discard(ticket);
            gate.release(ticket);
        }
    }

    async fn on_item(&mut self, queued: Queued<I>, items: &mut mpsc::UnboundedReceiver<Queued<I>>) {
        self.write_item(queued, items).await;
        self.end_after_overflow(items).await;
    }

    async fn write_item(
        &mut self,
        queued: Queued<I>,
        items: &mut mpsc::UnboundedReceiver<Queued<I>>,
    ) {
        let mut queued = queued;
        loop {
            let ticket = queued.ticket;
            let attempted = self.write_owned(&queued, items).await;
            // Drop the allocation before making its reservation reusable.
            drop(queued);
            let (confirm, stopping) = {
                let mut gate = gate_lock(&self.shared.gate);
                if !attempted {
                    gate.discard(ticket);
                }
                gate.release(ticket);
                (gate.confirmation_due(), gate.stopping())
            };
            if !confirm || (stopping && items.is_empty()) {
                return;
            }
            // Inspect the next accepted item without attempting its payload.
            // Its required rotation close can confirm the candidate; otherwise
            // write_owned performs the recovery flush before dispatching it.
            match items.try_recv() {
                Ok(next) => queued = next,
                Err(_) => {
                    self.flush(items).await;
                    return;
                }
            }
        }
    }

    /// False means the payload was never dispatched and must be discarded.
    async fn write_owned(
        &mut self,
        queued: &Queued<I>,
        items: &mut mpsc::UnboundedReceiver<Queued<I>>,
    ) -> bool {
        let ticket = queued.ticket;
        if self.segment.is_none() {
            self.last_fault
                .get_or_insert_with(|| "accepted recording data could not be written".to_owned());
            return false;
        }
        let next_period = self.source.period_of(ticket.pos.at);
        let rotation = next_period
            .as_ref()
            .is_some_and(|next| self.period.as_ref().is_some_and(|current| next > current));
        let capped = match (self.source.size_cap(), self.segment.as_ref()) {
            (Some(cap), Some(segment)) => {
                let len = segment.bytes_written();
                len > 0
                    && (ticket.len > u64::MAX as u128
                        || len
                            .checked_add(ticket.len as u64)
                            .is_none_or(|total| total > cap))
            }
            _ => false,
        };
        if rotation || capped {
            if let Some(detail) = self.end_segment().await {
                self.failed(GapReason::WriteFailed, detail, Some(ticket.pos), items)
                    .await;
                return false;
            }
            let kind = if rotation {
                OpenKind::Rotation
            } else {
                OpenKind::SizeCap
            };
            let period = if rotation {
                next_period
            } else {
                self.period.clone()
            };
            if let Flow::Stop(_) = self.open(kind, period, items).await {
                return false;
            }
        }
        if Instant::now() >= self.flush_at || gate_lock(&self.shared.gate).confirmation_due() {
            self.flush(items).await;
        }
        let Some(segment) = self.segment.as_mut() else {
            return false;
        };
        let marker = gate_lock(&self.shared.gate).marker(ticket);
        if let Some(marker) = marker {
            if let Err(error) = segment.mark_gap(&marker).await {
                self.failed(
                    GapReason::WriteFailed,
                    error.to_string(),
                    Some(ticket.pos),
                    items,
                )
                .await;
                return false;
            }
        }
        gate_lock(&self.shared.gate).dispatch(ticket);
        match segment.write(&queued.item).await {
            Ok(()) => {
                self.shared
                    .file_len
                    .store(segment.bytes_written(), Ordering::Relaxed);
                gate_lock(&self.shared.gate).written();
            }
            Err(error) => {
                self.failed(
                    GapReason::WriteFailed,
                    error.to_string(),
                    Some(ticket.pos),
                    items,
                )
                .await
            }
        }
        true
    }

    fn schedule_retry(&mut self) {
        let gate = gate_lock(&self.shared.gate);
        if gate.stopping() {
            self.retry_at = None;
            return;
        }
        let delay = if gate.unstable() {
            self.timings.unstable_retry
        } else {
            let delay = self.backoff;
            self.backoff = self.timings.retry.after(delay);
            delay
        };
        self.retry_at = Some(Instant::now() + delay);
    }

    async fn failed(
        &mut self,
        reason: GapReason,
        detail: String,
        start: Option<StreamPos>,
        items: &mut mpsc::UnboundedReceiver<Queued<I>>,
    ) {
        self.settle_failure(reason, detail, start, items, false)
            .await;
    }

    /// Settle a failed operation; `open` when it was an open, which inside a
    /// gap already open is a retry and adds no detail notice.
    async fn settle_failure(
        &mut self,
        reason: GapReason,
        detail: String,
        start: Option<StreamPos>,
        items: &mut mpsc::UnboundedReceiver<Queued<I>>,
        open: bool,
    ) {
        {
            let mut gate = gate_lock(&self.shared.gate);
            if open {
                gate.open_failed(reason, &detail, Instant::now());
            } else {
                gate.fail(reason, &detail, start, Instant::now());
            }
        }
        self.last_fault = Some(detail);
        self.discard_queue(items);
        // Failure classification precedes disposal. Cleanup success never
        // confirms an earlier failed payload/flush/index operation.
        if let Some(mut segment) = self.segment.take() {
            if let Err(error) = segment.finalize().await {
                self.shared.report(RecorderReport::GapDetail {
                    reason,
                    detail: format!("cleanup failed: {error}"),
                });
            }
        }
        self.clear_file();
        self.schedule_retry();
    }

    fn clear_file(&self) {
        *lock(&self.shared.file) = None;
        self.shared.file_len.store(0, Ordering::Relaxed);
    }

    async fn flush(&mut self, items: &mut mpsc::UnboundedReceiver<Queued<I>>) {
        let Some(segment) = self.segment.as_mut() else {
            return;
        };
        gate_lock(&self.shared.gate).confirming(false);
        match segment.flush().await {
            Ok(()) => {
                if gate_lock(&self.shared.gate).confirmed() {
                    self.backoff = self.timings.retry.first;
                }
                self.flush_at = Instant::now() + self.timings.flush;
            }
            Err(error) => {
                self.failed(GapReason::WriteFailed, error.to_string(), None, items)
                    .await
            }
        }
    }

    async fn end_segment(&mut self) -> Option<String> {
        let mut segment = self.segment.take()?;
        gate_lock(&self.shared.gate).confirming(true);
        let failure = match segment.finalize().await {
            Ok(()) => {
                if gate_lock(&self.shared.gate).confirmed() {
                    self.backoff = self.timings.retry.first;
                }
                None
            }
            Err(error) => Some(format!(
                "finalize failed: the segment could not be finalized: {error}"
            )),
        };
        self.clear_file();
        failure
    }

    async fn end_after_overflow(&mut self, items: &mut mpsc::UnboundedReceiver<Queued<I>>) {
        if self.shared.overflowed() && items.is_empty() {
            if let Some(detail) = self.end_segment().await {
                self.failed(GapReason::WriteFailed, detail, None, items)
                    .await;
            } else {
                gate_lock(&self.shared.gate).overflow_drained();
                self.schedule_retry();
            }
        }
    }

    async fn on_command(
        &mut self,
        command: Command,
        items: &mut mpsc::UnboundedReceiver<Queued<I>>,
    ) {
        match command {
            Command::Overflowed => self.end_after_overflow(items).await,
        }
    }

    async fn stop(&mut self, items: &mut mpsc::UnboundedReceiver<Queued<I>>) -> Option<String> {
        gate_lock(&self.shared.gate).request_stop();
        self.last_fault = None;
        self.retry_at = None;
        // A Stop before initial dispatch may open once to save accepted work.
        if self.segment.is_none() && !items.is_empty() && gate_lock(&self.shared.gate).first() {
            self.open_next(items).await;
        }
        while let Ok(queued) = items.try_recv() {
            self.write_item(queued, items).await;
        }
        if let Some(detail) = self.end_segment().await {
            self.failed(GapReason::WriteFailed, detail, None, items)
                .await;
        }
        let mut gate = gate_lock(&self.shared.gate);
        if gate.stop_failed() {
            self.last_fault.get_or_insert_with(|| {
                "recording stopped with accepted work unconfirmed or discarded".to_owned()
            });
        }
        gate.finish();
        drop(gate);
        self.last_fault.take()
    }
}

#[cfg(all(test, feature = "loom"))]
mod loom_tests {
    use super::*;
    use loom::sync::Arc;
    use loom::thread;
    use std::collections::VecDeque;

    fn pos(offset: u64) -> StreamPos {
        StreamPos {
            offset,
            at: SystemTime::UNIX_EPOCH,
        }
    }
    type Queue = GateMutex<VecDeque<state::Ticket>>;

    fn consume(gate: &GateMutex<state::State>, queue: &Queue) {
        // Match the production protocol: receiving transfers ownership but
        // does not release the reservation. Never hold the queue lock while
        // acquiring the state gate.
        let ticket = gate_lock(queue).pop_front();
        if let Some(ticket) = ticket {
            gate_lock(gate).dispatch(ticket);
            gate_lock(gate).written();
            {
                let mut state = gate_lock(gate);
                state.confirming(false);
                state.confirmed();
                state.release(ticket);
            }
        }
    }

    #[test]
    fn loom_offer_against_failed_write_settles_every_reservation() {
        loom::model(|| {
            let gate = Arc::new(GateMutex::new(state::State::new(Timings::default())));
            let queue = Arc::new(Queue::new(VecDeque::new()));
            let in_flight = {
                let mut state = gate_lock(&gate);
                state.opening();
                state.opened();
                let ticket = state.offer(1, 1, pos(0), 130, Instant::now()).unwrap();
                state.dispatch(ticket);
                ticket
            };
            let producer = {
                let gate = gate.clone();
                let queue = queue.clone();
                thread::spawn(move || {
                    let mut state = gate_lock(&gate);
                    if let Some(ticket) = state.offer(1, 1, pos(1), 130, Instant::now()) {
                        gate_lock(&queue).push_back(ticket);
                    }
                })
            };
            let worker = {
                let gate = gate.clone();
                let queue = queue.clone();
                thread::spawn(move || {
                    {
                        let mut state = gate_lock(&gate);
                        state.fail(GapReason::WriteFailed, "write failed", None, Instant::now());
                        state.release(in_flight);
                    }
                    let ticket = gate_lock(&queue).pop_front();
                    if let Some(ticket) = ticket {
                        let mut state = gate_lock(&gate);
                        state.discard(ticket);
                        state.release(ticket);
                    }
                })
            };
            producer.join().unwrap();
            worker.join().unwrap();
            let mut state = gate_lock(&gate);
            assert_eq!(state.accounts().offered, 2);
            assert_eq!(state.accounts().uncertain, 1);
            assert_eq!(state.accounts().discarded, 1);
            assert_eq!(state.depth().0, 0);
            assert_eq!(state.episodes(), 1);
            state.finish();
        });
    }

    #[test]
    fn loom_open_overflow_and_stop_share_one_cutoff() {
        loom::model(|| {
            let gate = Arc::new(GateMutex::new(state::State::new(Timings::default())));
            let queue = Arc::new(Queue::new(VecDeque::new()));
            gate_lock(&gate).opening();
            let producer = {
                let gate = gate.clone();
                let queue = queue.clone();
                thread::spawn(move || {
                    for offset in 0..2 {
                        let mut state = gate_lock(&gate);
                        if let Some(ticket) = state.offer(1, 1, pos(offset), 65, Instant::now()) {
                            gate_lock(&queue).push_back(ticket);
                        }
                    }
                })
            };
            let worker = {
                let gate = gate.clone();
                let queue = queue.clone();
                thread::spawn(move || {
                    gate_lock(&gate).opened();
                    consume(&gate, &queue);
                })
            };
            gate_lock(&gate).request_stop();
            producer.join().unwrap();
            worker.join().unwrap();
            while !gate_lock(&queue).is_empty() {
                consume(&gate, &queue);
            }
            let mut state = gate_lock(&gate);
            assert!(!state.accepting());
            assert_eq!(state.depth().0, 0);
            let accounts = state.accounts();
            assert_eq!(accounts.offered, accounts.confirmed + accounts.discarded);
            state.finish();
        });
    }

    #[test]
    fn loom_recovery_candidate_is_fenced_from_later_overflow() {
        loom::model(|| {
            let gate = Arc::new(GateMutex::new(state::State::new(Timings::default())));
            let queue = Arc::new(Queue::new(VecDeque::new()));
            {
                let mut state = gate_lock(&gate);
                state.fail(
                    GapReason::OpenFailed,
                    "initial failure",
                    Some(pos(0)),
                    Instant::now(),
                );
                state.opening();
                state.opened();
            }
            let producer = {
                let gate = gate.clone();
                let queue = queue.clone();
                thread::spawn(move || {
                    for offset in [100, 300] {
                        let mut state = gate_lock(&gate);
                        if let Some(ticket) = state.offer(1, 1, pos(offset), 65, Instant::now()) {
                            gate_lock(&queue).push_back(ticket);
                        }
                    }
                })
            };
            let worker = {
                let gate = gate.clone();
                let queue = queue.clone();
                thread::spawn(move || consume(&gate, &queue))
            };
            producer.join().unwrap();
            worker.join().unwrap();
            while !gate_lock(&queue).is_empty() {
                consume(&gate, &queue);
            }
            let mut state = gate_lock(&gate);
            assert_eq!(state.episodes(), 1 + state.accounts().discarded as u64);
            assert_eq!(state.accounts().offered, 2);
            state.finish();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{ChannelId, ChunkTime};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize};

    type Item = Arc<ReceivedData>;

    fn chunk(bytes: &[u8]) -> Item {
        Arc::new(ReceivedData {
            channel_id: ChannelId::new(),
            payload: bytes.to_vec(),
            received_at: ChunkTime::now(),
        })
    }

    fn pos(offset: u64) -> StreamPos {
        StreamPos {
            offset,
            at: SystemTime::now(),
        }
    }

    fn fast() -> Timings {
        Timings {
            retry: crate::retry::Backoff {
                first: Duration::from_millis(10),
                max: Duration::from_millis(40),
            },
            unstable_window: Duration::from_secs(60),
            unstable_after: 3,
            unstable_retry: Duration::from_secs(3600),
            flush: Duration::from_secs(3600),
        }
    }

    /// What one scripted segment does, and what it received.
    #[derive(Default)]
    struct SegmentLog {
        written: Mutex<Vec<Vec<u8>>>,
        flushes: AtomicUsize,
        /// Gap lines the controller asked this segment to write.
        gap_marks: AtomicUsize,
    }

    struct ScriptedSegment {
        path: PathBuf,
        log: Arc<SegmentLog>,
        len: u64,
        fail_write_at: Option<usize>,
        writes: usize,
        write_delay: Duration,
        fail_finalize: bool,
        /// The flush, counted from 1, that fails.
        fail_flush_at: Option<usize>,
    }

    #[async_trait::async_trait]
    impl RecorderWriter<Item> for ScriptedSegment {
        async fn write(&mut self, item: &Item) -> Result<(), RecordError> {
            tokio::time::sleep(self.write_delay).await;
            self.writes += 1;
            if self.fail_write_at == Some(self.writes) {
                return Err(RecordError::Io(std::io::Error::other("device removed")));
            }
            let bytes = item.payload.clone();
            self.len += bytes.len() as u64;
            lock(&self.log.written).push(bytes);
            Ok(())
        }
        async fn flush(&mut self) -> Result<(), RecordError> {
            let flushes = self.log.flushes.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fail_flush_at == Some(flushes) {
                return Err(RecordError::Io(std::io::Error::other("flush failed")));
            }
            Ok(())
        }
        async fn mark_gap(&mut self, _gap: &GapMark) -> Result<(), RecordError> {
            self.log.gap_marks.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn finalize(&mut self) -> Result<(), RecordError> {
            if self.fail_finalize {
                return Err(RecordError::Io(std::io::Error::other("final write failed")));
            }
            Ok(())
        }
        fn bytes_written(&self) -> u64 {
            self.len
        }
        fn path(&self) -> Option<&std::path::Path> {
            Some(&self.path)
        }
    }

    /// Opens scripted segments. `opens` counts attempts; `plan` decides each.
    struct ScriptedSource {
        segments: Arc<Mutex<Vec<Arc<SegmentLog>>>>,
        opens: Arc<AtomicU32>,
        plan: Box<dyn Fn(u32) -> Result<Option<usize>, OpenError> + Send>,
        open_delay: Duration,
        write_delay: Duration,
        cap: Option<u64>,
        /// Hours per rotation period, when the recording rotates.
        period_hours: Option<u64>,
        /// The open attempts whose segment fails its finalize.
        fail_finalize_on: Vec<u32>,
        /// The open attempt whose segment fails a flush, and which flush.
        fail_flush: Option<(u32, usize)>,
    }

    impl ScriptedSource {
        fn new(plan: impl Fn(u32) -> Result<Option<usize>, OpenError> + Send + 'static) -> Self {
            Self {
                segments: Arc::default(),
                opens: Arc::default(),
                plan: Box::new(plan),
                open_delay: Duration::ZERO,
                write_delay: Duration::ZERO,
                cap: None,
                period_hours: None,
                fail_finalize_on: Vec::new(),
                fail_flush: None,
            }
        }
    }

    #[async_trait::async_trait]
    impl SegmentSource<Item> for ScriptedSource {
        fn size_cap(&self) -> Option<u64> {
            self.cap
        }
        fn period_of(&self, at: SystemTime) -> Option<String> {
            let hours = self.period_hours?;
            let secs = at.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs();
            Some(format!("{:010}", secs / (hours * 3600)))
        }
        async fn open(
            &mut self,
            _request: OpenRequest,
        ) -> Result<Box<dyn RecorderWriter<Item>>, OpenError> {
            tokio::time::sleep(self.open_delay).await;
            let attempt = self.opens.fetch_add(1, Ordering::SeqCst) + 1;
            let fail_write_at = (self.plan)(attempt)?;
            let log = Arc::new(SegmentLog::default());
            lock(&self.segments).push(Arc::clone(&log));
            Ok(Box::new(ScriptedSegment {
                path: PathBuf::from(format!("segment-{attempt}")),
                log,
                len: 0,
                fail_write_at,
                writes: 0,
                write_delay: self.write_delay,
                fail_finalize: self.fail_finalize_on.contains(&attempt),
                fail_flush_at: self
                    .fail_flush
                    .filter(|(on, _)| *on == attempt)
                    .map(|(_, at)| at),
            }))
        }
    }

    fn written(segments: &Mutex<Vec<Arc<SegmentLog>>>) -> Vec<Vec<Vec<u8>>> {
        lock(segments)
            .iter()
            .map(|log| lock(&log.written).clone())
            .collect()
    }

    async fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    #[tokio::test]
    async fn items_queue_while_the_first_segment_opens() {
        // §56.1: bytes offered while Opening wait in the bounded queue, so a slow
        // open costs nothing when the queue holds them.
        let mut source = ScriptedSource::new(|_| Ok(None));
        source.open_delay = Duration::from_millis(50);
        let segments = Arc::clone(&source.segments);
        let mut recording = start_recording(source, DEFAULT_QUEUE_BUDGET, fast());
        recording.try_record(chunk(b"AB"), pos(0));
        recording.try_record(chunk(b"CD"), pos(2));
        assert!(recording.finalize().await.fault.is_none());
        assert_eq!(
            written(&segments),
            vec![vec![b"AB".to_vec(), b"CD".to_vec()]]
        );
    }

    #[tokio::test]
    async fn a_write_failure_gaps_then_continues_in_a_new_segment() {
        // §56.1: a fault is not the end. The segment ends, a gap is recorded with
        // its reason and both ends, and recording resumes in a new segment.
        let source = ScriptedSource::new(|attempt| Ok((attempt == 1).then_some(2)));
        let segments = Arc::clone(&source.segments);
        let mut recording = start_recording(source, DEFAULT_QUEUE_BUDGET, fast());

        recording.try_record(chunk(b"AB"), pos(0));
        recording.try_record(chunk(b"CD"), pos(2)); // this write fails
        wait_for("the gap", || {
            matches!(
                recording.state(),
                RecordingState::Gap(GapReason::WriteFailed)
            )
        })
        .await;
        recording.try_record(chunk(b"EF"), pos(4)); // omitted: in the gap
        wait_for("the new segment", || {
            recording.state() == RecordingState::Enabled
        })
        .await;
        recording.try_record(chunk(b"GH"), pos(6));
        assert!(recording.finalize().await.fault.is_none());

        assert_eq!(
            written(&segments),
            vec![vec![b"AB".to_vec()], vec![b"GH".to_vec()]]
        );
    }

    #[tokio::test]
    async fn the_handle_shows_the_current_file_and_its_length_until_a_gap() {
        // §56.2: status shows the file being written and how much is in it.
        let source = ScriptedSource::new(|attempt| Ok((attempt == 1).then_some(2)));
        let mut recording = start_recording(source, DEFAULT_QUEUE_BUDGET, fast());
        recording.try_record(chunk(b"ABC"), pos(0));
        wait_for("the first write", || recording.bytes_written() == 3).await;
        assert_eq!(recording.current_file(), Some(PathBuf::from("segment-1")));

        recording.try_record(chunk(b"DE"), pos(3)); // this write fails
        wait_for("the gap", || {
            matches!(recording.state(), RecordingState::Gap(_))
        })
        .await;
        assert_eq!(recording.current_file(), None);
        assert_eq!(recording.bytes_written(), 0);
        let _ = recording.finalize().await;
    }

    #[tokio::test]
    async fn gap_reports_carry_start_end_and_reason() {
        let source = ScriptedSource::new(|attempt| Ok((attempt == 1).then_some(1)));
        let mut recording = start_recording(source, DEFAULT_QUEUE_BUDGET, fast());
        recording.try_record(chunk(b"AB"), pos(10)); // fails
        let mut reports = Vec::new();
        wait_for("recovery", || {
            reports.extend(recording.take_reports());
            recording.state() == RecordingState::Enabled && reports.len() >= 3
        })
        .await;
        recording.try_record(chunk(b"CD"), pos(12));
        wait_for("the gap to close", || {
            reports.extend(recording.take_reports());
            reports
                .iter()
                .any(|r| matches!(r, RecorderReport::GapClosed { .. }))
        })
        .await;
        let _ = recording.finalize().await;

        assert!(reports.iter().any(|r| matches!(
            r,
            RecorderReport::GapOpened { reason: GapReason::WriteFailed, detail } if detail.contains("device removed")
        )));
        let closed = reports
            .iter()
            .find_map(|r| match r {
                RecorderReport::GapClosed { reason, start, end } => Some((*reason, *start, *end)),
                _ => None,
            })
            .unwrap();
        assert_eq!(closed.0, GapReason::WriteFailed);
        assert_eq!(closed.1.map(|p| p.offset), Some(10));
        assert_eq!(closed.2.offset, 12);
    }

    #[tokio::test]
    async fn an_overflow_writes_what_was_queued_then_gaps() {
        // The queued items precede the lost one, so they are written; the gap
        // starts at the item that did not fit.
        let source = ScriptedSource::new(|_| Ok(None));
        let segments = Arc::clone(&source.segments);
        let budget = 2 * (2 + PER_ITEM_OVERHEAD); // room for two 2-byte items
        let mut recording = start_recording(source, budget, fast());
        recording.try_record(chunk(b"AB"), pos(0));
        recording.try_record(chunk(b"CD"), pos(2));
        recording.try_record(chunk(b"EF"), pos(4)); // does not fit
        let mut reports = Vec::new();
        wait_for("recovery after the overflow", || {
            reports.extend(recording.take_reports());
            reports.iter().any(|r| {
                matches!(
                    r,
                    RecorderReport::SegmentOpened {
                        kind: OpenKind::Recovery,
                        ..
                    }
                )
            })
        })
        .await;
        recording.try_record(chunk(b"GH"), pos(6));
        let _ = recording.finalize().await;

        assert_eq!(
            written(&segments),
            vec![vec![b"AB".to_vec(), b"CD".to_vec()], vec![b"GH".to_vec()]]
        );
        assert!(reports.iter().any(|r| matches!(
            r,
            RecorderReport::GapOpened {
                reason: GapReason::QueueOverflow,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn an_overflow_is_reported_while_the_disk_is_still_busy() {
        // The loss begins at the overflow, so the gap shows then — not when a
        // write that may never return finally does.
        let mut source = ScriptedSource::new(|_| Ok(None));
        source.open_delay = Duration::from_secs(3600);
        let budget = 2 * (2 + PER_ITEM_OVERHEAD);
        let mut recording = start_recording(source, budget, fast());
        recording.try_record(chunk(b"AB"), pos(0));
        recording.try_record(chunk(b"CD"), pos(2));
        recording.try_record(chunk(b"EF"), pos(4)); // does not fit
        assert_eq!(
            recording.state(),
            RecordingState::Gap(GapReason::QueueOverflow)
        );
        assert!(recording.take_reports().iter().any(|r| matches!(
            r,
            RecorderReport::GapOpened {
                reason: GapReason::QueueOverflow,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn after_an_overflow_nothing_joins_the_segment_it_ends() {
        // Once bytes are lost, the segment holding what came before must end
        // there: an item offered after the loss never lands behind it.
        let mut source = ScriptedSource::new(|_| Ok(None));
        source.write_delay = Duration::from_millis(50);
        let segments = Arc::clone(&source.segments);
        let budget = 2 * (2 + PER_ITEM_OVERHEAD);
        let mut recording = start_recording(source, budget, fast());
        recording.try_record(chunk(b"AB"), pos(0));
        recording.try_record(chunk(b"CD"), pos(2));
        recording.try_record(chunk(b"EF"), pos(4)); // lost
        tokio::time::sleep(Duration::from_millis(20)).await; // the first segment is open, writing AB
        recording.try_record(chunk(b"GH"), pos(6)); // lost too: the gap has begun
        wait_for("recovery", || recording.state() == RecordingState::Enabled).await;
        recording.try_record(chunk(b"IJ"), pos(8));
        let finalized = recording.finalize().await;
        assert!(finalized.fault.is_none());
        assert_eq!(
            written(&segments),
            vec![vec![b"AB".to_vec(), b"CD".to_vec()], vec![b"IJ".to_vec()]]
        );
        let closed = finalized
            .reports
            .iter()
            .find_map(|r| match r {
                RecorderReport::GapClosed { start, end, .. } => Some((*start, *end)),
                _ => None,
            })
            .expect("the gap closed when IJ was written");
        assert_eq!(closed.0.map(|p| p.offset), Some(4));
        assert_eq!(closed.1.offset, 8);
    }

    #[tokio::test]
    async fn repeated_faults_mark_the_recording_unstable_and_slow_retries() {
        // ADR-043: a third fault within the window stretches the retry and marks
        // the recording unstable, so sustained overload cannot churn segments.
        let source = ScriptedSource::new(|_| Ok(Some(2))); // recovery succeeds before the next distinct loss
        let opens = Arc::clone(&source.opens);
        let mut recording = start_recording(source, DEFAULT_QUEUE_BUDGET, fast());
        let mut offset = 0;
        wait_for("instability", || {
            if recording.state() == RecordingState::Enabled {
                recording.try_record(chunk(b"X"), pos(offset));
                offset += 1;
            }
            recording.is_unstable()
        })
        .await;
        let opens_when_unstable = opens.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            opens.load(Ordering::SeqCst),
            opens_when_unstable,
            "an unstable recording waits the long interval before retrying"
        );
        assert!(recording
            .take_reports()
            .iter()
            .any(|r| matches!(r, RecorderReport::Unstable { .. })));
        let _ = recording.finalize().await;
    }

    #[tokio::test]
    async fn a_terminal_first_open_faults_without_retrying() {
        // §55: a refused overwrite cannot be fixed by retrying.
        let source = ScriptedSource::new(|_| {
            Err(OpenError::Terminal(RecordError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "exists",
            ))))
        });
        let opens = Arc::clone(&source.opens);
        let recording = start_recording(source, DEFAULT_QUEUE_BUDGET, fast());
        wait_for("the fault", || recording.state() == RecordingState::Faulted).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert!(recording
            .take_reports()
            .iter()
            .any(|r| matches!(r, RecorderReport::CouldNotBegin { .. })));
    }

    #[tokio::test]
    async fn a_missing_destination_waits_in_a_gap_until_it_returns() {
        let source = ScriptedSource::new(|attempt| {
            if attempt < 3 {
                Err(OpenError::Retry {
                    reason: GapReason::DestinationMissing,
                    error: RecordError::DestinationMissing("E:\\logs".into()),
                })
            } else {
                Ok(None)
            }
        });
        let segments = Arc::clone(&source.segments);
        let mut recording = start_recording(source, DEFAULT_QUEUE_BUDGET, fast());
        wait_for("the gap", || {
            recording.state() == RecordingState::Gap(GapReason::DestinationMissing)
        })
        .await;
        recording.try_record(chunk(b"lost"), pos(0));
        wait_for("the destination to return", || {
            recording.state() == RecordingState::Enabled
        })
        .await;
        recording.try_record(chunk(b"kept"), pos(4));
        let _ = recording.finalize().await;
        assert_eq!(written(&segments), vec![vec![b"kept".to_vec()]]);
    }

    #[tokio::test]
    async fn the_size_cap_starts_a_new_segment_without_splitting_an_item() {
        let mut source = ScriptedSource::new(|_| Ok(None));
        source.cap = Some(5);
        let segments = Arc::clone(&source.segments);
        let mut recording = start_recording(source, DEFAULT_QUEUE_BUDGET, fast());
        for (i, bytes) in [b"AB".as_slice(), b"CD", b"EF", b"GHIJK"]
            .into_iter()
            .enumerate()
        {
            recording.try_record(chunk(bytes), pos(i as u64 * 2));
        }
        let _ = recording.finalize().await;
        assert_eq!(
            written(&segments),
            vec![
                vec![b"AB".to_vec(), b"CD".to_vec()],
                vec![b"EF".to_vec()],
                vec![b"GHIJK".to_vec()],
            ],
            "each segment stays within the cap, and no item is split"
        );
    }

    fn pos_at(offset: u64, at: SystemTime) -> StreamPos {
        StreamPos { offset, at }
    }

    /// Wait until a Recovery segment has opened, returning every report seen
    /// on the way.
    async fn reports_until_recovery(recording: &mut Recording<Item>) -> Vec<RecorderReport> {
        let mut reports = Vec::new();
        wait_for("the recovery segment", || {
            reports.extend(recording.take_reports());
            reports.iter().any(|r| {
                matches!(
                    r,
                    RecorderReport::SegmentOpened {
                        kind: OpenKind::Recovery,
                        ..
                    }
                )
            })
        })
        .await;
        reports
    }

    /// §56.1: a gap that lost nothing puts no gap line in the file the
    /// recording resumes in. Here a scheduled flush fails when everything
    /// written had already been flushed, so no byte is in doubt.
    #[tokio::test]
    async fn a_gap_that_lost_no_bytes_leaves_no_line() {
        let mut source = ScriptedSource::new(|_| Ok(None));
        // The first flush hands "AB" on; the second fails with nothing waiting.
        source.fail_flush = Some((1, 2));
        let segments = Arc::clone(&source.segments);
        let timings = Timings {
            flush: Duration::from_millis(20),
            ..fast()
        };
        let mut recording = start_recording(source, DEFAULT_QUEUE_BUDGET, timings);
        recording.try_record(chunk(b"AB"), pos(0));
        let reports = reports_until_recovery(&mut recording).await;
        assert!(
            reports.iter().any(|r| matches!(
                r,
                RecorderReport::GapOpened {
                    reason: GapReason::WriteFailed,
                    ..
                }
            )),
            "{reports:?}"
        );
        recording.try_record(chunk(b"GH"), pos(2));
        let finalized = recording.finalize().await;
        assert!(
            finalized
                .reports
                .iter()
                .any(|r| matches!(r, RecorderReport::GapClosed { start: None, .. })),
            "the gap lost nothing: {:?}",
            finalized.reports
        );
        assert_eq!(
            written(&segments),
            vec![vec![b"AB".to_vec()], vec![b"GH".to_vec()]]
        );
        let marks: usize = lock(&segments)
            .iter()
            .map(|log| log.gap_marks.load(Ordering::SeqCst))
            .sum();
        assert_eq!(marks, 0, "no gap line where nothing was lost");
    }

    fn finalize_gap(reports: &[RecorderReport]) -> Option<&RecorderReport> {
        reports.iter().find(|r| {
            matches!(
                r,
                RecorderReport::GapOpened {
                    reason: GapReason::WriteFailed,
                    detail,
                } if detail.contains("final write failed")
            )
        })
    }

    #[tokio::test]
    async fn a_failed_finalize_at_the_size_cap_is_reported_as_a_gap() {
        let mut source = ScriptedSource::new(|_| Ok(None));
        source.cap = Some(5);
        source.fail_finalize_on = vec![1];
        let segments = Arc::clone(&source.segments);
        let mut recording = start_recording(source, DEFAULT_QUEUE_BUDGET, fast());
        recording.try_record(chunk(b"AB"), pos(0));
        recording.try_record(chunk(b"CD"), pos(2));
        recording.try_record(chunk(b"EF"), pos(4)); // rotates; the first finalize fails
        let mut reports = reports_until_recovery(&mut recording).await;
        recording.try_record(chunk(b"GH"), pos(6));
        let finalized = recording.finalize().await;
        reports.extend(finalized.reports);

        assert!(finalized.fault.is_none(), "the later segment is clean");
        assert!(finalize_gap(&reports).is_some(), "{reports:?}");
        let closed = reports.iter().find_map(|r| match r {
            RecorderReport::GapClosed { start, end, .. } => Some((*start, *end)),
            _ => None,
        });
        let (start, end) = closed.expect("the gap closed");
        assert_eq!(start.map(|p| p.offset), Some(0), "from the unflushed bytes");
        assert_eq!(end.offset, 6);
        assert_eq!(
            written(&segments),
            vec![vec![b"AB".to_vec(), b"CD".to_vec()], vec![b"GH".to_vec()]]
        );
    }

    #[tokio::test]
    async fn a_failed_finalize_at_a_period_change_is_reported_as_a_gap() {
        let mut source = ScriptedSource::new(|_| Ok(None));
        source.period_hours = Some(1);
        source.fail_finalize_on = vec![1];
        let segments = Arc::clone(&source.segments);
        let mut recording = start_recording(source, DEFAULT_QUEUE_BUDGET, fast());
        let now = SystemTime::now();
        let later = now + Duration::from_secs(3 * 3600);
        recording.try_record(chunk(b"AB"), pos_at(0, now));
        recording.try_record(chunk(b"CD"), pos_at(2, later)); // a new period
        let mut reports = reports_until_recovery(&mut recording).await;
        recording.try_record(chunk(b"EF"), pos_at(4, now)); // an earlier period keeps the file
        let finalized = recording.finalize().await;
        reports.extend(finalized.reports);

        assert!(finalized.fault.is_none(), "the later segment is clean");
        assert!(finalize_gap(&reports).is_some(), "{reports:?}");
        let closed = reports.iter().find_map(|r| match r {
            RecorderReport::GapClosed { start, .. } => Some(*start),
            _ => None,
        });
        assert_eq!(closed.flatten().map(|p| p.offset), Some(0));
        assert_eq!(
            written(&segments),
            vec![vec![b"AB".to_vec()], vec![b"EF".to_vec()]]
        );
    }

    #[tokio::test]
    async fn a_failed_finalize_at_stop_is_still_reported_as_a_fault() {
        let mut source = ScriptedSource::new(|_| Ok(None));
        source.fail_finalize_on = vec![1];
        let mut recording = start_recording(source, DEFAULT_QUEUE_BUDGET, fast());
        recording.try_record(chunk(b"AB"), pos(0));
        let finalized = recording.finalize().await;
        assert!(finalized
            .fault
            .is_some_and(|fault| fault.contains("finalize failed")));
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_backlog_does_not_postpone_the_periodic_flush() {
        let mut source = ScriptedSource::new(|_| Ok(None));
        source.write_delay = Duration::from_millis(1);
        let segments = Arc::clone(&source.segments);
        let timings = Timings {
            flush: Duration::from_millis(5),
            ..fast()
        };
        let mut recording = start_recording(source, DEFAULT_QUEUE_BUDGET, timings);
        for i in 0..60u64 {
            recording.try_record(chunk(b"X"), pos(i));
        }
        // 25 ms of writing against a queue holding 60 items: the queue never
        // empties, so every flush is one the timer forced.
        tokio::time::sleep(Duration::from_millis(25)).await;
        let flushes = lock(&segments)[0].flushes.load(Ordering::SeqCst);
        assert!(flushes >= 3, "only {flushes} flushes before Stop");
        let _ = recording.finalize().await;
    }

    // -- the overflow transition, interleaved with a segment open ----------
    //
    // `try_record` overflowing and `Controller::open` finishing both write
    // the state, `accepting` and `overflowed`, from two threads. These tests
    // pause one side inside its transition, through the `Checkpoint` seam in
    // the production code (which exists only under `cfg(test)`), and let the
    // other side run into it. The pause lasts `HOLD`, so a side that cannot
    // proceed (because the lock excludes it) is simply released afterwards;
    // either way the result is checked, and the order that produced it is
    // fixed by the pause, not by thread timing.
    //
    // Interleavings covered, for one producer overflow against one open:
    //  - the overflow completes before the open starts, or after it ends;
    //  - the overflow is offered inside the open, between its read of
    //    `overflowed` and its stores;
    //  - the producer is paused partway through the overflow (after clearing
    //    `accepting`, after setting `overflowed`, after setting the Gap state)
    //    while the open is run.
    //
    // What each must leave, whichever side ran first: the handle reads as in
    // a queue-overflow gap and refuses new items; the one gap is reported
    // once, starting at the item that did not fit; nothing offered after that
    // item reaches the segment; and recovery closes the gap with that start.
    // Before the four fields shared one lock, the second and third paused
    // orders left `accepting` true or the state Enabled with the gap open.
    // The tests do not cover two producers, or a controller fault racing the
    // overflow.

    use std::sync::mpsc as std_mpsc;

    /// How long a paused side waits for the other to act.
    const HOLD: Duration = Duration::from_millis(150);

    #[derive(Clone, Copy, Debug)]
    enum Interleave {
        BeforeOpen,
        InsideOpen,
        PausedAt(Checkpoint),
        AfterOpen,
    }

    async fn overflow_interleaved_with_open(order: Interleave) {
        let source = ScriptedSource::new(|_| Ok(None));
        let segments = Arc::clone(&source.segments);
        // The controller is stepped by hand, not spawned.
        let (items_tx, mut items) = mpsc::unbounded_channel();
        let (commands_tx, mut commands) = mpsc::unbounded_channel();
        let budget = 230;
        let shared = Arc::new(Shared::new(fast()));
        let mut controller = Controller::new(source, Arc::clone(&shared), fast());
        let mut recording = Recording {
            items: items_tx,
            commands: commands_tx,
            terminate: None,
            shared: Arc::clone(&shared),
            task: tokio::spawn(async { None }),
            budget,
        };
        // Two items fill the queue to 148 of 230 bytes while the first
        // segment is still opening.
        recording.try_record(chunk(&[1; 10]), pos(0));
        recording.try_record(chunk(&[2; 10]), pos(10));

        let (go_tx, go_rx) = std_mpsc::channel::<()>();
        let (done_tx, done_rx) = std_mpsc::channel::<()>();
        let done_rx = Arc::new(Mutex::new(done_rx));
        let (reached_tx, reached_rx) = std_mpsc::channel::<()>();
        let (resume_tx, resume_rx) = std_mpsc::channel::<()>();
        let resume_rx = Mutex::new(resume_rx);
        let go_in_hook = go_tx.clone();
        let done_in_hook = Arc::clone(&done_rx);
        // The pause acts once; the recovery open later passes the same point.
        let fired = AtomicBool::new(false);
        *lock(&shared.hook) = Some(Arc::new(move |point| match (order, point) {
            _ if fired.load(Ordering::SeqCst) => {}
            (Interleave::InsideOpen, Checkpoint::OpenAfterOverflowCheck) => {
                fired.store(true, Ordering::SeqCst);
                go_in_hook.send(()).unwrap();
                let _ = done_in_hook.lock().unwrap().recv_timeout(HOLD);
            }
            (Interleave::PausedAt(at), point) if at == point => {
                fired.store(true, Ordering::SeqCst);
                reached_tx.send(()).unwrap();
                let _ = resume_rx.lock().unwrap().recv_timeout(HOLD);
            }
            _ => {}
        }));

        // The producer: this 100-byte item (cost 164) does not fit.
        let producer = std::thread::spawn(move || {
            go_rx.recv().unwrap();
            recording.try_record(chunk(&[3; 100]), pos(20));
            done_tx.send(()).unwrap();
            recording
        });
        let wait_done = || done_rx.lock().unwrap().recv().unwrap();
        match order {
            Interleave::BeforeOpen => {
                go_tx.send(()).unwrap();
                wait_done();
                controller.open_next(&mut items).await;
            }
            Interleave::InsideOpen => {
                controller.open_next(&mut items).await;
            }
            Interleave::PausedAt(_) => {
                go_tx.send(()).unwrap();
                reached_rx.recv().unwrap();
                controller.open_next(&mut items).await;
                let _ = resume_tx.send(());
            }
            Interleave::AfterOpen => {
                controller.open_next(&mut items).await;
                go_tx.send(()).unwrap();
                wait_done();
            }
        }
        let mut recording = producer.join().unwrap();
        let why = format!("{order:?}");

        // Both sides are done and the controller has not yet seen the
        // command. What a reader of the handle sees must already be one
        // coherent state.
        assert_eq!(
            shared.state(),
            RecordingState::Gap(GapReason::QueueOverflow),
            "{why}: state"
        );
        assert!(
            !shared.accepting(),
            "{why}: the producer must not be accepting"
        );
        assert!(shared.overflowed(), "{why}: overflowed");
        let queued = gate_lock(&shared.gate).depth().0;
        recording.try_record(chunk(&[4; 10]), pos(30)); // cost 74: fits, if accepted
        assert_eq!(
            gate_lock(&shared.gate).depth().0,
            queued,
            "{why}: an item offered after the loss was accepted"
        );

        // The controller catches up.
        while let Ok(command) = commands.try_recv() {
            controller.on_command(command, &mut items).await;
        }
        while let Ok(queued) = items.try_recv() {
            controller.on_item(queued, &mut items).await;
        }
        assert_eq!(
            shared.state(),
            RecordingState::Gap(GapReason::QueueOverflow),
            "{why}: state after catching up"
        );
        assert!(!shared.accepting(), "{why}");
        assert!(!shared.overflowed(), "{why}");
        assert_eq!(
            gate_lock(&shared.gate).gap_start().map(|p| p.offset),
            Some(20),
            "{why}: the gap starts at the item that did not fit"
        );
        assert_eq!(
            written(&segments),
            vec![vec![vec![1; 10], vec![2; 10]]],
            "{why}: only what preceded the loss is in the segment"
        );

        // Recovery resumes in a new segment and closes the one gap.
        controller.open_next(&mut items).await;
        assert_eq!(shared.state(), RecordingState::Enabled, "{why}");
        assert!(shared.accepting(), "{why}");
        recording.try_record(chunk(&[5; 10]), pos(40));
        while let Ok(queued) = items.try_recv() {
            controller.on_item(queued, &mut items).await;
        }
        let reports = recording.take_reports();
        let opened = reports
            .iter()
            .filter(|r| matches!(r, RecorderReport::GapOpened { .. }))
            .count();
        assert_eq!(opened, 1, "{why}: one gap, reported once: {reports:?}");
        let closed: Vec<_> = reports
            .iter()
            .filter_map(|r| match r {
                RecorderReport::GapClosed { reason, start, end } => {
                    Some((*reason, start.map(|p| p.offset), end.offset))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            closed,
            vec![(GapReason::QueueOverflow, Some(20), 40)],
            "{why}"
        );
        assert_eq!(
            written(&segments),
            vec![vec![vec![1; 10], vec![2; 10]], vec![vec![5; 10]]],
            "{why}"
        );
    }

    #[tokio::test]
    async fn overflow_before_the_open_leaves_one_coherent_gap() {
        overflow_interleaved_with_open(Interleave::BeforeOpen).await;
    }

    #[tokio::test]
    async fn overflow_inside_the_open_leaves_one_coherent_gap() {
        overflow_interleaved_with_open(Interleave::InsideOpen).await;
    }

    #[tokio::test]
    async fn overflow_paused_after_accepting_leaves_one_coherent_gap() {
        overflow_interleaved_with_open(Interleave::PausedAt(Checkpoint::AfterAccepting)).await;
    }

    #[tokio::test]
    async fn overflow_paused_after_overflowed_leaves_one_coherent_gap() {
        overflow_interleaved_with_open(Interleave::PausedAt(Checkpoint::AfterOverflowed)).await;
    }

    #[tokio::test]
    async fn overflow_paused_after_gap_state_leaves_one_coherent_gap() {
        overflow_interleaved_with_open(Interleave::PausedAt(Checkpoint::AfterGapState)).await;
    }

    #[tokio::test]
    async fn overflow_after_the_open_leaves_one_coherent_gap() {
        overflow_interleaved_with_open(Interleave::AfterOpen).await;
    }
}
