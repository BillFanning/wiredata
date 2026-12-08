//! Releasing the stream to the view and the Display recording (§50.2,
//! ADR-102).
//!
//! The view and the `.disp` take bytes only once they are released, so a
//! Mark is placed on one stream, by one rule, however the input was split
//! into reads. Bytes that could still be the start of a match placing
//! something before its first byte are held until the next read shows
//! whether they are; the pipeline decides how many, and when to let go of
//! them early. The `.raw` never waits for this.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::core::MatchRuleId;
use crate::transport::ReceivedData;

/// The longest a byte is held (§50.2): a partial match never hides bytes
/// for longer than this.
pub const HOLD_LIMIT: Duration = Duration::from_millis(200);

/// Part of one read: `data.payload[from..to]`, at stream offset `offset`.
#[derive(Clone, Debug)]
pub(crate) struct Piece {
    pub data: Arc<ReceivedData>,
    pub from: usize,
    pub to: usize,
    /// Stream offset of the first byte.
    pub offset: u64,
    /// View offset of the first byte; `None` when the read arrived while the
    /// view was paused, so its bytes never enter it (§50).
    pub view: Option<u64>,
}

impl Piece {
    /// The whole of `data`.
    pub fn whole(data: Arc<ReceivedData>, offset: u64, view: Option<u64>) -> Self {
        let to = data.payload.len();
        Self {
            data,
            from: 0,
            to,
            offset,
            view,
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.data.payload[self.from..self.to]
    }

    pub fn len(&self) -> usize {
        self.to - self.from
    }

    fn end(&self) -> u64 {
        self.offset + self.len() as u64
    }

    /// Split off everything from `at` bytes in, leaving the first `at`.
    fn split_off(&mut self, at: usize) -> Self {
        let rest = Self {
            data: Arc::clone(&self.data),
            from: self.from + at,
            to: self.to,
            offset: self.offset + at as u64,
            view: self.view.map(|v| v + at as u64),
        };
        self.to = self.from + at;
        rest
    }
}

/// A Mark annotation waiting for its byte to be released (§50.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Anchor {
    /// Stream offset of the byte it is attached to.
    pub offset: u64,
    /// Stream offset of its match's first byte, and its rule's place in
    /// config order: together they order the annotations on one byte as a
    /// whole read fires them, however the matches split across reads.
    pub start: u64,
    pub rank: usize,
    pub rule_id: MatchRuleId,
    pub before: bool,
    pub text: String,
}

/// A piece let go, with the annotations on its bytes, in the order placed.
#[derive(Debug)]
pub(crate) struct Released {
    pub piece: Piece,
    pub marks: Vec<Anchor>,
}

/// The bytes not yet released, and the annotations waiting for them.
#[derive(Default)]
pub(crate) struct Release {
    held: VecDeque<Piece>,
    waiting: Vec<Anchor>,
}

impl Release {
    /// How many bytes are held.
    pub fn held_len(&self) -> usize {
        self.held.iter().map(Piece::len).sum()
    }

    /// The first byte not yet released, when the next read starts at `next`.
    pub fn start(&self, next: u64) -> u64 {
        self.held.front().map_or(next, |p| p.offset)
    }

    /// When the oldest held byte must be released by.
    pub fn deadline(&self) -> Option<Instant> {
        self.held
            .front()
            .map(|p| p.data.received_at.monotonic + HOLD_LIMIT)
    }

    /// Take `read` and the annotations its firings placed, and release all
    /// but the last `keep` bytes not yet released. An annotation on a byte
    /// already released goes at the start of `read` instead: the read where
    /// its match completed (§50.2).
    pub fn take(&mut self, read: Piece, marks: Vec<Anchor>, keep: usize) -> Vec<Released> {
        let start = self.start(read.offset);
        for mut mark in marks {
            if mark.offset < start {
                mark.offset = read.offset;
            }
            self.waiting.push(mark);
        }
        self.held.push_back(read);
        let release = self.held_len().saturating_sub(keep);
        self.release(release)
    }

    /// Release everything held.
    pub fn take_all(&mut self) -> Vec<Released> {
        self.release(self.held_len())
    }

    fn release(&mut self, mut count: usize) -> Vec<Released> {
        let mut out = Vec::new();
        while count > 0 {
            let Some(mut piece) = self.held.pop_front() else {
                break;
            };
            if piece.len() > count {
                let rest = piece.split_off(count);
                self.held.push_front(rest);
            }
            count -= piece.len();
            let (start, end) = (piece.offset, piece.end());
            let (mut marks, waiting): (Vec<Anchor>, Vec<Anchor>) =
                std::mem::take(&mut self.waiting)
                    .into_iter()
                    .partition(|m| (start..end).contains(&m.offset));
            self.waiting = waiting;
            // Stable, so one rule's actions keep their order.
            marks.sort_by_key(|m| (m.offset, m.start, m.rank));
            out.push(Released { piece, marks });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{ChannelId, ChunkTime};

    fn read(bytes: &[u8], offset: u64) -> Piece {
        let data = Arc::new(ReceivedData {
            channel_id: ChannelId::new(),
            payload: bytes.to_vec(),
            received_at: ChunkTime::now(),
        });
        Piece::whole(data, offset, Some(offset))
    }

    fn mark(offset: u64) -> Anchor {
        Anchor {
            offset,
            start: offset,
            rank: 0,
            rule_id: MatchRuleId::new(),
            before: true,
            text: "[t]".to_owned(),
        }
    }

    fn offsets(released: &Released) -> Vec<u64> {
        released.marks.iter().map(|m| m.offset).collect()
    }

    fn bytes(released: &[Released]) -> Vec<u8> {
        released
            .iter()
            .flat_map(|r| r.piece.bytes().to_vec())
            .collect()
    }

    #[test]
    fn held_bytes_wait_for_the_next_read_and_take_its_mark() {
        let mut release = Release::default();
        let out = release.take(read(b"ab$G", 0), Vec::new(), 2);
        assert_eq!(bytes(&out), b"ab");
        assert_eq!(release.held_len(), 2);
        let out = release.take(read(b"PGGA", 4), vec![mark(2)], 0);
        assert_eq!(bytes(&out), b"$GPGGA");
        assert_eq!(out[0].piece.offset, 2);
        assert_eq!(offsets(&out[0]), [2], "on the held `$`, where it began");
        assert!(out[1].marks.is_empty());
    }

    #[test]
    fn a_mark_on_a_released_byte_goes_at_the_start_of_its_read() {
        let mut release = Release::default();
        let _ = release.take(read(b"ab$G", 0), Vec::new(), 0);
        let out = release.take(read(b"PGGA", 4), vec![mark(2)], 0);
        assert_eq!(offsets(&out[0]), [4]);
    }

    #[test]
    fn a_hold_can_span_several_reads_and_keeps_each_ones_arrival() {
        let mut release = Release::default();
        let first = read(b"$", 0);
        let arrived = first.data.received_at;
        let _ = release.take(first, Vec::new(), 1);
        let _ = release.take(read(b"G", 1), Vec::new(), 2);
        assert_eq!(
            release.deadline(),
            Some(arrived.monotonic + HOLD_LIMIT),
            "the oldest held byte sets the deadline"
        );
        let out = release.take_all();
        assert_eq!(bytes(&out), b"$G");
        assert_eq!(out[0].piece.data.received_at.monotonic, arrived.monotonic);
        assert_eq!(release.deadline(), None);
    }
}
