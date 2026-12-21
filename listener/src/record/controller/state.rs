//! The recorder's transition authority. All calls occur under one short lock;
//! none perform I/O. Payload ownership stays with the queue and the sole worker.

use std::collections::VecDeque;
use tokio::time::Instant;

use super::{OpenKind, RecorderReport, StreamPos, Timings, PER_ITEM_OVERHEAD};
use crate::core::{GapReason, RecordingState};

/// Payload counts, excluding annotations and timestamp-index output.
/// Confirmation means a successful flush/finalize, not durable storage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Accounts {
    pub offered: u128,
    pub queued: u128,
    pub in_flight: u128,
    pub buffered: u128,
    pub confirmed: u128,
    pub discarded: u128,
    pub uncertain: u128,
}

impl Accounts {
    fn check(&self) {
        debug_assert_eq!(
            self.offered,
            self.queued
                + self.in_flight
                + self.buffered
                + self.confirmed
                + self.discarded
                + self.uncertain
        );
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Ticket {
    pub sequence: u64,
    pub pos: StreamPos,
    pub len: u128,
    pub cost: usize,
}

#[derive(Clone, Copy, Debug)]
enum Admission {
    Accepting { recovery: bool },
    Omitting { drain: bool },
    Stopped { drain: bool },
    Faulted,
    Off,
}

#[derive(Clone, Copy, Debug)]
enum Lifecycle {
    BeforeFirst,
    Established,
}

#[derive(Clone, Copy, Debug)]
enum Effect {
    Idle,
    Opening,
    Writing(Ticket),
    Flushing,
    Closing,
}

#[derive(Debug)]
struct Gap {
    reason: GapReason,
    start: Option<StreamPos>,
    /// Accepted bytes were lost in this gap: left uncertain, or discarded
    /// from the queue. A Stop that ends the gap while this holds fails.
    lost: bool,
}

#[derive(Debug)]
struct Tail {
    start: StreamPos,
    at: Instant,
}

#[derive(Debug)]
enum Continuity {
    Healthy,
    Missing(Gap),
    Recovering {
        gap: Gap,
        candidate: Ticket,
        written: bool,
        tail: Option<Tail>,
    },
}

pub(super) struct State {
    admission: Admission,
    lifecycle: Lifecycle,
    effect: Effect,
    continuity: Continuity,
    accounts: Accounts,
    sequence: u64,
    retained: usize,
    peak: usize,
    buffered_start: Option<StreamPos>,
    reports: VecDeque<RecorderReport>,
    missing_notices: u64,
    reported_missing: u64,
    episodes: u64,
    faults: VecDeque<Instant>,
    unstable: bool,
    stop_failed: bool,
    pub(super) refused: bool,
    timings: Timings,
}

fn earliest(start: &mut Option<StreamPos>, pos: StreamPos) {
    if start.is_none_or(|old| pos.offset < old.offset) {
        *start = Some(pos);
    }
}

impl State {
    pub fn new(timings: Timings) -> Self {
        Self {
            admission: Admission::Accepting { recovery: false },
            lifecycle: Lifecycle::BeforeFirst,
            effect: Effect::Idle,
            continuity: Continuity::Healthy,
            accounts: Accounts::default(),
            sequence: 0,
            retained: 0,
            peak: 0,
            buffered_start: None,
            reports: VecDeque::new(),
            missing_notices: 0,
            reported_missing: 0,
            episodes: 0,
            faults: VecDeque::new(),
            unstable: false,
            stop_failed: false,
            refused: false,
            timings,
        }
    }

    pub fn state(&self) -> RecordingState {
        match self.admission {
            Admission::Faulted => RecordingState::Faulted,
            Admission::Off => RecordingState::Disabled,
            Admission::Accepting { .. } => RecordingState::Enabled,
            Admission::Omitting { .. } | Admission::Stopped { .. } => match &self.continuity {
                Continuity::Healthy => RecordingState::Enabled,
                Continuity::Missing(gap) | Continuity::Recovering { gap, .. } => {
                    RecordingState::Gap(gap.reason)
                }
            },
        }
    }

    pub fn confirmation_due(&self) -> bool {
        matches!(
            self.continuity,
            Continuity::Recovering { written: true, .. }
        )
    }

    pub fn accepting(&self) -> bool {
        matches!(self.admission, Admission::Accepting { .. })
    }
    pub fn stopping(&self) -> bool {
        matches!(self.admission, Admission::Stopped { .. })
    }
    pub fn overflowed(&self) -> bool {
        matches!(
            self.admission,
            Admission::Omitting { drain: true } | Admission::Stopped { drain: true }
        )
    }
    pub fn first(&self) -> bool {
        matches!(self.lifecycle, Lifecycle::BeforeFirst)
    }
    pub fn unstable(&self) -> bool {
        self.unstable
    }
    /// Whether the Stop settles as failed: accepted work went wrong while
    /// stopping, or the Stop ends a gap that lost accepted bytes. A gap that
    /// only omitted bytes at admission does not fail it, and neither does
    /// one that recovered before the end.
    pub fn stop_failed(&self) -> bool {
        self.stop_failed
            || match &self.continuity {
                Continuity::Healthy => false,
                Continuity::Missing(gap) | Continuity::Recovering { gap, .. } => gap.lost,
            }
    }
    pub fn accounts(&self) -> Accounts {
        self.accounts
    }
    pub fn depth(&self) -> (usize, usize) {
        (self.retained, self.peak)
    }
    pub fn episodes(&self) -> u64 {
        self.episodes
    }
    pub fn missing_notices(&self) -> u64 {
        self.missing_notices
    }
    #[cfg(test)]
    pub fn gap_start(&self) -> Option<StreamPos> {
        match &self.continuity {
            Continuity::Healthy => None,
            Continuity::Missing(gap) | Continuity::Recovering { gap, .. } => gap.start,
        }
    }

    pub fn report(&mut self, mut report: RecorderReport) {
        // Bound retained error metadata even if an I/O provider supplies an
        // unusually long error string. Preserve UTF-8 at the cutoff.
        match &mut report {
            RecorderReport::GapOpened { detail, .. }
            | RecorderReport::GapDetail { detail, .. }
            | RecorderReport::CouldNotBegin { detail }
            | RecorderReport::IndexRepaired { detail, .. } => {
                let mut end = detail.len().min(1024);
                while !detail.is_char_boundary(end) {
                    end -= 1;
                }
                if detail.capacity() > 1024 {
                    *detail = detail[..end].to_owned();
                } else {
                    detail.truncate(end);
                }
            }
            RecorderReport::SegmentOpened { .. }
            | RecorderReport::GapClosed { .. }
            | RecorderReport::GapEndedByStop { .. }
            | RecorderReport::GapEndedByRefusal { .. }
            | RecorderReport::Unstable { .. }
            | RecorderReport::MissingNotices { .. }
            | RecorderReport::AccountingFailed => {}
        }
        if self.reports.len() == super::MAX_PENDING_REPORTS {
            self.reports.pop_front();
            self.missing_notices = self.missing_notices.saturating_add(1);
        }
        self.reports.push_back(report);
    }

    pub fn take_reports(&mut self) -> Vec<RecorderReport> {
        let mut reports: Vec<_> = self.reports.drain(..).collect();
        if self.missing_notices != self.reported_missing {
            reports.push(RecorderReport::MissingNotices {
                total: self.missing_notices,
            });
            self.reported_missing = self.missing_notices;
        }
        reports
    }

    fn new_gap(
        &mut self,
        reason: GapReason,
        start: Option<StreamPos>,
        at: Instant,
        detail: &str,
    ) -> Gap {
        self.episodes = self.episodes.saturating_add(1);
        self.report(RecorderReport::GapOpened {
            reason,
            detail: detail.to_owned(),
        });
        self.faults.push_back(at);
        while self
            .faults
            .front()
            .is_some_and(|old| at.saturating_duration_since(*old) > self.timings.unstable_window)
        {
            self.faults.pop_front();
        }
        if !self.unstable && self.faults.len() >= self.timings.unstable_after {
            self.unstable = true;
            self.report(RecorderReport::Unstable {
                faults: self.faults.len(),
                window: self.timings.unstable_window,
                retry: self.timings.unstable_retry,
            });
        }
        // After latching, no more history is needed to decide instability.
        if self.unstable {
            self.faults.clear();
        }
        Gap {
            reason,
            start,
            lost: false,
        }
    }

    fn loss(&mut self, pos: StreamPos, now: Instant) {
        match &mut self.continuity {
            Continuity::Healthy => {
                let gap = self.new_gap(
                    GapReason::QueueOverflow,
                    Some(pos),
                    now,
                    super::OVERFLOW_DETAIL,
                );
                self.continuity = Continuity::Missing(gap);
            }
            Continuity::Missing(gap) => earliest(&mut gap.start, pos),
            Continuity::Recovering { tail, .. } => {
                if let Some(tail) = tail {
                    if pos.offset < tail.start.offset {
                        tail.start = pos;
                    }
                } else {
                    *tail = Some(Tail {
                        start: pos,
                        at: now,
                    });
                    self.report(RecorderReport::GapDetail {
                        reason: GapReason::QueueOverflow,
                        detail: super::OVERFLOW_DETAIL.to_owned(),
                    });
                }
            }
        }
    }

    /// Reserve under the same lock used to commit the nonblocking enqueue.
    /// A rejected enqueue must call `enqueue_failed` before releasing that lock.
    pub fn offer(
        &mut self,
        len: usize,
        retained_bytes: usize,
        pos: StreamPos,
        budget: usize,
        now: Instant,
    ) -> Option<Ticket> {
        match self.admission {
            Admission::Stopped { .. } | Admission::Faulted | Admission::Off => return None,
            Admission::Accepting { .. } | Admission::Omitting { .. } => {}
        }
        let Some(offered) = self.accounts.offered.checked_add(len as u128) else {
            self.accounting_failure();
            return None;
        };
        self.accounts.offered = offered;
        let next_sequence = self.sequence.checked_add(1);
        if let Some(sequence) = next_sequence {
            self.sequence = sequence;
        }
        let reservation = retained_bytes
            .max(len)
            .checked_add(PER_ITEM_OVERHEAD)
            .and_then(|cost| self.retained.checked_add(cost).map(|next| (cost, next)))
            .filter(|(_, next)| *next <= budget);
        let (cost, retained, sequence) = match (self.accepting(), reservation, next_sequence) {
            (true, Some((cost, retained)), Some(sequence)) => (cost, retained, sequence),
            _ => {
                self.accounts.discarded += len as u128;
                if self.accepting() {
                    self.admission = Admission::Omitting { drain: true };
                }
                self.loss(pos, now);
                if next_sequence.is_none() {
                    self.accounting_failure();
                }
                self.accounts.check();
                return None;
            }
        };
        let ticket = Ticket {
            sequence,
            pos,
            len: len as u128,
            cost,
        };
        self.retained = retained;
        self.peak = self.peak.max(retained);
        self.accounts.queued += ticket.len;
        if len > 0 && matches!(self.admission, Admission::Accepting { recovery: true }) {
            let continuity = std::mem::replace(&mut self.continuity, Continuity::Healthy);
            self.continuity = match continuity {
                Continuity::Missing(gap) => Continuity::Recovering {
                    gap,
                    candidate: ticket,
                    written: false,
                    tail: None,
                },
                other => other,
            };
        }
        self.accounts.check();
        Some(ticket)
    }

    fn accounting_failure(&mut self) {
        self.stop_failed = true;
        self.admission = Admission::Stopped { drain: false };
        self.report(RecorderReport::AccountingFailed);
    }

    pub fn enqueue_failed(&mut self, ticket: Ticket, now: Instant) {
        self.request_stop();
        self.discard(ticket);
        self.fail(
            GapReason::WriteFailed,
            "the recording worker stopped accepting items",
            Some(ticket.pos),
            now,
        );
    }

    pub fn release(&mut self, ticket: Ticket) {
        match self.retained.checked_sub(ticket.cost) {
            Some(retained) => self.retained = retained,
            None => self.accounting_failure(),
        }
    }

    pub fn discard(&mut self, ticket: Ticket) {
        if self.stopping() {
            self.stop_failed = true;
        }
        self.accounts.queued -= ticket.len;
        self.accounts.discarded += ticket.len;
        self.widen(ticket.pos);
        if ticket.len > 0 {
            self.lose_accepted();
        }
        self.accounts.check();
    }

    fn lose_accepted(&mut self) {
        if let Continuity::Missing(gap) | Continuity::Recovering { gap, .. } = &mut self.continuity
        {
            gap.lost = true;
        }
    }

    fn widen(&mut self, pos: StreamPos) {
        match &mut self.continuity {
            Continuity::Healthy => {}
            Continuity::Missing(gap) | Continuity::Recovering { gap, .. } => {
                earliest(&mut gap.start, pos)
            }
        }
    }

    pub fn request_stop(&mut self) {
        match self.admission {
            Admission::Accepting { .. } => self.admission = Admission::Stopped { drain: false },
            Admission::Omitting { drain } => self.admission = Admission::Stopped { drain },
            Admission::Stopped { .. } | Admission::Faulted | Admission::Off => {}
        }
    }

    pub fn opening(&mut self) -> OpenKind {
        debug_assert!(matches!(self.effect, Effect::Idle));
        self.effect = Effect::Opening;
        if self.first() {
            OpenKind::First
        } else {
            OpenKind::Recovery
        }
    }

    pub fn opened(&mut self) {
        debug_assert!(matches!(self.effect, Effect::Opening));
        self.effect = Effect::Idle;
        self.lifecycle = Lifecycle::Established;
        match self.admission {
            Admission::Accepting { .. } | Admission::Omitting { drain: false } => {
                self.admission = Admission::Accepting {
                    recovery: !matches!(self.continuity, Continuity::Healthy),
                };
            }
            Admission::Omitting { drain: true }
            | Admission::Stopped { .. }
            | Admission::Faulted
            | Admission::Off => {}
        }
    }

    pub fn marker(&self, ticket: Ticket) -> Option<super::GapMark> {
        match &self.continuity {
            Continuity::Recovering { gap, candidate, .. }
                if candidate.sequence == ticket.sequence =>
            {
                gap.start.map(|start| super::GapMark {
                    reason: gap.reason,
                    start,
                    end: ticket.pos,
                })
            }
            _ => None,
        }
    }

    pub fn dispatch(&mut self, ticket: Ticket) {
        debug_assert!(matches!(self.effect, Effect::Idle));
        self.effect = Effect::Writing(ticket);
        self.accounts.queued -= ticket.len;
        self.accounts.in_flight += ticket.len;
        self.accounts.check();
    }

    pub fn written(&mut self) -> bool {
        let Effect::Writing(ticket) = self.effect else {
            self.accounting_failure();
            return false;
        };
        self.effect = Effect::Idle;
        self.accounts.in_flight -= ticket.len;
        self.accounts.buffered += ticket.len;
        earliest(&mut self.buffered_start, ticket.pos);
        let candidate = match &mut self.continuity {
            Continuity::Recovering {
                candidate, written, ..
            } if candidate.sequence == ticket.sequence => {
                *written = true;
                true
            }
            _ => false,
        };
        self.accounts.check();
        candidate
    }

    pub fn confirming(&mut self, closing: bool) {
        debug_assert!(matches!(self.effect, Effect::Idle));
        self.effect = if closing {
            Effect::Closing
        } else {
            Effect::Flushing
        };
    }

    /// Returns true only when this confirmation closes a recovery episode.
    pub fn confirmed(&mut self) -> bool {
        debug_assert!(matches!(self.effect, Effect::Closing | Effect::Flushing));
        self.effect = Effect::Idle;
        self.accounts.confirmed += self.accounts.buffered;
        self.accounts.buffered = 0;
        self.buffered_start = None;
        let continuity = std::mem::replace(&mut self.continuity, Continuity::Healthy);
        let recovered = matches!(continuity, Continuity::Recovering { written: true, .. });
        self.continuity = match continuity {
            Continuity::Recovering {
                gap,
                candidate,
                written: true,
                tail,
            } => {
                self.report(RecorderReport::GapClosed {
                    reason: gap.reason,
                    start: gap.start,
                    end: candidate.pos,
                });
                match tail {
                    Some(tail) => Continuity::Missing(self.new_gap(
                        GapReason::QueueOverflow,
                        Some(tail.start),
                        tail.at,
                        super::OVERFLOW_DETAIL,
                    )),
                    None => Continuity::Healthy,
                }
            }
            other => other,
        };
        self.accounts.check();
        recovered
    }

    /// Settle a failed effect before cleanup; a successful cleanup cannot
    /// subsequently turn these uncertain bytes into confirmed bytes.
    pub fn fail(
        &mut self,
        reason: GapReason,
        detail: &str,
        start: Option<StreamPos>,
        now: Instant,
    ) {
        self.fail_with(reason, detail, start, now, true);
    }

    /// An open failed. Inside a gap that is already open this is a retry
    /// failing again, which is not news: it adds no detail notice, so a long
    /// outage does not fill the event log one retry at a time.
    pub fn open_failed(&mut self, reason: GapReason, detail: &str, now: Instant) {
        self.fail_with(reason, detail, None, now, false);
    }

    fn fail_with(
        &mut self,
        reason: GapReason,
        detail: &str,
        mut start: Option<StreamPos>,
        now: Instant,
        notice_in_gap: bool,
    ) {
        if self.stopping() {
            self.stop_failed = true;
        }
        let uncertain = self.accounts.uncertain;
        if let Effect::Writing(ticket) = self.effect {
            self.accounts.in_flight -= ticket.len;
            self.accounts.uncertain += ticket.len;
            earliest(&mut start, ticket.pos);
        }
        if let Some(pos) = self.buffered_start.take() {
            earliest(&mut start, pos);
        }
        self.accounts.uncertain += self.accounts.buffered;
        self.accounts.buffered = 0;
        self.effect = Effect::Idle;
        let continuity = std::mem::replace(&mut self.continuity, Continuity::Healthy);
        self.continuity = Continuity::Missing(match continuity {
            Continuity::Healthy => self.new_gap(reason, start, now, detail),
            Continuity::Missing(mut gap) => {
                if let Some(pos) = start {
                    earliest(&mut gap.start, pos);
                }
                if notice_in_gap {
                    self.report(RecorderReport::GapDetail {
                        reason,
                        detail: detail.to_owned(),
                    });
                }
                gap
            }
            Continuity::Recovering {
                mut gap,
                candidate,
                tail,
                ..
            } => {
                earliest(&mut gap.start, candidate.pos);
                if let Some(pos) = start {
                    earliest(&mut gap.start, pos);
                }
                if let Some(tail) = tail {
                    earliest(&mut gap.start, tail.start);
                }
                self.report(RecorderReport::GapDetail {
                    reason,
                    detail: detail.to_owned(),
                });
                gap
            }
        });
        if self.accounts.uncertain > uncertain {
            self.lose_accepted();
        }
        self.admission = if self.stopping() {
            Admission::Stopped { drain: false }
        } else {
            Admission::Omitting { drain: false }
        };
        self.accounts.check();
    }

    pub fn overflow_drained(&mut self) {
        self.admission = if self.stopping() {
            Admission::Stopped { drain: false }
        } else {
            Admission::Omitting { drain: false }
        };
    }

    pub fn terminal_begin(&mut self, detail: String) {
        self.effect = Effect::Idle;
        self.end_gap(true);
        self.admission = Admission::Faulted;
        self.refused = true;
        self.report(RecorderReport::CouldNotBegin { detail });
    }

    fn end_gap(&mut self, terminal: bool) {
        let continuity = std::mem::replace(&mut self.continuity, Continuity::Healthy);
        let gap = match continuity {
            Continuity::Healthy => return,
            Continuity::Missing(gap) | Continuity::Recovering { gap, .. } => gap,
        };
        self.report(if terminal {
            RecorderReport::GapEndedByRefusal {
                reason: gap.reason,
                start: gap.start,
            }
        } else {
            RecorderReport::GapEndedByStop {
                reason: gap.reason,
                start: gap.start,
            }
        });
    }

    pub fn finish(&mut self) {
        self.end_gap(false);
        self.admission = Admission::Off;
        self.accounts.check();
        debug_assert_eq!(
            self.accounts.queued + self.accounts.in_flight + self.accounts.buffered,
            0
        );
        debug_assert_eq!(self.retained, 0);
    }

    pub fn worker_failed(&mut self) {
        self.accounts.discarded += self.accounts.queued;
        self.accounts.queued = 0;
        self.accounts.uncertain += self.accounts.in_flight + self.accounts.buffered;
        self.accounts.in_flight = 0;
        self.accounts.buffered = 0;
        self.retained = 0;
        self.stop_failed = true;
        self.effect = Effect::Idle;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pos(offset: u64) -> StreamPos {
        StreamPos {
            offset,
            at: std::time::UNIX_EPOCH,
        }
    }
    fn opened(state: &mut State) {
        state.opening();
        state.opened();
    }
    fn recovery(state: &mut State) {
        state.fail(
            GapReason::WriteFailed,
            "failure",
            Some(pos(0)),
            Instant::now(),
        );
        opened(state);
    }
    fn confirm(state: &mut State) {
        state.confirming(false);
        state.confirmed();
    }

    #[test]
    fn candidate_queued_then_overflow_splits_only_on_confirmation() {
        let mut state = State::new(Timings::default());
        recovery(&mut state);
        let candidate = state.offer(10, 10, pos(100), 74, Instant::now()).unwrap();
        assert!(state.offer(1, 1, pos(300), 74, Instant::now()).is_none());
        assert_eq!(state.episodes(), 1);
        state.dispatch(candidate);
        assert!(state.written());
        assert_eq!(state.episodes(), 1);
        confirm(&mut state);
        state.release(candidate);
        assert_eq!(state.episodes(), 2);
        assert_eq!(state.gap_start(), Some(pos(300)));
        assert!(!state.accepting());
        assert_eq!(state.accounts().confirmed, 10);
    }

    #[test]
    fn failed_candidate_merges_tail_and_preserves_original_reason() {
        let mut state = State::new(Timings::default());
        recovery(&mut state);
        let candidate = state.offer(10, 10, pos(100), 74, Instant::now()).unwrap();
        state.dispatch(candidate);
        state.offer(1, 1, pos(300), 74, Instant::now());
        state.fail(
            GapReason::OpenFailed,
            "attempt failed",
            None,
            Instant::now(),
        );
        state.release(candidate);
        assert_eq!(state.episodes(), 1);
        assert_eq!(state.accounts().uncertain, 10);
        assert_eq!(state.accounts().discarded, 1);
        assert_eq!(state.state(), RecordingState::Gap(GapReason::WriteFailed));
    }

    #[test]
    fn retained_allocation_is_not_freed_by_dispatch_or_write_success() {
        let mut state = State::new(Timings::default());
        opened(&mut state);
        let item = state.offer(1, 1, pos(0), 65, Instant::now()).unwrap();
        state.dispatch(item);
        state.written();
        assert!(state.offer(0, 0, pos(1), 65, Instant::now()).is_none());
        assert_eq!(state.depth(), (65, 65));
        state.release(item);
        confirm(&mut state);
        assert_eq!(state.gap_start(), Some(pos(1)));
    }

    #[test]
    fn spare_capacity_is_charged_but_only_payload_is_accounted() {
        let mut state = State::new(Timings::default());
        opened(&mut state);
        let item = state.offer(1, 1024, pos(0), 1088, Instant::now()).unwrap();
        assert_eq!(state.depth(), (1088, 1088));
        assert_eq!(state.accounts().queued, 1);
        assert!(state.offer(0, 0, pos(1), 1088, Instant::now()).is_none());
        state.dispatch(item);
        state.written();
        assert_eq!(state.depth().0, 1088);
        state.release(item);
        confirm(&mut state);
        assert_eq!(state.accounts().confirmed, 1);
        assert_eq!(state.depth().0, 0);
    }

    #[test]
    fn first_retry_never_becomes_recovery_before_success() {
        let mut state = State::new(Timings::default());
        for _ in 0..30 {
            assert_eq!(state.opening(), OpenKind::First);
            state.fail(GapReason::OpenFailed, "missing", None, Instant::now());
        }
        assert_eq!(state.episodes(), 1);
        assert!(!state.unstable());
        opened(&mut state);
        state.fail(GapReason::WriteFailed, "missing", None, Instant::now());
        assert_eq!(state.opening(), OpenKind::Recovery);
    }

    #[test]
    fn an_open_retried_inside_a_gap_adds_no_detail_but_other_trouble_does() {
        let mut state = State::new(Timings::default());
        for _ in 0..30 {
            state.opening();
            state.open_failed(GapReason::DestinationMissing, "missing", Instant::now());
        }
        let reports = state.take_reports();
        let opened = |r: &&RecorderReport| matches!(r, RecorderReport::GapOpened { .. });
        assert_eq!(reports.iter().filter(opened).count(), 1);
        assert!(
            !reports
                .iter()
                .any(|r| matches!(r, RecorderReport::GapDetail { .. })),
            "a retry failing again is not news: {reports:?}"
        );
        // A different failure inside the same gap is reported, with its cause.
        state.fail(GapReason::WriteFailed, "flush failed", None, Instant::now());
        assert!(matches!(
            state.take_reports()[..],
            [RecorderReport::GapDetail {
                reason: GapReason::WriteFailed,
                ..
            }]
        ));
        assert_eq!(state.episodes(), 1);
    }

    #[test]
    fn checked_budget_empty_items_stop_cutoff_and_notice_loss() {
        let mut state = State::new(Timings::default());
        let ticket = state.offer(0, 0, pos(0), 64, Instant::now()).unwrap();
        assert!(state
            .offer(usize::MAX, usize::MAX, pos(1), usize::MAX, Instant::now())
            .is_none());
        state.request_stop();
        let before = state.accounts();
        assert!(state
            .offer(42, 42, pos(2), usize::MAX, Instant::now())
            .is_none());
        assert_eq!(state.accounts(), before);
        state.discard(ticket);
        state.release(ticket);
        for _ in 0..300 {
            state.report(RecorderReport::AccountingFailed);
        }
        assert!(state.missing_notices() > 0);
        assert!(matches!(
            state.take_reports().last(),
            Some(RecorderReport::MissingNotices { .. })
        ));
        assert!(state.take_reports().is_empty());
        assert!(state.missing_notices() > 0);
    }

    #[test]
    fn bounded_notice_text_releases_excess_capacity_at_a_utf8_boundary() {
        let mut state = State::new(Timings::default());
        let mut detail = String::with_capacity(65536);
        detail.push_str(&"€".repeat(1000));
        state.report(RecorderReport::GapDetail {
            reason: GapReason::WriteFailed,
            detail,
        });
        let report = state.take_reports().pop().unwrap();
        let RecorderReport::GapDetail { detail, .. } = report else {
            panic!("wrong report")
        };
        assert_eq!(detail.len(), 1023);
        assert!(detail.capacity() <= 1024);
    }

    #[test]
    fn arithmetic_exhaustion_and_enqueue_failure_are_explicit() {
        let mut state = State::new(Timings::default());
        state.accounts.offered = u128::MAX;
        state.accounts.confirmed = u128::MAX;
        assert!(state.offer(1, 1, pos(0), 65, Instant::now()).is_none());
        assert!(state.stopping());
        assert!(state.stop_failed());
        assert!(state
            .take_reports()
            .contains(&RecorderReport::AccountingFailed));

        let mut state = State::new(Timings::default());
        let ticket = state.offer(1, 1, pos(0), 65, Instant::now()).unwrap();
        state.enqueue_failed(ticket, Instant::now());
        state.release(ticket);
        assert_eq!(state.depth(), (0, 65));
        assert_eq!(state.accounts().discarded, 1);
        assert!(state.stop_failed());
        state.finish();
    }

    #[test]
    fn a_stop_fails_only_in_a_gap_that_lost_accepted_bytes() {
        let now = Instant::now();
        // Omitted at admission only: the open gap does not fail the stop.
        let mut state = State::new(Timings::default());
        opened(&mut state);
        assert!(state.offer(10, 10, pos(0), 1, now).is_none());
        state.request_stop();
        assert!(!state.stop_failed());

        // A failed write left its bytes uncertain.
        let mut state = State::new(Timings::default());
        opened(&mut state);
        let ticket = state.offer(10, 10, pos(0), 1024, now).unwrap();
        state.dispatch(ticket);
        state.fail(GapReason::WriteFailed, "failure", None, now);
        state.release(ticket);
        assert!(state.stop_failed());

        // A failed open discarded the accepted backlog.
        let mut state = State::new(Timings::default());
        opened(&mut state);
        let ticket = state.offer(10, 10, pos(0), 1024, now).unwrap();
        state.open_failed(GapReason::OpenFailed, "failure", now);
        state.discard(ticket);
        state.release(ticket);
        assert!(state.stop_failed());

        // The same loss, recovered before the stop, is history.
        let mut state = State::new(Timings::default());
        opened(&mut state);
        let ticket = state.offer(10, 10, pos(0), 1024, now).unwrap();
        state.dispatch(ticket);
        state.fail(GapReason::WriteFailed, "failure", None, now);
        state.release(ticket);
        opened(&mut state);
        let candidate = state.offer(10, 10, pos(10), 1024, now).unwrap();
        state.dispatch(candidate);
        state.written();
        state.release(candidate);
        confirm(&mut state);
        assert!(!state.stop_failed());
    }

    #[test]
    fn an_empty_payload_does_not_prove_recovered_continuity() {
        let mut state = State::new(Timings::default());
        recovery(&mut state);
        let item = state.offer(0, 0, pos(100), 64, Instant::now()).unwrap();
        state.dispatch(item);
        assert!(!state.written());
        confirm(&mut state);
        state.release(item);
        assert_eq!(state.gap_start(), Some(pos(0)));
        assert!(!state
            .take_reports()
            .iter()
            .any(|r| matches!(r, RecorderReport::GapClosed { .. })));
    }
}
