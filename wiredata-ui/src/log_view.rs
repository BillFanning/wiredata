//! The Diagnostics drop-down both applications put in a channel's pane: its
//! one-line header and the log inside it (listener ADR-104, talker ADR-090).
//!
//! Each application keeps its own entries and decides which of its card's rows
//! want attention; this module draws them the same way in both, so a reader
//! moving between the two windows reads one layout.
//!
//! The log has no filter by severity. A channel's log holds few entries, so a
//! filter hid almost nothing and cost a row (listener ADR-104).

use std::hash::Hash;

use egui::{text::LayoutJob, RichText, TextFormat, Ui, WidgetText};

use crate::diagnostics::{attention_text, SignalTone};
use crate::palette::active;

/// A log entry's severity, as both applications word it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warn,
    Error,
}

impl Severity {
    /// The word an entry prints, padded to one width so the messages line up.
    pub fn word(self) -> &'static str {
        match self {
            Self::Info => "INFO ",
            Self::Warn => "WARN ",
            Self::Error => "ERROR",
        }
    }

    /// INFO is the baseline the other two are read against, so it is unmarked.
    pub fn tone(self) -> SignalTone {
        match self {
            Self::Info => SignalTone::Neutral,
            Self::Warn => SignalTone::Warning,
            Self::Error => SignalTone::Fault,
        }
    }
}

/// How many entries of each severity a channel's log keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub info: usize,
    pub warn: usize,
    pub error: usize,
}

/// The drop-down's header, drawn into the horizontal row of a collapsing
/// header: "Diagnostics", the counts, each card row wanting attention by name,
/// then the newest entry shortened to a phrase.
///
/// The card sits inside the drop-down, so a row marked ⚠ is named here, where
/// a closed drop-down still shows it, by its ⚠ and its name rather than by
/// colour alone. The newest entry is truncated rather than wrapped: a header
/// of varying height made egui's two layout passes disagree and repaint
/// without end. Its full text is in the log below.
pub fn header(
    ui: &mut Ui,
    counts: Counts,
    attention: &[(&str, SignalTone)],
    newest: Option<(Severity, &str)>,
) {
    ui.label("Diagnostics");
    ui.label(
        RichText::new(format!(
            "({} info · {} warn · {} err)",
            counts.info, counts.warn, counts.error
        ))
        .weak(),
    );
    for (row, tone) in attention {
        let note = attention_text(ui, row, *tone, None);
        ui.label(note);
    }
    let headline: WidgetText = match newest {
        Some((severity, message)) => {
            let text = format!(
                "{}  {}",
                severity.word().trim_end(),
                headline_phrase(message)
            );
            attention_text(ui, &text, severity.tone(), None).into()
        }
        None => RichText::new("no diagnostics yet").weak().into(),
    };
    ui.add(egui::Label::new(headline).truncate());
}

/// The scrolling log inside the drop-down, newest entry first. `add_entries`
/// draws them with [`entry`]; an empty log says so.
pub fn log_area(
    ui: &mut Ui,
    id_salt: impl Hash,
    is_empty: bool,
    add_entries: impl FnOnce(&mut Ui),
) {
    egui::ScrollArea::vertical()
        .id_salt(id_salt)
        .max_height(200.0)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // Inside the scroll area (fixed height, auto_shrink off), the
            // available width is the stable wrap target — don't derive it from
            // `clip_rect`/`cursor`, which vary between egui's two layout passes
            // and were destabilizing the layout.
            let width = ui.available_width();
            ui.set_max_width(width);
            if is_empty {
                ui.label(RichText::new("no diagnostics yet").weak());
            } else {
                add_entries(ui);
            }
        });
}

/// One entry: the local time of day, the severity word and the message,
/// wrapped so a long message stays readable. A warning or an error leads with
/// a ⚠ in its colour and its words are in the text colour; an INFO entry is
/// in the weak colour (talker ADR-085, listener ADR-092).
pub fn entry(ui: &mut Ui, time_of_day: &str, severity: Severity, message: &str) {
    let palette = active(ui);
    let (mark, color) = match severity {
        Severity::Info => (None, ui.visuals().weak_text_color()),
        Severity::Warn => (Some(palette.warning), ui.visuals().text_color()),
        Severity::Error => (Some(palette.fault), ui.visuals().text_color()),
    };
    let font = egui::TextStyle::Body.resolve(ui.style());
    let format = |color| TextFormat {
        font_id: font.clone(),
        color,
        ..TextFormat::default()
    };
    let mut job = LayoutJob::default();
    if let Some(mark) = mark {
        job.append("\u{26A0} ", 0.0, format(mark));
    }
    job.append(
        &format!("{time_of_day}  {}  {message}", severity.word()),
        0.0,
        format(color),
    );
    ui.add(egui::Label::new(job).wrap());
}

/// `hh:mm:ss.mmm`, with the milliseconds cut, never rounded.
pub fn time_of_day(hour: i8, minute: i8, second: i8, nanosecond: i32) -> String {
    format!(
        "{hour:02}:{minute:02}:{second:02}.{:03}",
        nanosecond / 1_000_000
    )
}

/// A message shortened for the header at its natural boundaries: a
/// `→ target` tail, an explanatory clause after a second `: `, or one after a
/// ` — ` dash. The first `<name>: <kind>` is kept.
pub fn headline_phrase(message: &str) -> String {
    let head = message.split('→').next().unwrap_or(message).trim();
    let mut cut = head.len();
    if let Some(dash) = head.find(" — ") {
        cut = cut.min(dash);
    }
    if let Some(first_colon) = head.find(": ") {
        if let Some(rel) = head[first_colon + 2..].find(": ") {
            cut = cut.min(first_colon + 2 + rel);
        }
    }
    head[..cut].trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headline_phrase_cuts_at_natural_boundaries() {
        // `→ target` is dropped (recording destination).
        assert_eq!(
            headline_phrase("Raw recording started → C:\\captures\\today"),
            "Raw recording started"
        );
        // A second `: detail` (the OS reason) is dropped; the "<name>: <kind>" is kept.
        assert_eq!(
            headline_phrase(
                "UDP_Channel3: failed to bind interface: Only one usage of each socket \
                 address (os error 10048)"
            ),
            "UDP_Channel3: failed to bind interface"
        );
        // A ` — ` explanatory clause is dropped.
        assert_eq!(
            headline_phrase("recording could not start — check the destination"),
            "recording could not start"
        );
        // No boundary → the whole (trimmed) message is kept (egui ellipsizes if needed).
        assert_eq!(headline_phrase("connected"), "connected");
        assert_eq!(headline_phrase("  spaced  "), "spaced");
    }

    #[test]
    fn every_severity_word_has_one_width_and_only_info_is_unmarked() {
        for severity in [Severity::Info, Severity::Warn, Severity::Error] {
            assert_eq!(severity.word().len(), 5, "{severity:?}");
        }
        assert_eq!(Severity::Info.tone(), SignalTone::Neutral);
        assert_eq!(Severity::Warn.tone(), SignalTone::Warning);
        assert_eq!(Severity::Error.tone(), SignalTone::Fault);
    }

    #[test]
    fn the_time_of_day_cuts_milliseconds() {
        assert_eq!(time_of_day(9, 5, 7, 123_999_999), "09:05:07.123");
    }
}
