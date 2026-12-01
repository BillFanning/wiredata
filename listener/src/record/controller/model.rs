//! Executable accounting oracle for property tests and fuzzing. The oracle
//! keeps individual items; production keeps aggregate counts. Dispatch and
//! completion are separate input events, allowing offers and Stop between them.

use super::{state::State, state::Ticket, Accounts, GapReason, StreamPos, Timings};
use std::collections::VecDeque;
use std::time::{Duration, UNIX_EPOCH};
use tokio::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Bucket {
    Queued,
    Attempted,
    Buffered,
    Confirmed,
    Discarded,
    Uncertain,
}
struct Item {
    len: usize,
    bucket: Bucket,
    ticket: Option<Ticket>,
    retained: bool,
}
#[derive(Clone, Copy)]
enum Pending {
    Idle,
    Open,
    Write(usize),
    Confirm,
}

/// Interpret a bounded event trace and compare each committed transition with
/// an explicit per-item partition. Arbitrary event bytes are accepted; a
/// scheduling request that cannot currently run is an explicit no-op.
pub fn exercise(input: &[u8]) {
    let mut state = State::new(Timings::default());
    let mut items: Vec<Item> = Vec::new();
    let mut queue = VecDeque::new();
    let mut pending = Pending::Idle;
    let mut writer = false;
    let mut accepting = true;
    let mut stopped = false;
    let mut drain = false;
    let budget = 260;
    let mut episode_open = false;
    let mut openings = 0;
    let mut endings = 0;

    for (sequence, byte) in input.iter().take(2048).copied().enumerate() {
        match byte % 10 {
            0..=3 => {
                let len = (byte / 10) as usize;
                let pos = StreamPos {
                    offset: sequence as u64,
                    at: UNIX_EPOCH + Duration::from_secs((2048 - sequence) as u64),
                };
                let retained: usize = items
                    .iter()
                    .filter(|item| item.retained)
                    .map(|item| item.len + 64)
                    .sum();
                let admitted = !stopped && accepting && retained + len + 64 <= budget;
                let ticket = state.offer(len, len, pos, budget, Instant::now());
                assert_eq!(ticket.is_some(), admitted);
                if !stopped {
                    if accepting && !admitted {
                        accepting = false;
                        drain = true;
                    }
                    if admitted {
                        queue.push_back(items.len());
                    }
                    items.push(Item {
                        len,
                        bucket: if admitted {
                            Bucket::Queued
                        } else {
                            Bucket::Discarded
                        },
                        ticket,
                        retained: admitted,
                    });
                }
            }
            4 => {
                if matches!(pending, Pending::Idle) && !writer && !stopped {
                    state.opening();
                    pending = Pending::Open;
                }
            }
            5 => {
                if matches!(pending, Pending::Idle) && writer {
                    if let Some(index) = queue.pop_front() {
                        state.dispatch(items[index].ticket.unwrap());
                        items[index].bucket = Bucket::Attempted;
                        pending = Pending::Write(index);
                    }
                }
            }
            6 => {
                if matches!(pending, Pending::Idle) && writer {
                    state.confirming(false);
                    pending = Pending::Confirm;
                }
            }
            7 | 8 => {
                let success = byte % 10 == 7;
                match (pending, success) {
                    (Pending::Idle, _) => {}
                    (Pending::Open, true) => {
                        state.opened();
                        writer = true;
                        if !stopped && !drain {
                            accepting = true;
                        }
                    }
                    (Pending::Write(index), true) => {
                        state.written();
                        items[index].bucket = Bucket::Buffered;
                        items[index].retained = false;
                        state.release(items[index].ticket.unwrap());
                    }
                    (Pending::Confirm, true) => {
                        state.confirmed();
                        for item in &mut items {
                            if item.bucket == Bucket::Buffered {
                                item.bucket = Bucket::Confirmed;
                            }
                        }
                    }
                    (Pending::Open | Pending::Write(_) | Pending::Confirm, false) => {
                        state.fail(
                            GapReason::WriteFailed,
                            "model failure",
                            None,
                            Instant::now(),
                        );
                        accepting = false;
                        writer = false;
                        drain = false;
                        for item in &mut items {
                            match item.bucket {
                                Bucket::Attempted | Bucket::Buffered => {
                                    item.bucket = Bucket::Uncertain
                                }
                                Bucket::Queued => {
                                    state.discard(item.ticket.unwrap());
                                    item.bucket = Bucket::Discarded;
                                }
                                Bucket::Confirmed | Bucket::Discarded | Bucket::Uncertain => {}
                            }
                            if item.retained {
                                state.release(item.ticket.unwrap());
                                item.retained = false;
                            }
                        }
                        queue.clear();
                    }
                }
                pending = Pending::Idle;
            }
            9 => {
                stopped = true;
                accepting = false;
                state.request_stop();
            }
            _ => unreachable!(),
        }
        // The item oracle neither derives totals from production nor uses
        // stream offsets (Display payload lengths can differ from them).
        let mut expected = Accounts::default();
        for item in &items {
            let len = item.len as u128;
            expected.offered += len;
            match item.bucket {
                Bucket::Queued => expected.queued += len,
                Bucket::Attempted => expected.in_flight += len,
                Bucket::Buffered => expected.buffered += len,
                Bucket::Confirmed => expected.confirmed += len,
                Bucket::Discarded => expected.discarded += len,
                Bucket::Uncertain => expected.uncertain += len,
            }
        }
        assert_eq!(state.accounts(), expected, "event {sequence}, byte {byte}");
        let retained: usize = items
            .iter()
            .filter(|item| item.retained)
            .map(|item| item.len + 64)
            .sum();
        assert_eq!(state.depth().0, retained);
        assert!(state.depth().1 <= budget);
        assert_eq!(state.accepting(), accepting);
        for report in state.take_reports() {
            match report {
                super::RecorderReport::GapOpened { .. } => {
                    assert!(!episode_open, "two episodes open together");
                    episode_open = true;
                    openings += 1;
                }
                super::RecorderReport::GapClosed { .. }
                | super::RecorderReport::GapEndedByStop { .. }
                | super::RecorderReport::GapEndedByRefusal { .. } => {
                    assert!(episode_open, "terminal notice without an episode");
                    episode_open = false;
                    endings += 1;
                }
                _ => {}
            }
        }
        assert_eq!(state.episodes(), openings);
        assert_eq!(openings - endings, u64::from(episode_open));
    }
    // Settle a worker exit at the end of any prefix, including while an I/O
    // effect is pending. No physical resources exist in this pure harness.
    state.worker_failed();
    state.finish();
    for report in state.take_reports() {
        if matches!(report, super::RecorderReport::GapEndedByStop { .. }) {
            assert!(episode_open);
            episode_open = false;
            endings += 1;
        }
    }
    assert!(!episode_open);
    assert_eq!(openings, endings);
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]
        #[test]
        fn partitions_follow_the_independent_item_oracle(events in prop::collection::vec(any::<u8>(), 0..512)) {
            exercise(&events);
        }
    }
}
