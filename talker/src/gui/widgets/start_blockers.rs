//! The interface summary line and the reasons Start is disabled. Kept
//! together: the summary's `?` marks must match the blockers exactly.

use std::{net::Ipv4Addr, ops::ControlFlow};

use wiredata_ui::hover::{Hover, ShowHover};

use crate::core::channel::ChannelField;
use crate::gui::draft::{
    multicast_ttl, ConnDraft, ConnKind, PayloadKind, ScheduleDraft, UdpModeDraft,
};
use crate::gui::{MessageAnalysisCache, MessageDraftAnalysis};

use super::*;

// ── Interface summary / start blockers ────────────────────────────────────────

/// The hover of the line in a channel's header that gives its interface.
const INTERFACE_SUMMARY_HOVER: Hover = Hover::new(
    "This channel's interface, as Configure interface sets it.\n\n\
     For UDP: the mode, then the address and port the datagrams go to, and the local \
     port they are sent from when one is set.\n\n\
     For serial: the port, then the baud rate, data bits, parity and stop bits, as in \
     9600,8,N,1, and the flow control.\n\n\
     A ? marks a setting that is missing or not valid yet. The channel cannot start \
     until it is filled in.",
);

/// Render [`interface_summary`] in a channel header, splitting on `?`
/// markers so unknown / unfilled fields show up as a **bold red** glyph
/// rather than blending into the rest of the weak-grey summary text. Every
/// piece carries the line's hover.
pub(in crate::gui) fn show_interface_summary(ui: &mut egui::Ui, conn: &ConnDraft) {
    let text = interface_summary(conn);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let mut buf = String::new();
        let flush = |ui: &mut egui::Ui, buf: &mut String| {
            if !buf.is_empty() {
                ui.weak(std::mem::take(buf))
                    .on_hover(&INTERFACE_SUMMARY_HOVER);
            }
        };
        // Render the ? as inline text with a red background — RichText
        // sits on the same text baseline as the surrounding weak-grey
        // labels, so the badge looks the same size and alignment in
        // every channel (a Frame-wrapped version offsets vertically
        // and reads as a different chrome than the rest of the line).
        // Padded with thin spaces so the background extends past the
        // glyph instead of clinging to it.
        let red_bg = egui::Color32::from_rgb(200, 50, 50);
        for c in text.chars() {
            if c == '?' {
                flush(ui, &mut buf);
                ui.label(
                    egui::RichText::new("\u{2009}?\u{2009}")
                        .color(egui::Color32::WHITE)
                        .strong()
                        .background_color(red_bg),
                )
                .on_hover(&INTERFACE_SUMMARY_HOVER);
            } else {
                buf.push(c);
            }
        }
        flush(ui, &mut buf);
    });
}

/// One-line, human-readable summary of a channel's selected interface and
/// its parameters, shown in the channel list and detail header so the active
/// config is visible at a glance without expanding the editor. Uses the
/// draft's current strings — invalid or missing parts show as `?`.
pub(in crate::gui) fn interface_summary(conn: &ConnDraft) -> String {
    // The `?`s are the boxes Start's reasons name, so the two cannot
    // disagree (ADR-087).
    let refused = channel_refusals(conn);
    // `s`, or the `?` [`show_interface_summary`] paints as a red pill when
    // the box is refused.
    let or_q = |s: &'_ str, field: Field| -> String {
        if refused.get(field).is_some() {
            "?".to_owned()
        } else {
            s.to_owned()
        }
    };
    let lp = if conn.local_port.is_empty() {
        String::new()
    } else {
        format!(" (local {})", or_q(&conn.local_port, Field::LocalPort))
    };
    match conn.kind() {
        ConnKind::Serial => {
            let data = conn.data_bits;
            // Conventional serial notation — `9600,8,N,1` — matching listener's
            // status line. Spelling the parity out made the one field that has
            // a standard abbreviation the odd one in the group.
            let parity = match conn.parity {
                1 => "O",
                2 => "E",
                _ => "N",
            };
            let stop = conn.stop_bits;
            let flow = match conn.flow_control {
                1 => "XON/XOFF",
                2 => "RTS/CTS",
                _ => "None",
            };
            let baud = conn.baud_rate.to_string();
            format!(
                "Serial: {} {},{},{},{} flow:{}",
                or_q(&conn.serial_port, Field::SerialPort),
                or_q(&baud, Field::BaudRate),
                data,
                parity,
                stop,
                flow,
            )
        }
        ConnKind::Udp => {
            let (label, pair) = match conn.udp_mode {
                UdpModeDraft::Unicast => ("unicast", &conn.udp_unicast),
                UdpModeDraft::Broadcast => ("broadcast", &conn.udp_broadcast),
                UdpModeDraft::Multicast => ("multicast", &conn.udp_multicast),
            };
            let addr = or_q(&pair.addr, Field::Address);
            // An IPv6 address is bracketed, as in a socket address, so its
            // last group does not read as the port.
            let addr = if addr.contains(':') {
                format!("[{addr}]")
            } else {
                addr
            };
            format!("UDP {label} {addr}:{}{lp}", or_q(&pair.port, Field::Port))
        }
    }
}

/// A start-blocker sink: receives each blocker as the box it is about, if
/// one, and a **lazy** formatter (so a caller that only asks "is there any?"
/// never formats or allocates), and can stop the walk early by returning
/// `Break`.
type BlockerSink<'s> = dyn FnMut(Option<Field>, &dyn Fn() -> String) -> ControlFlow<()> + 's;

/// A box in a channel's editor that a reason Start is disabled can be about.
/// A message's boxes carry the message's index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::gui) enum Field {
    SerialPort,
    BaudRate,
    /// The destination address, or the multicast group.
    Address,
    /// The destination port.
    Port,
    LocalPort,
    Ttl,
    Interval(usize),
    Hex(usize),
    NmeaTalker(usize),
    NmeaSentence(usize),
    /// A UTF-8, ASCII or UTF-16 message's text: a malformed ‹XX› marker, or
    /// anything else that stops the text compiling.
    Text(usize),
}

impl From<ChannelField> for Field {
    fn from(field: ChannelField) -> Self {
        match field {
            ChannelField::SerialPort => Self::SerialPort,
            ChannelField::BaudRate => Self::BaudRate,
            ChannelField::Address => Self::Address,
            ChannelField::Port => Self::Port,
            ChannelField::Ttl => Self::Ttl,
        }
    }
}

/// The boxes a check refuses, each with the check's words: what the editor
/// outlines (ADR-087). A box is in it whenever its value would be refused;
/// whether it has the keyboard cursor is the outline's concern.
#[derive(Debug, Default)]
pub(in crate::gui) struct Refusals(Vec<(Field, String)>);

impl Refusals {
    /// Why `field` is refused, each reason on its own line; `None` when it
    /// is not.
    pub(in crate::gui) fn get(&self, field: Field) -> Option<String> {
        let reasons: Vec<&str> = self
            .0
            .iter()
            .filter(|(f, _)| *f == field)
            .map(|(_, why)| why.as_str())
            .collect();
        (!reasons.is_empty()).then(|| reasons.join("\n"))
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.len()
    }

    #[cfg(test)]
    fn iter(&self) -> impl Iterator<Item = &(Field, String)> {
        self.0.iter()
    }

    /// The boxes a walk names, with the reason's words as a hover: without
    /// the "Channel: " or "Message N: " the list of reasons puts first.
    fn collect(walk: impl FnOnce(&mut BlockerSink) -> ControlFlow<()>) -> Self {
        let mut out = Vec::new();
        let _ = walk(&mut |field, blocker| {
            if let Some(field) = field {
                let line = blocker();
                let words = line.split_once(": ").map_or(line.as_str(), |(_, w)| w);
                let mut chars = words.chars();
                let hover = chars
                    .next()
                    .map(|first| first.to_uppercase().chain(chars).collect())
                    .unwrap_or_default();
                out.push((field, hover));
            }
            ControlFlow::Continue(())
        });
        Self(out)
    }
}

/// The channel's interface boxes that Start's reasons name.
pub(in crate::gui) fn channel_refusals(conn: &ConnDraft) -> Refusals {
    Refusals::collect(|sink| channel_blockers(conn, sink))
}

/// A message's boxes that Start's reasons name. `idx` is the message's
/// index, as its [`Field`]s carry it.
pub(in crate::gui) fn message_refusals(
    idx: usize,
    entry: &ScheduleDraft,
    analysis: &MessageDraftAnalysis,
) -> Refusals {
    Refusals::collect(|sink| message_blockers(idx, entry, analysis, sink))
}

/// Enumerate the specific reasons the Start button is disabled for a
/// channel — one human-readable line per problem. Returned in the same
/// order they appear in the editor (channel fields first, then per-message
/// issues from top to bottom).
pub(in crate::gui) fn start_blockers_analyzed(
    conn: &ConnDraft,
    messages: &[ScheduleDraft],
    analyses: &[MessageAnalysisCache],
) -> Vec<String> {
    let mut out = Vec::new();
    let _ = visit_start_blockers(conn, messages, analyses, &mut |_, blocker| {
        out.push(blocker());
        ControlFlow::Continue(())
    });
    out
}

/// Whether any start blocker exists — [`start_blockers_analyzed`]'s predicate
/// without its strings. This runs for **every** channel on every frame (the
/// Start-all gate); the walk stops at the first blocker and, because blockers
/// reach the sink lazily, formats nothing.
pub(in crate::gui) fn any_start_blocker_analyzed(
    conn: &ConnDraft,
    messages: &[ScheduleDraft],
    analyses: &[MessageAnalysisCache],
) -> bool {
    visit_start_blockers(conn, messages, analyses, &mut |_, _| ControlFlow::Break(())).is_break()
}

/// Why this channel's interface fields cannot run, without the "Channel: "
/// prefix: the lines the Start hover gives, for Save to list when the
/// interface cannot even be read (so Save names each field, not one
/// generic line).
pub(in crate::gui) fn interface_blockers(conn: &ConnDraft) -> Vec<String> {
    let mut out = Vec::new();
    let _ = channel_blockers(conn, &mut |_, blocker| {
        let line = blocker();
        out.push(
            line.strip_prefix("Channel: ")
                .map_or(line.clone(), str::to_owned),
        );
        ControlFlow::Continue(())
    });
    out
}

/// The single source of truth both frontends walk.
fn visit_start_blockers(
    conn: &ConnDraft,
    messages: &[ScheduleDraft],
    analyses: &[MessageAnalysisCache],
    sink: &mut BlockerSink,
) -> ControlFlow<()> {
    channel_blockers(conn, sink)?;
    if messages.is_empty() {
        sink(None, &|| {
            "No messages defined — add at least one".to_string()
        })?;
    } else {
        let mut any_complete = false;
        for (i, message) in messages.iter().enumerate() {
            let Some(analysis) = analyses.get(i).and_then(|cached| cached.analysis.as_ref()) else {
                return sink(None, &|| "Message analysis is not ready".to_string());
            };
            any_complete |= analysis.config.is_some();
            message_blockers(i, message, analysis, sink)?;
        }
        if !any_complete {
            sink(None, &|| "No message is fully filled in".to_string())?;
        }
    }
    ControlFlow::Continue(())
}

fn channel_blockers(conn: &ConnDraft, sink: &mut BlockerSink) -> ControlFlow<()> {
    match conn.kind() {
        ConnKind::Serial => {
            if conn.serial_port.is_empty() {
                sink(Some(Field::SerialPort), &|| {
                    "Channel: select a serial port".to_string()
                })?;
            }
        }
        ConnKind::Udp => {
            let (mode_label, pair, addr_label) = match conn.udp_mode {
                UdpModeDraft::Unicast => ("destination", &conn.udp_unicast, "address"),
                UdpModeDraft::Broadcast => ("broadcast", &conn.udp_broadcast, "address"),
                UdpModeDraft::Multicast => ("multicast", &conn.udp_multicast, "group"),
            };
            // Unicast takes IPv6 too (TI-6).
            let parses = match conn.udp_mode {
                UdpModeDraft::Unicast => pair.addr.parse::<std::net::IpAddr>().is_ok(),
                _ => pair.addr.parse::<Ipv4Addr>().is_ok(),
            };
            if !parses {
                let what = if conn.udp_mode == UdpModeDraft::Unicast {
                    "an IPv4 or IPv6 address"
                } else {
                    "IPv4"
                };
                sink(Some(Field::Address), &|| {
                    format!("Channel: {mode_label} {addr_label} must be {what}")
                })?;
            }
            if pair.port.parse::<u16>().is_err() {
                sink(Some(Field::Port), &|| {
                    format!("Channel: {mode_label} port must be 1–65535")
                })?;
            }
            if invalid_parse::<u16>(&conn.local_port) {
                sink(Some(Field::LocalPort), &|| {
                    "Channel: local port must be 1–65535".to_string()
                })?;
            }
            if conn.udp_mode == UdpModeDraft::Multicast
                && multicast_ttl(&conn.udp_multicast_ttl).is_none()
            {
                sink(Some(Field::Ttl), &|| {
                    "Channel: multicast TTL must be 0–255".to_string()
                })?;
            }
        }
    }
    // What the core refuses, said once and in the core's words: the same
    // rules the CLI and Save apply (TI-4, TD-5). A box that does not read
    // yet was reported above, and the core checks the rest beside a value
    // it accepts in its place, so a port of 0 is refused even while the
    // address is half-typed.
    for problem in conn.readable_config().problems() {
        sink(problem.field().map(Field::from), &|| {
            format!("Channel: {problem}")
        })?;
    }
    ControlFlow::Continue(())
}

fn message_blockers(
    idx: usize,
    entry: &ScheduleDraft,
    analysis: &MessageDraftAnalysis,
    sink: &mut BlockerSink,
) -> ControlFlow<()> {
    let n = idx + 1;
    // Track whether this message reported a field-level blocker: the
    // analysis-level fallbacks below only apply to messages whose fields
    // all individually pass (same precedence the Vec-building code had).
    let mut any = false;
    let mut emit = |field: Field, blocker: &dyn Fn() -> String| -> ControlFlow<()> {
        any = true;
        sink(Some(field), blocker)
    };
    if entry.interval_ms.is_empty() {
        emit(Field::Interval(idx), &|| {
            format!("Message {n}: interval is empty")
        })?;
    } else if entry.interval_ms.parse::<u64>().is_err() {
        emit(Field::Interval(idx), &|| {
            format!("Message {n}: interval must be a whole number")
        })?;
    }
    match entry.payload_kind {
        PayloadKind::Hex if !hex_valid(&entry.hex_data) => {
            emit(Field::Hex(idx), &|| {
                format!("Message {n}: hex is empty or invalid")
            })?;
        }
        PayloadKind::Nmea => {
            if entry.nmea_talker.is_empty() {
                emit(Field::NmeaTalker(idx), &|| {
                    format!("Message {n}: NMEA talker is empty")
                })?;
            }
            if entry.nmea_sentence_type.is_empty() {
                emit(Field::NmeaSentence(idx), &|| {
                    format!("Message {n}: NMEA sentence type is empty")
                })?;
            }
        }
        // UTF-8 / UTF-16 / ASCII payloads accept any string at this layer.
        _ => {}
    }
    if !any {
        // A text payload's compile error is about its text, so it names the
        // text box (ADR-087); an NMEA sentence's spans several boxes.
        let text = matches!(
            entry.payload_kind,
            PayloadKind::Utf8 | PayloadKind::Ascii | PayloadKind::Utf16
        )
        .then_some(Field::Text(idx));
        match (&analysis.config, &analysis.validation_error) {
            (Some(_), Some(error)) => sink(text, &|| format!("Message {n}: {error}"))?,
            (Some(_), None) => {}
            (None, _) => sink(None, &|| {
                format!("Message {n}: configuration is incomplete or invalid")
            })?,
        }
    }
    ControlFlow::Continue(())
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn malformed_ascii_marker_is_an_exact_message_blocker() {
        let draft = ScheduleDraft {
            payload_kind: PayloadKind::Ascii,
            ascii_text: "active‹replacement".to_string(),
            ..ScheduleDraft::default()
        };

        let analysis = MessageDraftAnalysis::build(&draft);
        let mut blockers = Vec::new();
        let _ = message_blockers(0, &draft, &analysis, &mut |_, blocker| {
            blockers.push(blocker());
            ControlFlow::Continue(())
        });
        assert_eq!(blockers.len(), 1, "blockers: {blockers:?}");
        assert!(blockers[0].starts_with("Message 1:"));
        assert!(blockers[0].contains("complete ‹XX› byte marker"));
    }

    #[test]
    fn blocker_predicate_agrees_with_the_collected_list() {
        // The bool fast path (`any_start_blocker_analyzed`) and the
        // string-collecting path walk the same visitor; pin that they can't
        // drift apart across a few representative draft states.
        let valid_conn = || {
            let mut conn = ConnDraft::new(ConnKind::Udp);
            conn.udp_unicast.addr = "127.0.0.1".to_string();
            conn.udp_unicast.port = "9000".to_string();
            conn
        };
        let invalid_conn = || {
            let mut conn = ConnDraft::new(ConnKind::Udp);
            conn.udp_unicast.addr.clear(); // empty address
            conn
        };
        let msg = |interval: &str| ScheduleDraft {
            payload_kind: PayloadKind::Utf8,
            utf8_text: "hello".to_string(),
            interval_ms: interval.to_string(),
            ..ScheduleDraft::default()
        };
        for (conn, msgs) in [
            (valid_conn(), vec![msg("100")]),
            (valid_conn(), vec![msg("not-a-number")]),
            (invalid_conn(), vec![msg("100")]),
            (valid_conn(), vec![]),
            (valid_conn(), vec![msg("100"), msg("not-a-number")]),
        ] {
            let conn = &conn;
            let analyses: Vec<MessageAnalysisCache> = msgs
                .iter()
                .map(|d| {
                    let mut cache = MessageAnalysisCache::default();
                    cache.refresh(d);
                    cache
                })
                .collect();
            let listed = start_blockers_analyzed(conn, &msgs, &analyses);
            assert_eq!(
                any_start_blocker_analyzed(conn, &msgs, &analyses),
                !listed.is_empty(),
                "predicate disagrees with list {listed:?}"
            );
        }
    }

    #[test]
    fn serial_overload_is_advisory_and_does_not_disable_start() {
        let mut conn = ConnDraft::new(ConnKind::Serial);
        conn.serial_port = "COM1".to_owned();
        conn.baud_rate = 4_800;
        let message = ScheduleDraft {
            payload_kind: PayloadKind::Utf8,
            utf8_text: "X".repeat(10_000),
            interval_ms: "1".to_owned(),
            ..ScheduleDraft::default()
        };
        let mut analysis = MessageAnalysisCache::default();
        analysis.refresh(&message);

        assert!(start_blockers_analyzed(&conn, &[message], &[analysis]).is_empty());
    }

    // ── The serial editor on the shared lines ─────────────────────────────────

    fn channel_blocker_texts(conn: &ConnDraft) -> Vec<String> {
        let mut texts = Vec::new();
        let _ = channel_blockers(conn, &mut |_, blocker| {
            texts.push(blocker());
            ControlFlow::Continue(())
        });
        texts
    }

    /// TD-5: a destination port of 0 and a multicast group outside the
    /// multicast range passed Start and failed at the socket. They block
    /// Start now, in the core's words. IPv6 unicast does not (TI-6).
    #[test]
    fn start_blocks_what_the_core_refuses() {
        let mut conn = ConnDraft::new(ConnKind::Udp);
        conn.udp_mode = UdpModeDraft::Unicast;
        conn.udp_unicast.addr = "fe80::1".to_owned();
        conn.udp_unicast.port = "5000".to_owned();
        assert!(
            channel_blocker_texts(&conn).is_empty(),
            "IPv6 unicast is fine"
        );
        conn.udp_unicast.port = "0".to_owned();
        assert_eq!(
            channel_blocker_texts(&conn),
            ["Channel: the destination port is 0; choose port number from 1 to 65535"]
        );

        conn.udp_mode = UdpModeDraft::Multicast;
        conn.udp_multicast.addr = "192.168.1.5".to_owned();
        conn.udp_multicast.port = "5000".to_owned();
        assert_eq!(
            channel_blocker_texts(&conn),
            [
                "Channel: 192.168.1.5 is not a multicast group; groups run from \
              224.0.0.0 to 239.255.255.255"
            ]
        );
    }

    /// TD-5: the summary's `?` marks what blocks Start, port 0 and a group
    /// outside the multicast range included.
    #[test]
    fn the_summary_marks_what_the_core_refuses() {
        let mut conn = ConnDraft::new(ConnKind::Udp);
        conn.udp_mode = UdpModeDraft::Unicast;
        conn.udp_unicast.addr = "fe80::1".to_owned();
        conn.udp_unicast.port = "0".to_owned();
        assert_eq!(interface_summary(&conn), "UDP unicast [fe80::1]:?");
        conn.udp_mode = UdpModeDraft::Multicast;
        conn.udp_multicast.addr = "192.168.1.5".to_owned();
        conn.udp_multicast.port = "5000".to_owned();
        assert_eq!(interface_summary(&conn), "UDP multicast ?:5000");

        let mut serial = ConnDraft::new(ConnKind::Serial);
        serial.serial_port = "COM1".to_owned();
        serial.baud_rate = 0;
        assert!(interface_summary(&serial).starts_with("Serial: COM1 ?,"));
    }

    /// A spread of channel drafts: every kind and mode, with each box empty,
    /// half-typed, refused by the core, or good.
    fn generated_conns() -> Vec<ConnDraft> {
        let mut out = Vec::new();
        for port in ["", "COM1"] {
            for baud in [0, 9600] {
                let mut conn = ConnDraft::new(ConnKind::Serial);
                conn.serial_port = port.to_owned();
                conn.baud_rate = baud;
                out.push(conn);
            }
        }
        let addrs = ["", "192.168.1.", "192.168.1.5", "239.0.0.1", "fe80::1", "x"];
        let ports = ["", "0", "5000", "99999"];
        let locals = ["", "4000", "abc"];
        let ttls = ["", "1", "256"];
        for mode in [
            UdpModeDraft::Unicast,
            UdpModeDraft::Broadcast,
            UdpModeDraft::Multicast,
        ] {
            for addr in addrs {
                for port in ports {
                    for local in locals {
                        for ttl in ttls {
                            let mut conn = ConnDraft::new(ConnKind::Udp);
                            conn.udp_mode = mode;
                            let pair = match mode {
                                UdpModeDraft::Unicast => &mut conn.udp_unicast,
                                UdpModeDraft::Broadcast => &mut conn.udp_broadcast,
                                UdpModeDraft::Multicast => &mut conn.udp_multicast,
                            };
                            pair.addr = addr.to_owned();
                            pair.port = port.to_owned();
                            conn.local_port = local.to_owned();
                            conn.udp_multicast_ttl = ttl.to_owned();
                            out.push(conn);
                        }
                    }
                }
            }
        }
        out
    }

    /// ADR-087: every reason Start gives about the channel names the box it
    /// is about, and that box is outlined with the reason's words, so the
    /// outlines and the reasons cannot disagree. The summary's `?`s come from
    /// the same list.
    #[test]
    fn outlined_equals_refused() {
        for conn in generated_conns() {
            let reasons = channel_blocker_texts(&conn);
            let refused = channel_refusals(&conn);
            assert_eq!(
                refused.len(),
                reasons.len(),
                "every channel reason names a box: {reasons:?}"
            );
            for reason in &reasons {
                let words = reason.strip_prefix("Channel: ").expect("a channel reason");
                assert!(
                    refused
                        .iter()
                        .any(|(_, why)| why.to_lowercase() == words.to_lowercase()),
                    "{reason:?} is some box's hover"
                );
            }
            let summary = interface_summary(&conn);
            let shown = [
                Field::SerialPort,
                Field::BaudRate,
                Field::Address,
                Field::Port,
            ]
            .into_iter()
            .filter(|field| refused.get(*field).is_some())
            .count()
                + usize::from(
                    !conn.local_port.is_empty() && refused.get(Field::LocalPort).is_some(),
                );
            assert_eq!(
                summary.matches('?').count(),
                shown,
                "the summary {summary:?} marks each refused box it shows"
            );
        }
    }

    /// The 2026-11-30 case: a destination left half-typed, never submitted,
    /// is refused, so its box is outlined.
    #[test]
    fn a_half_typed_destination_is_refused() {
        let mut conn = ConnDraft::new(ConnKind::Udp);
        conn.udp_mode = UdpModeDraft::Unicast;
        conn.udp_unicast.addr = "192.168.1.".to_owned();
        conn.udp_unicast.port = "5000".to_owned();
        let refused = channel_refusals(&conn);
        assert_eq!(
            refused.get(Field::Address).as_deref(),
            Some("Destination address must be an IPv4 or IPv6 address")
        );
        assert_eq!(refused.get(Field::Port), None);

        // The core checks the boxes that do read beside it.
        conn.udp_unicast.port = "0".to_owned();
        let refused = channel_refusals(&conn);
        assert!(refused.get(Field::Address).is_some());
        assert_eq!(
            refused.get(Field::Port).as_deref(),
            Some("The destination port is 0; choose port number from 1 to 65535")
        );
    }

    /// A message's own boxes are outlined with the words Start gives for
    /// them, and a text that does not compile outlines the text box.
    #[test]
    fn a_message_box_is_refused_with_the_reasons_words() {
        let entry = ScheduleDraft {
            payload_kind: PayloadKind::Nmea,
            interval_ms: String::new(),
            nmea_talker: String::new(),
            nmea_sentence_type: "GGA".to_owned(),
            ..ScheduleDraft::default()
        };
        let analysis = MessageDraftAnalysis::build(&entry);
        let refused = message_refusals(2, &entry, &analysis);
        assert_eq!(
            refused.get(Field::Interval(2)).as_deref(),
            Some("Interval is empty")
        );
        assert_eq!(
            refused.get(Field::NmeaTalker(2)).as_deref(),
            Some("NMEA talker is empty")
        );
        assert_eq!(refused.get(Field::NmeaSentence(2)), None);
        assert_eq!(refused.len(), 2);

        let marker = ScheduleDraft {
            payload_kind: PayloadKind::Ascii,
            ascii_text: "active‹replacement".to_owned(),
            ..ScheduleDraft::default()
        };
        let analysis = MessageDraftAnalysis::build(&marker);
        let refused = message_refusals(0, &marker, &analysis);
        assert_eq!(refused.len(), 1);
        assert!(
            refused.get(Field::Text(0)).is_some(),
            "{:?}",
            refused.iter().collect::<Vec<_>>()
        );
    }

    /// A channel that can start outlines nothing.
    #[test]
    fn a_valid_channel_outlines_nothing() {
        let mut conn = ConnDraft::new(ConnKind::Udp);
        conn.udp_unicast.addr = "127.0.0.1".to_owned();
        conn.udp_unicast.port = "9000".to_owned();
        assert_eq!(channel_refusals(&conn).len(), 0);
        let entry = ScheduleDraft {
            payload_kind: PayloadKind::Utf8,
            utf8_text: "hello".to_owned(),
            interval_ms: "100".to_owned(),
            ..ScheduleDraft::default()
        };
        let analysis = MessageDraftAnalysis::build(&entry);
        assert_eq!(message_refusals(0, &entry, &analysis).len(), 0);
    }

    /// The shared baud box applies only a positive rate, so a rate of zero can
    /// come only from a saved profile, and it still blocks Start.
    #[test]
    fn a_zero_baud_rate_blocks_start() {
        let mut conn = ConnDraft::new(ConnKind::Serial);
        conn.serial_port = "COM1".to_owned();
        assert!(channel_blocker_texts(&conn).is_empty());
        conn.baud_rate = 0;
        assert_eq!(
            channel_blocker_texts(&conn),
            ["Channel: the baud rate is 0"]
        );
    }
}
