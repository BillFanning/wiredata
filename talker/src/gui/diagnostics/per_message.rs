//! The per-message table: what each message suffered beside what it cost the
//! others (ADR-045, ADR-051).
//!
//! The point of a row is reading across it. A channel handles its messages one
//! at a time, so the message recording the lateness and the message causing it
//! are routinely different rows — the normal shape of a cadence problem, not an
//! anomaly.

use super::*;

/// One message's row in the per-message breakdown.
///
/// The point of the row is reading across it: `late_p99` is what this message
/// suffered, `blocked_others` is what it cost the rest. A channel where the
/// two land on different rows is the normal case, not an anomaly — the message
/// with the tightest interval absorbs the delay, and a slow infrequent one
/// causes it.
pub(in crate::gui) struct MessageRow {
    pub label: String,
    pub interval: String,
    pub sends: String,
    pub late: String,
    pub send_call: String,
    /// Longest single send of this message that delayed another: an elapsed
    /// hold time, unlike [`Self::cost_to_others`].
    pub longest_block: String,
    /// What this message cost the rest, in the two currencies that are not
    /// convertible into each other: combined waiting it imposed (summed across
    /// every message it delayed, so it can exceed `longest_block` and is never
    /// an elapsed time), and cadence points others lost outright.
    pub cost_to_others: String,
    /// This is the message that cost the others most, the one the missed-send
    /// callout names, so its row alone carries the attention tone (ADR-092).
    /// Smaller costs on other rows stay plain.
    pub culprit: bool,
}

/// Per-message cells follow the shared timing readout model (ADR-046), but the
/// row already has a Sends column, so a cell states its count only when its
/// population differs from that column: lateness is sampled for sends withheld
/// by retry backoff, and the send call is timed for writes that failed.
fn cell_summary(histogram: DurationHistogram, sends: u64) -> String {
    let Some(figures) = timing_figures(histogram) else {
        return NO_MEASUREMENT.to_owned();
    };
    let samples = histogram.sample_count();
    if samples == sends {
        figures
    } else {
        format!("{figures} of {}", thousands(samples))
    }
}

pub(in crate::gui) fn per_message_rows(
    counts: &[u64],
    timing: &[MessageTiming],
) -> Vec<MessageRow> {
    let culprit = culprit(timing);
    timing
        .iter()
        .enumerate()
        .map(|(index, message)| {
            let sends = counts.get(index).copied().unwrap_or(0);
            MessageRow {
                // Messages are identified by their position in the Messages
                // editor, one-based to match what the editor shows.
                label: format!("#{}", index + 1),
                interval: if message.interval.is_zero() {
                    "dormant".to_owned()
                } else if message.interval_changed {
                    // The histograms beside this are cumulative, so they also span
                    // any earlier interval this message ran at.
                    format!("{} (changed)", format_interval(message.interval))
                } else {
                    format_interval(message.interval)
                },
                sends: thousands(sends),
                late: cell_summary(message.deadline_lateness, sends),
                // No render column: payload construction typically takes 1-3 us,
                // below the 50 us first bucket of the histogram that would
                // report it. Render stays in the clipboard report and the
                // channel-wide work line, which still catch a pathological
                // payload.
                send_call: cell_summary(message.send_duration, sends),
                longest_block: if message.longest_block.is_zero() {
                    NO_MEASUREMENT.to_owned()
                } else {
                    let noun = if message.blocking_sends == 1 {
                        "send"
                    } else {
                        "sends"
                    };
                    format!(
                        "{} in {} {noun}",
                        compact_duration(message.longest_block),
                        thousands(message.blocking_sends)
                    )
                },
                // Two units in one cell, each with its noun attached, because
                // they answer one question: what this message cost the others.
                cost_to_others: match (message.blocked_others.is_zero(), message.missed_others == 0)
                {
                    (true, true) => NO_MEASUREMENT.to_owned(),
                    (false, true) => format!("{} late", compact_duration(message.blocked_others)),
                    (true, false) => format!("{} missed", thousands(message.missed_others)),
                    (false, false) => format!(
                        "{} late · {} missed",
                        compact_duration(message.blocked_others),
                        thousands(message.missed_others)
                    ),
                },
                culprit: culprit == Some(index),
            }
        })
        .collect()
}

pub(in crate::gui) const PER_MESSAGE_TOOLTIP: Hover = Hover::new(
    "One row per message, numbered as in the Messages editor. Read across a row, not down a \
     column.\n\n\
     Late is what the message suffered: how long after its scheduled time the channel got to \
     it.\n\n\
     Longest block and Cost to others are what the message cost the others. Longest block is \
     the longest single send of this message that held up another message. Cost to others adds \
     up how long other messages waited behind it, and counts the sends they missed while it was \
     sending.\n\n\
     These are different kinds of figure. The waiting is added up over several messages, so it \
     can be longer than the send that caused it, and it is not a span of time. A missed send \
     never happened at all, which is not the same as a late one. Misses are counted as they \
     happen, so they can still be traced to a message when the channel is too overloaded to \
     reach many of its scheduled times.\n\n\
     The message that suffers and the message that causes it are usually on different rows. A \
     channel sends its messages one at a time, so a slow message that sends rarely can make a \
     fast one very late while showing almost no lateness itself.\n\n\
     Sends counts the messages the interface accepted. A timing figure adds its own count only \
     where it differs: lateness is measured before a send can be held back during a retry wait, \
     and the send call is also timed for writes that failed.\n\n\
     Figures cover the whole run. A percentile appears only where it differs from the worst \
     value. The last ~10 s, for the channel as a whole, is on the Cadence row.",
);

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use crate::core::telemetry::MessageTiming;

    /// The row exists so a reader can see the victim and the culprit are
    /// different messages. This pins that shape.
    #[test]
    fn per_message_rows_separate_what_a_message_suffered_from_what_it_caused() {
        let mut victim = MessageTiming {
            interval: Duration::from_millis(50),
            ..MessageTiming::default()
        };
        victim.deadline_lateness.record(Duration::from_millis(9));
        victim.send_duration.record(Duration::from_micros(300));

        let mut culprit = MessageTiming {
            interval: Duration::from_secs(2),
            blocked_others: Duration::from_millis(430),
            blocking_sends: 4,
            longest_block: Duration::from_millis(120),
            missed_others: 37,
            ..MessageTiming::default()
        };
        culprit.deadline_lateness.record(Duration::from_micros(80));
        culprit.send_duration.record(Duration::from_millis(120));

        let rows = per_message_rows(&[600, 4], &[victim, culprit]);
        assert_eq!(rows.len(), 2);

        // #1 is late and blames nobody.
        assert_eq!(rows[0].label, "#1");
        assert_eq!(rows[0].interval, "50 ms");
        assert_eq!(rows[0].sends, "600");
        assert_eq!(rows[0].late, "worst 9 ms of 1");
        assert_eq!(rows[0].longest_block, "—");
        assert_eq!(rows[0].cost_to_others, "—");
        assert!(!rows[0].culprit);

        // #2 is barely late itself, and is charged for what it cost.
        assert_eq!(rows[1].label, "#2");
        assert_eq!(rows[1].late, "worst 80.0 µs of 1");
        assert_eq!(rows[1].send_call, "worst 120 ms of 1");
        // The hold is its own cell because it is the one elapsed time here:
        // the combined waiting sums across victims and the misses are a count,
        // so neither may be read as a duration the channel actually spent.
        assert_eq!(rows[1].longest_block, "120 ms in 4 sends");
        assert_eq!(rows[1].cost_to_others, "430 ms late · 37 missed");
        assert!(rows[1].culprit);
    }

    #[test]
    fn one_blocking_send_is_one_send() {
        let message = MessageTiming {
            interval: Duration::from_millis(3),
            blocked_others: Duration::from_micros(5),
            blocking_sends: 1,
            longest_block: Duration::from_micros(8),
            ..MessageTiming::default()
        };
        let rows = per_message_rows(&[10], &[MessageTiming::default(), message]);
        assert_eq!(rows[1].longest_block, "8.00 µs in 1 send");
    }

    /// The hand check that raised ADR-092: five messages due together every
    /// 3 ms. Message #1 was charged with 32 misses, #2 and #3 with a few each
    /// for blocks of under 10 µs. Only the message the callout names is
    /// marked; the small costs keep their figures and lose the mark.
    #[test]
    fn only_the_message_that_cost_the_others_most_is_marked() {
        let cost = |missed_others, blocked_us| MessageTiming {
            interval: Duration::from_millis(3),
            missed_others,
            blocked_others: Duration::from_micros(blocked_us),
            blocking_sends: u64::from(blocked_us > 0),
            longest_block: Duration::from_micros(blocked_us),
            ..MessageTiming::default()
        };
        let timing = [cost(32, 0), cost(3, 5), cost(2, 5), cost(0, 0)];
        let rows = per_message_rows(&[20_316, 20_307, 20_306, 20_305], &timing);
        let marked: Vec<bool> = rows.iter().map(|row| row.culprit).collect();
        assert_eq!(marked, [true, false, false, false]);
        assert_eq!(rows[1].cost_to_others, "5.00 µs late · 3 missed");

        // With no misses, the message that delayed the others longest is the
        // one named and marked.
        let timing = [cost(0, 40), cost(0, 400), cost(0, 0)];
        let marked: Vec<bool> = per_message_rows(&[1, 1, 1], &timing)
            .iter()
            .map(|row| row.culprit)
            .collect();
        assert_eq!(marked, [false, true, false]);
    }

    /// The Sends column already carries the count, so a timing cell repeats it
    /// only where its own population differs.
    #[test]
    fn per_message_cells_repeat_the_send_count_only_when_it_differs() {
        let mut matching = MessageTiming::default();
        for _ in 0..3 {
            matching.deadline_lateness.record(Duration::from_millis(1));
            matching.send_duration.record(Duration::from_micros(200));
        }
        let rows = per_message_rows(&[3], &[matching]);
        assert_eq!(rows[0].sends, "3");
        assert_eq!(rows[0].late, "worst 1.00 ms", "count is already a column");
        assert_eq!(rows[0].send_call, "worst 200 µs");

        // Retry backoff samples lateness for sends it then withholds, so this
        // population outruns the successful-send count — and that gap is the
        // evidence, so it is stated.
        let mut withheld = matching;
        for _ in 0..9 {
            withheld.deadline_lateness.record(Duration::from_millis(1));
        }
        let rows = per_message_rows(&[3], &[withheld]);
        assert_eq!(rows[0].late, "worst 1.00 ms of 12");
        assert_eq!(rows[0].send_call, "worst 200 µs");
    }

    #[test]
    fn per_message_rows_mark_dormant_messages_and_missing_measurements() {
        let dormant = MessageTiming::default();
        let rows = per_message_rows(&[], &[dormant]);
        assert_eq!(rows[0].interval, "dormant");
        assert_eq!(rows[0].sends, "0");
        // No samples is not the same as a measured zero.
        assert_eq!(rows[0].late, "—");
        assert_eq!(rows[0].send_call, "—");
        assert_eq!(rows[0].longest_block, "—");
        assert_eq!(rows[0].cost_to_others, "—");
    }
}
