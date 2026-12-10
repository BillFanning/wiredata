//! A channel's own log, shown in its Diagnostics drop-down (ADR-090).
//!
//! Each channel keeps the entries tagged with its id: up to [`PER_SEVERITY`]
//! of each severity, the oldest of that severity dropped first, so a run of
//! INFO lines cannot push out the one ERROR that mattered. An entry identical
//! to the newest one is counted on it instead of added, so a failure that
//! repeats keeps one line. The log lasts across the channel's restarts within
//! the session, as Listener's does (listener §89.1).

use std::collections::VecDeque;

use wiredata_ui::log_view::{Counts, Severity};

/// How many entries of each severity a channel keeps: Listener's default.
pub(super) const PER_SEVERITY: usize = 500;

/// One kept entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Entry {
    /// Order of recording, across all severities.
    seq: u64,
    pub(super) severity: Severity,
    /// When it last happened: a repeat moves it on.
    pub(super) time: jiff::ZonedDateTime,
    message: String,
    /// How many times it happened in a row, at least 1.
    repeats: u32,
}

impl Entry {
    /// The message, with how often it happened when more than once.
    pub(super) fn text(&self) -> String {
        if self.repeats > 1 {
            format!("{} ({} times)", self.message, self.repeats)
        } else {
            self.message.clone()
        }
    }
}

#[derive(Default)]
pub(super) struct ChannelLog {
    info: VecDeque<Entry>,
    warn: VecDeque<Entry>,
    error: VecDeque<Entry>,
    next_seq: u64,
}

impl ChannelLog {
    pub(super) fn record(
        &mut self,
        severity: Severity,
        time: jiff::ZonedDateTime,
        message: String,
    ) {
        if let Some(newest) = self.newest_mut() {
            if newest.severity == severity && newest.message == message {
                newest.repeats = newest.repeats.saturating_add(1);
                newest.time = time;
                return;
            }
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        let kept = self.kept_mut(severity);
        kept.push_back(Entry {
            seq,
            severity,
            time,
            message,
            repeats: 1,
        });
        if kept.len() > PER_SEVERITY {
            kept.pop_front();
        }
    }

    pub(super) fn counts(&self) -> Counts {
        Counts {
            info: self.info.len(),
            warn: self.warn.len(),
            error: self.error.len(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.info.is_empty() && self.warn.is_empty() && self.error.is_empty()
    }

    /// The newest entry of any severity.
    pub(super) fn newest(&self) -> Option<&Entry> {
        [self.info.back(), self.warn.back(), self.error.back()]
            .into_iter()
            .flatten()
            .max_by_key(|entry| entry.seq)
    }

    /// Every kept entry, newest first.
    pub(super) fn newest_first(&self) -> Vec<&Entry> {
        let mut all: Vec<&Entry> = self
            .info
            .iter()
            .chain(&self.warn)
            .chain(&self.error)
            .collect();
        all.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.seq));
        all
    }

    fn newest_mut(&mut self) -> Option<&mut Entry> {
        let newest = self.newest()?.seq;
        [
            self.info.back_mut(),
            self.warn.back_mut(),
            self.error.back_mut(),
        ]
        .into_iter()
        .flatten()
        .find(|entry| entry.seq == newest)
    }

    fn kept_mut(&mut self, severity: Severity) -> &mut VecDeque<Entry> {
        match severity {
            Severity::Info => &mut self.info,
            Severity::Warn => &mut self.warn,
            Severity::Error => &mut self.error,
        }
    }
}

/// The severity a log level is shown as. Talker logs nothing below Info
/// (ADR-089), so anything lower has no place in a channel's log.
pub(super) fn severity(level: tracing::Level) -> Option<Severity> {
    match level {
        tracing::Level::ERROR => Some(Severity::Error),
        tracing::Level::WARN => Some(Severity::Warn),
        tracing::Level::INFO => Some(Severity::Info),
        tracing::Level::DEBUG | tracing::Level::TRACE => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(second: i8) -> jiff::ZonedDateTime {
        jiff::civil::date(2026, 12, 10)
            .at(9, 0, second, 0)
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .unwrap()
    }

    #[test]
    fn each_severity_keeps_its_own_newest_entries() {
        let mut log = ChannelLog::default();
        log.record(Severity::Error, at(0), "the one error".to_owned());
        for n in 0..PER_SEVERITY + 10 {
            log.record(Severity::Info, at(1), format!("info {n}"));
        }
        let counts = log.counts();
        assert_eq!(counts.info, PER_SEVERITY);
        assert_eq!(counts.error, 1, "a run of INFO does not push out an ERROR");
        let texts: Vec<String> = log.newest_first().iter().map(|e| e.text()).collect();
        assert_eq!(texts[0], format!("info {}", PER_SEVERITY + 9));
        assert!(
            !texts.contains(&"info 9".to_owned()),
            "the oldest INFO went first"
        );
        assert!(texts.contains(&"info 10".to_owned()));
        assert_eq!(texts.last().unwrap(), "the one error");
    }

    #[test]
    fn a_repeat_of_the_newest_entry_is_counted_on_it() {
        let mut log = ChannelLog::default();
        log.record(Severity::Warn, at(0), "port refused".to_owned());
        log.record(Severity::Warn, at(5), "port refused".to_owned());
        log.record(Severity::Warn, at(9), "port refused".to_owned());
        assert_eq!(log.counts().warn, 1);
        let newest = log.newest().unwrap();
        assert_eq!(newest.text(), "port refused (3 times)");
        assert_eq!(newest.time, at(9), "a repeat moves the entry's time on");

        // Only the newest entry absorbs a repeat: once something else
        // happened, the same words are a new entry.
        log.record(Severity::Info, at(10), "retrying".to_owned());
        log.record(Severity::Warn, at(11), "port refused".to_owned());
        assert_eq!(log.counts().warn, 2);
        // The same words at another severity are another entry.
        log.record(Severity::Error, at(12), "port refused".to_owned());
        assert_eq!(log.counts().error, 1);
    }

    #[test]
    fn entries_come_newest_first_across_severities() {
        let mut log = ChannelLog::default();
        assert!(log.is_empty());
        assert!(log.newest().is_none());
        log.record(Severity::Info, at(0), "a".to_owned());
        log.record(Severity::Error, at(1), "b".to_owned());
        log.record(Severity::Info, at(2), "c".to_owned());
        log.record(Severity::Warn, at(3), "d".to_owned());
        let order: Vec<String> = log.newest_first().iter().map(|e| e.text()).collect();
        assert_eq!(order, ["d", "c", "b", "a"]);
        assert_eq!(log.newest().unwrap().text(), "d");
        assert!(!log.is_empty());
    }

    #[test]
    fn only_info_and_above_have_a_severity() {
        assert_eq!(severity(tracing::Level::ERROR), Some(Severity::Error));
        assert_eq!(severity(tracing::Level::WARN), Some(Severity::Warn));
        assert_eq!(severity(tracing::Level::INFO), Some(Severity::Info));
        assert_eq!(severity(tracing::Level::DEBUG), None);
        assert_eq!(severity(tracing::Level::TRACE), None);
    }
}
