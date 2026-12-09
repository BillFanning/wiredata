//! The channel detail / message-view panel (`show_detail`), split out of `mod.rs`.
//! The decision logic it dispatches (Apply & Start/Restart sequencing, lifecycle
//! actions) lives — and is unit-tested — in [`super::widgets`]. The densest sub-panel,
//! the stream viewer, lives in [`stream_view`].

mod diagnostics;
pub(super) mod stream_view;

use crate::core::{ChannelId, RecordingState};
use crate::diagnostics::DiagnosticSeverity;
use crate::runtime::ListenerRunSummary;
use crate::transport::serial::open_error_prefix;

use super::bridge::{self, UiCommand};
use super::state::{ChannelStatus, ReconnectPrompt};
use super::widgets::{
    config_needs_restart, edit_display_recording, edit_interface, edit_match_rules,
    edit_raw_recording, human_bytes, paint_glyph, recording_facts, recording_glyph_size,
    recording_indicator, refusals, rename_problem, rts_by_flow, start_button, status_color,
    status_glyph, status_words, stop_enabled, Field, LineClick, LivePort, Refresh, Refusals,
};
use super::ListenerApp;
use crate::config::{ChannelConfig, ConfigField};

/// What an edit draft's boxes would have refused, beside the draft and the
/// other channels' names it was checked with (ADR-103).
pub(super) struct RefusalCache {
    id: ChannelId,
    config: ChannelConfig,
    others: Vec<String>,
    refusals: std::rc::Rc<Refusals>,
}
use wiredata_ui::fonts::bold;
use wiredata_ui::format::{compact_duration, human_byte_rate};
use wiredata_ui::hover::{Hover, ShowHover};
use wiredata_ui::palette::active as palette;

/// The hover of the line under a channel's name that gives its interface.
const INTERFACE_LINE_HOVER: Hover = Hover::new(
    "This channel's interface, as it was last applied.\n\n\
     For UDP: the mode, then the local address the channel listens on and its port. \
     0.0.0.0 listens on every network adapter, so other computers can reach it; \
     127.0.0.1 is this computer only; any other address is the one adapter that has \
     it. Configure interface names the adapter each address belongs to.\n\n\
     For serial: the port, then the baud rate, data bits, parity and stop bits, as in \
     9600,8,N,1, and the flow control.\n\n\
     A change in Configure interface shows here once Start channel or Apply & \n     Restart applies it.",
);

/// Uniform size for the lifecycle / recording control buttons. Text wider than the
/// min grows the button (so "Apply & Restart" doesn't clip).
const CONTROL_BUTTON_SIZE: egui::Vec2 = egui::vec2(96.0, 32.0);

const THROUGHPUT_TOOLTIP: Hover = Hover::new(
    "How many bytes this channel has received since it started, and how fast they \
     are arriving now.\n\n\
     Received counts every byte Listener took from the input since Start. It stays \
     on screen after Stop and goes back to zero when the channel starts again.\n\n\
     Throughput is an average over the last five seconds: the bytes that arrived \
     in the current second and the four seconds before it, divided by the time \
     they cover, so a steady stream reads the same at any moment. During the \
     first five seconds after Start it is the average since Start, and the \
     first second counts as a whole second. After Stop it is zero, while \
     Received stays.\n\n\
     Throughput is the rate at which Listener received bytes. It is not the speed \
     of the line, how busy the link is, or how full the device's own buffer is.",
);
const FINAL_SNAPSHOT_TOOLTIP: Hover = Hover::new(
    "The figures from this channel's last run, from Start until it stopped or \
     failed.\n\n\
     Normally these are the channel's final figures, taken as the run ended.\n\n\
     If the line inside says \u{201C}final snapshot incomplete\u{201D}, the final \
     figures could not all be collected, because part of the channel stopped \
     unexpectedly or did not finish shutting down in time. The byte count, the \
     chunk count, and the timing, queue and transport figures may then be missing \
     or shown as zero. A zero there does not mean that zero was measured.",
);

/// Which recording tap a shared control targets (ADR-013): the byte-exact Raw
/// `.raw` or the rendered Display `.disp`. The two blocks are deliberately
/// symmetric — one enum keeps the header button and the live-persist fold a
/// single implementation each.
#[derive(Clone, Copy)]
enum RecTap {
    Raw,
    Display,
}

fn show_last_run_summary(ui: &mut egui::Ui, summary: &ListenerRunSummary) {
    let heading = format!(
        "Last completed run · {} · {} · {} chunks",
        compact_duration(summary.elapsed),
        human_bytes(summary.total_bytes),
        summary.chunk_shape.chunk_count(),
    );
    let summary_view = egui::CollapsingHeader::new(heading)
        .id_salt("listener_last_completed_run")
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.button("Copy summary").clicked() {
                    ui.ctx().copy_text(summary.to_report_text());
                }
                ui.weak(format!(
                    "Listener {} · {} · {}, {}",
                    env!("CARGO_PKG_VERSION"),
                    if cfg!(debug_assertions) {
                        "debug"
                    } else {
                        "release"
                    },
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                ));
            });
            ui.weak(format!(
                "Started {} · finished {}",
                summary.started_local(),
                summary.finished_local()
            ));
            ui.weak(format!(
                "Ingest queue peak {} of {} · {} warnings · {} errors{}",
                summary.ingest_queue.peak,
                summary.ingest_queue.capacity,
                summary.diagnostics_warnings,
                summary.diagnostics_errors,
                if summary.final_snapshot_complete {
                    ""
                } else {
                    " · final snapshot incomplete"
                }
            ));
            if !summary.finalization_complete {
                ui.weak("The end of the recordings may be missing, because the channel did not finish closing them in time.");
            }
        });
    summary_view
        .header_response
        .on_hover(&FINAL_SNAPSHOT_TOOLTIP);
}

impl ListenerApp {
    pub(super) fn show_detail(&mut self, ui: &mut egui::Ui) {
        let Some(id) = self.selected else {
            ui.label("No channel selected. Use “+ Add” by the channel list.");
            return;
        };
        self.sync_edit_draft(id);
        let Some((details, status, bytes_total, bps, last_error, recording, serial)) =
            self.state.channel(id).map(|v| {
                (
                    v.details.clone(),
                    v.status,
                    v.bytes_total,
                    v.bytes_per_sec,
                    v.last_error.clone(),
                    v.recording,
                    match &v.config.interface {
                        crate::config::InterfaceConfig::Serial(serial) => {
                            Some((serial.port.clone(), serial.data_bits))
                        }
                        _ => None,
                    },
                )
            })
        else {
            ui.label("That channel is no longer present.");
            return;
        };

        // Does the edit draft differ from the committed config in a way that needs a
        // restart? Drives the Start button's "Apply & Restart" label. Live-applied
        // fields (name, raw recording, view settings, scroll buffer) are excluded — see
        // `config_needs_restart` — so editing them doesn't flip the lifecycle button.
        let config_changed = match (&self.edit_draft, self.state.channel(id)) {
            (Some((eid, draft)), Some(view)) if *eid == id => {
                config_needs_restart(draft, &view.config)
            }
            _ => false,
        };
        // Channel block (name, status, stats, lifecycle) on the LEFT, recording block on
        // the RIGHT, as two columns — but the whole columns area is capped to a FIXED
        // width (`set_max_width`), so each column has a constant width and the recording
        // block's left edge stays put when the window's right edge is resized (with a
        // free 50/50 `columns` the right column widened with the pane, dragging the block
        // sideways). The cap is scoped to just the columns; the View config + stream view
        // render after on the full-width `ui` — `columns` is the only side-by-side layout
        // that has reliably kept the stream view (horizontal_top variants collapsed it).
        const CONTROLS_WIDTH: f32 = 670.0;
        ui.scope(|ui| {
            ui.set_max_width(CONTROLS_WIDTH);
            ui.columns(2, |cols| {
                self.show_channel_controls(
                    &mut cols[0],
                    id,
                    status,
                    config_changed,
                    &details,
                    bytes_total,
                    bps,
                );
                self.show_recording_block(&mut cols[1], id, status, recording);
            });
        });
        // Only the UI knows what is currently enumerated, so only the UI can say
        // whether the port the OS called absent is still in the list.
        //
        // Keyed on Faulted as well as `last_error`: a failed *start* takes the
        // channel to Faulted and leaves its reason to the runtime's diagnostics
        // headline rather than setting `last_error`, so gating on the error
        // alone hid this hint in exactly the case it was written for.
        // Nor is it said from a list not yet read, or being read again: until
        // the read ends the list may still show a port that has gone.
        let data_bits = serial
            .as_ref()
            .and_then(|(_, bits)| {
                wiredata_ui::format::data_bits_hint(super::linemon_window::data_bits_number(*bits))
            })
            .filter(|_| status == ChannelStatus::Faulted || last_error.is_some());
        let port = serial.map(|(port, _)| port).filter(|p| !p.is_empty());
        // A port can vanish and come back while Listener runs; the list is
        // otherwise only as fresh as the last read, and would say an unplugged
        // port is there, or a returned one is not found.
        let problem = port.is_some() && (status == ChannelStatus::Faulted || last_error.is_some());
        if port_problem_changed(&mut self.port_problem_seen, id, problem) {
            self.refresh_serial_ports();
        }
        let fresh_ports = self
            .serial_ports
            .as_deref()
            .filter(|_| !self.port_list.is_reading());
        let hint = port
            .as_deref()
            .filter(|_| status == ChannelStatus::Faulted || last_error.is_some())
            .zip(fresh_ports)
            .map(|(port, ports)| {
                wiredata_ui::format::serial_port_hint(port, ports.iter().any(|p| p == port))
            });
        // A port that refuses 5 or 6 data bits says only that a parameter is
        // wrong, so the paragraph says which one it probably is.
        let hint = match (hint, data_bits) {
            (Some(port), Some(bits)) => Some(format!("{port} {bits}")),
            (port, bits) => port.or_else(|| bits.map(str::to_owned)),
        };
        // A refused bind seldom says what holds the port, so say what may.
        let udp = self
            .state
            .channel(id)
            .is_some_and(|v| matches!(v.config.interface, crate::config::InterfaceConfig::Udp(_)));
        let hint = hint.or_else(|| udp_bind_hint(udp, last_error.as_deref()).map(str::to_owned));
        // The error and its hints are one problem, so one paragraph in one colour.
        let text = match (&last_error, hint) {
            (Some(err), hint) => Some(format!(
                "⚠ {}{}",
                problem_text(err, port.as_deref()),
                hint.map(|h| format!(" {h}")).unwrap_or_default()
            )),
            (None, Some(hint)) => Some(format!("⚠ {hint}")),
            (None, None) => None,
        };
        if let Some(text) = text {
            wiredata_ui::diagnostics::attention_label(
                ui,
                &text,
                wiredata_ui::diagnostics::SignalTone::Fault,
            );
        }
        // Configure sits right under Start and Stop (and the start error, which
        // says why the button above failed), as in talker, so what a Start
        // applies is beside the button that applies it.
        //
        // Configure: edit the full interface config on a working copy, then commit
        // with one click — "Apply & Restart" installs it and brings the channel up
        // (no separate Apply-then-Start step).
        let ports = self.serial_ports.clone();
        let addresses = self.state.local_addresses().clone();
        // Force the section open for one frame when focus moved to a needy channel
        // (task 1); `None` afterwards so the user can still collapse it.
        let force_open = self.force_config_open.then_some(true);
        let mut refresh = None;
        let mut click = None;
        // The serial control lines (§161) are live, not part of the draft: the
        // running port's last reading, and whether the flow control it was
        // opened with sets RTS. They are kept only while the port runs.
        let (lines, by_flow) = self.state.channel(id).map_or((None, None), |v| {
            (v.control_lines, rts_by_flow(&v.config.interface))
        });
        // Each box is outlined while its value would be refused (ADR-103).
        let refused = self.draft_refusals(id);
        // Configure is edit-only: there's no Apply button here. Edits commit via the
        // Start / Apply & Restart button at the top, which applies the pending draft.
        if let Some((_, config)) = &mut self.edit_draft {
            // "Configure interface" — the shared section title in both apps
            // (talker's interface editor uses the same words).
            egui::CollapsingHeader::new("Configure interface")
                // A STABLE id (not per-channel) so switching channels doesn't create a
                // "new" header each time — that re-triggered a focus/animation highlight
                // that flashed a rectangle around the label on every channel switch. The
                // open/closed state is now shared across channels (consistent), with a
                // one-frame force-open when a needy channel needs attention.
                .id_salt("configure")
                .open(force_open)
                .default_open(true)
                .show(ui, |ui| {
                    (refresh, click) = ui
                        .push_id("edit_iface", |ui| {
                            edit_interface(
                                ui,
                                id,
                                config,
                                ports.as_deref(),
                                &addresses,
                                LivePort {
                                    lines,
                                    rts_by_flow: by_flow,
                                },
                                &refused,
                            )
                        })
                        .inner;
                    // The reconnect choice inside applies live (§9.1); see
                    // `persist_reconnect` below.
                    // Display (.disp) recording lives in the recording block on the
                    // right, under Record Raw Data (ADR-013).
                });
            // Match rules (§50.2) edit the same draft and commit with the same
            // Apply & Restart, so they sit under the interface rather than under
            // Configure display, whose settings apply at once. The header counts
            // the rules, so a collapsed section still says the channel has some.
            let rules = config.match_rules.len();
            let title = if rules == 0 {
                "Configure triggers and actions".to_owned()
            } else {
                format!("Configure triggers and actions ({rules})")
            };
            egui::CollapsingHeader::new(title)
                // A stable id, as for Configure interface, so the count in the
                // title does not make it a new header.
                .id_salt("configure_rules")
                .default_open(false)
                .show(ui, |ui| {
                    ui.push_id("edit_rules", |ui| edit_match_rules(ui, config, &refused));
                });
        }
        self.force_config_open = false;
        // An edit this frame changes what is refused: draw again, so the
        // outlines follow without waiting for the next input.
        if self.refusals_are_stale() {
            ui.ctx().request_repaint();
        }
        self.persist_reconnect(id);
        match refresh {
            Some(Refresh::SerialPorts) => self.refresh_serial_ports(),
            Some(Refresh::LocalAddresses) => self.refresh_local_addresses(),
            None => {}
        }

        match click {
            Some(LineClick::Rts(on)) => self.send(UiCommand::SetRts(id, on)),
            Some(LineClick::Dtr(on)) => self.send(UiCommand::SetDtr(id, on)),
            None => {}
        }

        if let Some(view) = self.state.channel(id) {
            ui.add_space(6.0);
            diagnostics::show_receive_diagnostics_card(ui, id, status, view);
        }
        if let Some(summary) = self
            .state
            .channel(id)
            .and_then(|view| view.snapshot.as_ref())
            .and_then(|snapshot| snapshot.last_run_summary.as_ref())
        {
            ui.add_space(4.0);
            show_last_run_summary(ui, summary);
        }

        ui.separator();
        self.show_diagnostics(ui, id);
        ui.separator();
        self.show_stream_view(ui, id);
    }

    /// What the edit draft for channel `id` would have refused, checked again
    /// only when the draft or another channel's name has changed.
    fn draft_refusals(&mut self, id: ChannelId) -> std::rc::Rc<Refusals> {
        let Some((eid, config)) = &self.edit_draft else {
            return std::rc::Rc::default();
        };
        if *eid != id {
            return std::rc::Rc::default();
        }
        let others: Vec<String> = self
            .state
            .channels()
            .filter(|v| v.id != id)
            .map(|v| v.name.as_str().to_owned())
            .collect();
        let fresh = self.refusal_cache.as_ref().is_some_and(|cache| {
            cache.id == id && cache.config == *config && cache.others == others
        });
        if !fresh {
            let refusals = refusals(config, others.iter().map(String::as_str));
            self.refusal_cache = Some(RefusalCache {
                id,
                config: config.clone(),
                others,
                refusals: std::rc::Rc::new(refusals),
            });
        }
        self.refusal_cache
            .as_ref()
            .map(|cache| cache.refusals.clone())
            .unwrap_or_default()
    }

    /// Whether the edit draft has changed since its refusals were checked.
    fn refusals_are_stale(&self) -> bool {
        match (&self.edit_draft, &self.refusal_cache) {
            (Some((id, config)), Some(cache)) => cache.id != *id || cache.config != *config,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }

    /// Diagnostics for the selected channel (snapshot-driven): a color-coded
    /// headline that opens a filterable, ms-timestamped log. Split out of
    /// `show_detail`. (Match-rule activity surfaces through its effects — inline
    /// Mark timestamps, recording state, the diagnostics entries Notify and
    /// boundary-split recoveries write — not a firing list of its own.)
    fn show_diagnostics(&mut self, ui: &mut egui::Ui, id: ChannelId) {
        // Diagnostics — only meaningful once there's a snapshot. Pull the
        // data into owned locals so the filter checkboxes can mutate `self` without a
        // live `self.state` borrow.
        struct DiagView {
            headline_level: &'static str,
            headline: String,
            /// The headline's tone, or `None` before the first diagnostic.
            headline_tone: Option<wiredata_ui::diagnostics::SignalTone>,
            counts: (usize, usize, usize),
            /// The full diagnostics log, chronological (oldest → newest) — the
            /// per-snapshot cache from the view-model (an O(1) `Rc` clone per
            /// frame; the flatten+sort happens once per poll, not per repaint).
            entries: std::rc::Rc<Vec<crate::diagnostics::Diagnostic>>,
        }
        let view = self.state.channel(id);
        // The diagnostics log comes *only* from the snapshot — the GUI never synthesizes
        // entries. The runtime is the single writer: live diagnostics arrive via the 5 Hz
        // poll; stop-time notes via the final snapshot taken at stop; and a start/bind
        // fault (which never ran a pipeline) is retained by the runtime and served via a
        // minimal snapshot for the faulted channel. The snapshot is kept across stop/start
        // so a previous run's messages persist.
        let (entries, counts) = match view {
            Some(v) => {
                let counts = v
                    .snapshot
                    .as_ref()
                    .map(|s| {
                        let d = &s.diagnostics;
                        (d.events.len(), d.warnings.len(), d.errors.len())
                    })
                    .unwrap_or((0, 0, 0));
                (v.sorted_diagnostics.clone(), counts)
            }
            None => (std::rc::Rc::new(Vec::new()), (0, 0, 0)),
        };
        // Always shown — an empty log renders a neutral "no diagnostics yet"
        // headline so the section doesn't pop into existence on the first entry.
        // The headline is the latest entry, so the newest diagnostic leads — a fresh
        // INFO supersedes an older ERROR, and a just-recorded fault (newest) leads.
        let (headline_level, headline, headline_tone) = match entries.last() {
            Some(d) => {
                use wiredata_ui::diagnostics::SignalTone;
                let (level, tone) = match d.severity {
                    // The headline already prints its level, so INFO is the
                    // baseline the other two are read against: unmarked.
                    DiagnosticSeverity::Event => ("INFO", SignalTone::Neutral),
                    DiagnosticSeverity::Warning => ("WARN", SignalTone::Warning),
                    DiagnosticSeverity::Error => ("ERROR", SignalTone::Fault),
                };
                (level, d.message.clone(), Some(tone))
            }
            None => ("", "no diagnostics yet".to_string(), None),
        };
        let dv = DiagView {
            headline_level,
            headline,
            headline_tone,
            counts,
            entries,
        };
        {
            // The diagnostics header is a single line: "Diagnostics (counts)  LEVEL phrase"
            // — the live headline (chronologically latest diagnostic) sits to the right of
            // the title and score, shortened to a clean phrase (headline_phrase) and
            // truncated by egui if it still overflows the row. Single-line and a fixed
            // height, so the collapsing header's layout stays stable across egui's two
            // passes (a wrapping/variable-height header caused a repaint spin). The full
            // untruncated text is in the expanded log below.
            let headline = if dv.headline_level.is_empty() {
                headline_phrase(&dv.headline)
            } else {
                format!("{}  {}", dv.headline_level, headline_phrase(&dv.headline))
            };
            let headline_tone = dv.headline_tone;
            let diag_id = ui.make_persistent_id(("diagnostics", id));
            egui::collapsing_header::CollapsingState::load_with_default_open(
                ui.ctx(),
                diag_id,
                false,
            )
            .show_header(ui, |ui| {
                let (e, w, x) = dv.counts;
                ui.label("Diagnostics");
                ui.label(egui::RichText::new(format!("({e} info · {w} warn · {x} err)")).weak());
                // The level's colour is on the ⚠, not the words (ADR-092).
                let headline: egui::WidgetText = match headline_tone {
                    Some(tone) => {
                        wiredata_ui::diagnostics::attention_text(ui, &headline, tone, None).into()
                    }
                    None => egui::RichText::new(headline).weak().into(),
                };
                ui.add(egui::Label::new(headline).truncate());
            })
            .body(|ui| {
                ui.horizontal(|ui| {
                    let (e, w, x) = dv.counts;
                    ui.label("Show");
                    ui.checkbox(&mut self.show_info, format!("Info ({e})"));
                    ui.checkbox(&mut self.show_warn, format!("Warn ({w})"));
                    ui.checkbox(&mut self.show_error, format!("Error ({x})"));
                });
                egui::ScrollArea::vertical()
                    .id_salt("diag_log")
                    .max_height(200.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // Inside the scroll area (fixed height, auto_shrink off), the
                        // available width is the stable wrap target — don't derive it from
                        // `clip_rect`/`cursor`, which vary between egui's two layout passes
                        // and were destabilizing the layout.
                        let log_w = ui.available_width();
                        ui.set_max_width(log_w);
                        let mut shown = 0usize;
                        let zone = jiff::tz::TimeZone::system();
                        for d in dv.entries.iter().rev() {
                            // A warning or an error leads with a ⚠ in its
                            // colour; the words are in the text colour (ADR-092).
                            let (enabled, mark, color, level) = match d.severity {
                                DiagnosticSeverity::Event => (
                                    self.show_info,
                                    None,
                                    ui.visuals().weak_text_color(),
                                    "INFO ",
                                ),
                                DiagnosticSeverity::Warning => (
                                    self.show_warn,
                                    Some(palette(ui).warning),
                                    ui.visuals().text_color(),
                                    "WARN ",
                                ),
                                DiagnosticSeverity::Error => (
                                    self.show_error,
                                    Some(palette(ui).fault),
                                    ui.visuals().text_color(),
                                    "ERROR",
                                ),
                            };
                            if !enabled {
                                continue;
                            }
                            // Local time of day; milliseconds are cut, never rounded.
                            let dt =
                                zone.to_datetime(crate::core::timing::to_timestamp(d.timestamp));
                            let msg = &d.message;
                            shown += 1;
                            // Wrap long entries so the full message stays readable
                            // (a plain colored_label was clipped at the pane edge).
                            let font = egui::TextStyle::Body.resolve(ui.style());
                            let format = |color| egui::text::TextFormat {
                                font_id: font.clone(),
                                color,
                                ..egui::text::TextFormat::default()
                            };
                            let mut job = egui::text::LayoutJob::default();
                            if let Some(mark) = mark {
                                job.append("\u{26A0} ", 0.0, format(mark));
                            }
                            job.append(
                                &format!(
                                    "{:02}:{:02}:{:02}.{:03}  {level}  {msg}",
                                    dt.hour(),
                                    dt.minute(),
                                    dt.second(),
                                    dt.subsec_nanosecond() / 1_000_000
                                ),
                                0.0,
                                format(color),
                            );
                            ui.add(egui::Label::new(job).wrap());
                        }
                        if shown == 0 {
                            ui.label(egui::RichText::new("no diagnostics match the filter").weak());
                        }
                    });
            });
        }
    }

    /// The left channel/control column: status, live rename, byte stats, and
    /// the [Start / Apply & Restart / Retry] [Stop] lifecycle row. Both
    /// buttons are always present; Stop is disabled unless stoppable; the
    /// Start side's label/enabled state comes from the pure `start_button`
    /// decision.
    #[allow(clippy::too_many_arguments)]
    fn show_channel_controls(
        &mut self,
        ui: &mut egui::Ui,
        id: ChannelId,
        status: ChannelStatus,
        config_changed: bool,
        details: &str,
        bytes_total: u64,
        bps: f64,
    ) {
        // Name row: status glyph + name, editable only while stopped (§6).
        ui.horizontal(|ui| {
            // Painted into a fixed cell so the glyph never drives the row height.
            let (glyph, scale) = status_glyph(status);
            paint_glyph(ui, glyph, scale, status_color(status, palette(ui)));
            const NAME_HINT: Hover = Hover::new(
                "The name this channel is listed under.\n\n\
                 It must differ from every other channel's name; capital and small \
                 letters count as the same.\n\n\
                 When file rotation is on, the name is also the start of each \
                 recording file's name (<channel>_<time period>). It must then be \
                 safe to use in a file name: at most 64 characters, none of the \
                 characters named in the warning that appears, no space or dot at \
                 the end, and not a device name such as CON.",
            );
            const NAME_LOCKED: Hover = Hover::new(
                "Stop this channel to rename it.\n\n\
                 Its recordings, their lock and its log lines carry the name it \
                 started under.",
            );
            ui.label(bold("Name")).on_hover(&NAME_HINT);
            let renamable = self.state.channel(id).is_some_and(|v| v.renamable());
            let mut renamed = None;
            let refused = self.draft_refusals(id);
            let name_refused = refused.get(Field::Config(ConfigField::Name));
            if let Some((_, config)) = &mut self.edit_draft {
                let mut name = config.name.as_str().to_string();
                let response = wiredata_ui::field::red_bordered(
                    ui,
                    name_refused.is_some(),
                    name_refused.as_deref().unwrap_or_default(),
                    |ui| {
                        ui.add_enabled(
                            renamable,
                            egui::TextEdit::singleline(&mut name).desired_width(180.0),
                        )
                    },
                );
                let response = if renamable {
                    response.on_hover(&NAME_HINT)
                } else {
                    response.on_disabled_hover_ui(|ui| {
                        ui.set_max_width(ui.spacing().tooltip_width);
                        ui.label(NAME_LOCKED.layout(ui.style()));
                    })
                };
                if response.changed() {
                    config.name = crate::core::ChannelName::new(name.clone());
                    renamed = Some(name);
                }
            }
            if let Some(name) = renamed {
                // Commit only a name validation would accept (§6, §59, §71); one it
                // would refuse is kept in the draft (so the user can keep editing
                // toward a usable name) but not sent to the runtime, and an inline
                // warning shows why. This channel itself is excluded (`v.id != id`),
                // so re-typing its own current name is fine.
                let filename = self
                    .edit_draft
                    .as_ref()
                    .is_some_and(|(_, config)| crate::config::name_must_be_filesystem_safe(config));
                self.name_problem = rename_problem(
                    &name,
                    self.state
                        .channels()
                        .filter(|v| v.id != id)
                        .map(|v| v.name.as_str()),
                    filename,
                );
                if self.name_problem.is_none() {
                    // Tell the runtime AND fold locally — the echoed ChannelRenamed is
                    // advisory/lossy (§99), so the optimistic local apply keeps the list
                    // row and re-seeded draft authoritative (#5).
                    self.send(UiCommand::Rename(
                        id,
                        crate::core::ChannelName::new(name.clone()),
                    ));
                    self.state.apply(bridge::UiUpdate::ChannelRenamed(id, name));
                }
            }
        });
        // On its own line and wrapped: in the Name row it ran past this column
        // into the recording block beside it.
        if let Some(problem) = self.name_problem {
            wiredata_ui::diagnostics::attention_label(
                ui,
                problem,
                wiredata_ui::diagnostics::SignalTone::Warning,
            );
        }
        let reconnect = self.state.channel(id).and_then(|v| v.reconnect);
        // The status on one line and the interface's settings on the next, so a
        // long status such as a reconnect's countdown never pushes the settings
        // around. The settings wrap, should a long address or port name need it.
        ui.label(status_words(status, reconnect));
        ui.add(egui::Label::new(egui::RichText::new(details).weak()).wrap())
            .on_hover(&INTERFACE_LINE_HOVER);
        // Byte-based liveness (§18): total received + rolling throughput.
        ui.label(format!(
            "Received: {}    Throughput: {}",
            human_bytes(bytes_total),
            human_byte_rate(bps)
        ))
        .on_hover(&THROUGHPUT_TOOLTIP);
        ui.add_space(12.0); // a blank line between the readouts and the buttons
        let size = CONTROL_BUTTON_SIZE;
        ui.horizontal(|ui| {
            let (start_label, start_enabled) = start_button(status, config_changed);
            if ui
                .add_enabled(start_enabled, egui::Button::new(start_label).min_size(size))
                .clicked()
            {
                // Start / Apply & Restart / Retry are all the same action: commit the
                // edited config and bring the channel up. `try_start` sends one
                // CommitAndStart; the runtime handles the Running-restart and the
                // Faulted→Stopped→Starting recovery (§8.5) — no per-state client steps.
                self.try_start(id);
            }
            if ui
                .add_enabled(
                    stop_enabled(status),
                    egui::Button::new("Stop channel").min_size(size),
                )
                .clicked()
            {
                self.send(UiCommand::Stop(id));
            }
        });
    }

    /// Recording block (right column): the **Raw** section (header row with live
    /// state glyph + Start/Stop button, over a collapsible setup) and, right under
    /// it, the **Display** section in the same shape (ADR-013 — two independent
    /// recordings, same options). The Raw live toggle reads the settings from the
    /// editor at click time (ADR-012); both taps' setup edits apply live
    /// (`persist_recording`), never via Apply & Restart.
    ///
    /// Kept in small pieces (the header rows, `record_button`,
    /// `recording_setup_section`) because this block is still evolving — add new
    /// recording controls as their own helpers rather than growing this method.
    fn show_recording_block(
        &mut self,
        ui: &mut egui::Ui,
        id: ChannelId,
        status: ChannelStatus,
        recording: Option<RecordingState>,
    ) {
        // Raw header row: title + live state indicator + the Start/Stop recording
        // button on the same line (no expander — the setup follows below).
        ui.horizontal(|ui| {
            ui.label("Record Raw Data");
            // Status glyph (same symbol set/colors as channel status). The common
            // words ("recording"/"off"/"faulted") are dropped to keep the row
            // compact — the glyph ■/●/⚠ carries them — but a gap says what it is
            // waiting for.
            let (glyph, color, text) = recording_indicator(recording, palette(ui));
            paint_glyph(ui, glyph, recording_glyph_size(glyph), color);
            if matches!(recording, Some(RecordingState::Gap(_))) {
                ui.label(egui::RichText::new(text).weak());
            }
            self.record_button(ui, id, status, recording, RecTap::Raw);
        });
        let raw_status = self
            .state
            .channel(id)
            .and_then(|v| v.raw_recording_status.clone());
        show_recording_facts(ui, raw_status.as_ref());
        if self.edit_draft.as_ref().map(|(eid, _)| *eid) != Some(id) {
            ui.label(egui::RichText::new("(select the channel to edit)").weak());
            return;
        }
        if let Some((_, config)) = &mut self.edit_draft {
            let summary = {
                let rec = &config.raw_recording;
                record_summary(&rec.destination, rec.file_rotation, rec.overwrite_policy)
            };
            recording_setup_section(ui, ("raw_rec_setup", id), &summary, |ui| {
                edit_raw_recording(ui, config)
            });
        }
        self.persist_recording(id, RecTap::Raw);

        // Display recording (§54): the sibling tap, same options, same layout, same
        // live toggle (ADR-012/-013) — begin/stop mid-run from click-time settings.
        ui.separator();
        let display_recording = self.state.channel(id).and_then(|v| v.display_recording);
        ui.horizontal(|ui| {
            ui.label("Record Display");
            let (glyph, color, text) = recording_indicator(display_recording, palette(ui));
            paint_glyph(ui, glyph, recording_glyph_size(glyph), color);
            if matches!(display_recording, Some(RecordingState::Gap(_))) {
                ui.label(egui::RichText::new(text).weak());
            }
            self.record_button(ui, id, status, display_recording, RecTap::Display);
        });
        let display_status = self
            .state
            .channel(id)
            .and_then(|v| v.display_recording_status.clone());
        show_recording_facts(ui, display_status.as_ref());
        if let Some((_, config)) = &mut self.edit_draft {
            let summary = {
                let rec = &config.display_recording;
                record_summary(&rec.destination, rec.file_rotation, rec.overwrite_policy)
            };
            recording_setup_section(ui, ("disp_rec_setup", id), &summary, |ui| {
                edit_display_recording(ui, config)
            });
        }
        self.persist_recording(id, RecTap::Display);
        self.show_reconnect_choice(ui, id);
    }

    /// The one-time reconnect choice for a recording Channel with reconnect off
    /// (ADR-045): pre-selected to on, confirmed by the user either way. The
    /// warning glyph and the words carry it, not colour.
    fn show_reconnect_choice(&mut self, ui: &mut egui::Ui, id: ChannelId) {
        let Some((eid, config)) = self.edit_draft.as_mut() else {
            return;
        };
        if *eid != id {
            return;
        }
        let Some(view) = self.state.channel_mut(id) else {
            return;
        };
        let recording_now = view.recording.is_some_and(RecordingState::is_on)
            || view.display_recording.is_some_and(RecordingState::is_on);
        let records =
            recording_now || config.raw_recording.enabled || config.display_recording.enabled;
        view.reconnect_prompt = view
            .reconnect_prompt
            .next(config.reconnect.enabled, records);
        let ReconnectPrompt::Asking { mut reconnect } = view.reconnect_prompt else {
            return;
        };
        let mut confirmed = false;
        ui.separator();
        ui.group(|ui| {
            ui.label(
                "\u{26A0} This channel records, but reconnect is off: if its port or \
                 device fails, recording stops until someone starts the channel again.",
            );
            ui.horizontal(|ui| {
                ui.checkbox(&mut reconnect, "Reconnect automatically");
                confirmed = ui.button("Confirm").clicked();
            });
        });
        if confirmed {
            config.reconnect.enabled = reconnect;
            view.reconnect_prompt = ReconnectPrompt::Answered;
        } else {
            view.reconnect_prompt = ReconnectPrompt::Asking { reconnect };
        }
    }

    /// Apply the draft's reconnect choice live (§9.1): it needs no restart, so
    /// it is sent as soon as it changes, like the recording settings.
    fn persist_reconnect(&mut self, id: ChannelId) {
        let Some((eid, cfg)) = self.edit_draft.as_ref() else {
            return;
        };
        if *eid != id {
            return;
        }
        let draft = cfg.reconnect;
        if let Some(view) = self.state.channel_mut(id) {
            if view.config.reconnect != draft {
                view.config.reconnect = draft;
                self.send(UiCommand::SetReconnect(id, draft));
            }
        }
    }

    /// The recording controls on a tap's header row: a "Record on start" toggle
    /// (begins recording when the channel next starts, §53/§54) and, for a running
    /// channel, the live Record/Stop button (ADR-012). The button reads the
    /// on-screen settings *at click time* (from the edit draft) and sends them with
    /// the command, so recording goes exactly where the controls say — no restart,
    /// no Apply. One implementation for both taps (ADR-013 symmetry).
    fn record_button(
        &mut self,
        ui: &mut egui::Ui,
        id: ChannelId,
        status: ChannelStatus,
        recording: Option<RecordingState>,
        tap: RecTap,
    ) {
        // "Record on start" — the auto-start flag, editable whether or not the
        // channel is running (it governs the next start).
        if let Some((_, config)) = &mut self.edit_draft {
            const RAW_ON_START: Hover = Hover::new(
                "Start the Raw recording by itself each time this channel starts.\n\n\
                 The Raw recording is the .raw file: exactly the bytes received, with \
                 nothing added.\n\n\
                 This takes effect the next time the channel starts. Recording does \
                 not begin until a destination is set below.",
            );
            const DISPLAY_ON_START: Hover = Hover::new(
                "Start the Display recording by itself each time this channel starts.\n\n\
                 The Display recording is the .disp file: the text as the view shows it, \
                 including any timestamp marks. It is not a copy of the received bytes; \
                 use the Raw recording for that. It keeps recording while the view is \
                 paused.\n\n\
                 This takes effect the next time the channel starts.",
            );
            let (flag, hover) = match tap {
                RecTap::Raw => (&mut config.raw_recording.enabled, &RAW_ON_START),
                RecTap::Display => (&mut config.display_recording.enabled, &DISPLAY_ON_START),
            };
            ui.checkbox(flag, "Record on start").on_hover(hover);
        }
        if status != ChannelStatus::Running {
            // The button is taller than the checkbox: keep its space while
            // stopped, so the row does not grow when the channel starts.
            ui.scope_builder(egui::UiBuilder::new().invisible(), |ui| {
                ui.add(
                    egui::Button::new("Record").min_size(egui::vec2(CONTROL_BUTTON_SIZE.x, 0.0)),
                );
            });
            return;
        }
        let draft = self
            .edit_draft
            .as_ref()
            .filter(|(eid, _)| *eid == id)
            .map(|(_, cfg)| cfg);
        let has_dest = draft.is_some_and(|cfg| match tap {
            RecTap::Raw => cfg.raw_recording.destination.is_some(),
            RecTap::Display => cfg.display_recording.destination.is_some(),
        });
        // A recording in a gap is still on — it resumes by itself — so it
        // offers Stop, not Record.
        let recording_now = recording.is_some_and(RecordingState::is_on);
        let label = if recording_now { "Stop" } else { "Record" };
        // Match the start-channel button's *width* (96) but keep the default height —
        // a full CONTROL_BUTTON_SIZE min_size plus a long label made it both too wide
        // and too tall. Short labels fit the 96px width.
        let resp = ui.add_enabled(
            has_dest || recording_now,
            egui::Button::new(label).min_size(egui::vec2(CONTROL_BUTTON_SIZE.x, 0.0)),
        );
        let resp = if !has_dest && !recording_now {
            resp.on_hover_text("Set a destination below first")
        } else {
            resp
        };
        if resp.clicked() {
            let begin = !recording_now;
            let cmd = match tap {
                RecTap::Raw => UiCommand::SetRecording(
                    id,
                    begin,
                    Box::new(draft.map(|c| c.raw_recording.clone()).unwrap_or_default()),
                ),
                RecTap::Display => UiCommand::SetDisplayRecording(
                    id,
                    begin,
                    Box::new(
                        draft
                            .map(|c| c.display_recording.clone())
                            .unwrap_or_default(),
                    ),
                ),
            };
            self.send(cmd);
        }
    }

    /// Persist a tap's recording edits into the stored config and runtime. Both
    /// recordings are live fields (ADR-012), so their edits never travel through
    /// the Apply & Restart path — without this, a profile save wouldn't capture
    /// them. When the draft differs from the channel's stored config, fold it in
    /// and sync the runtime.
    fn persist_recording(&mut self, id: ChannelId, tap: RecTap) {
        let Some((eid, cfg)) = self.edit_draft.as_ref() else {
            return;
        };
        if *eid != id {
            return;
        }
        match tap {
            RecTap::Raw => {
                let draft = cfg.raw_recording.clone();
                if let Some(view) = self.state.channel_mut(id) {
                    if view.config.raw_recording != draft {
                        view.config.raw_recording = draft.clone();
                        self.send(UiCommand::SetRawRecordingConfig(id, Box::new(draft)));
                    }
                }
            }
            RecTap::Display => {
                let draft = cfg.display_recording.clone();
                if let Some(view) = self.state.channel_mut(id) {
                    if view.config.display_recording != draft {
                        view.config.display_recording = draft.clone();
                        self.send(UiCommand::SetDisplayRecordingConfig(id, Box::new(draft)));
                    }
                }
            }
        }
    }
}

/// Shorten a full diagnostic message into a headline phrase by cutting at the first
/// natural boundary, so the title-row headline reads as a clean phrase rather than a
/// mid-word truncation. Drops the *detail* tail:
/// - `→` separates a subject from its target — keep the subject ("Raw recording
///   started → C:\…" → "Raw recording started").
/// - ` — ` / `: ` introduce an explanation — keep up to and including the first
///   `<name>:` segment but drop a following explanatory clause ("UDP_Channel3: failed
///   to bind interface: Only one usage… (os error 10048)" → "UDP_Channel3: failed to
///   bind interface").
///
/// Falls back to the whole (trimmed) message when there is no such boundary; the egui
/// label still ellipsizes if even the phrase overflows the row.
/// A channel's error as the detail pane says it. A serial open error reads
/// `COM3 could not be opened: Access is denied.`, as Linemon says it; any
/// other error is shown as it is.
fn problem_text(error: &str, serial_port: Option<&str>) -> String {
    serial_port
        .and_then(|port| {
            let reason = error.strip_prefix(open_error_prefix(port).as_str())?;
            Some(format!("{port} could not be opened: {reason}"))
        })
        .unwrap_or_else(|| error.to_owned())
}

/// The hint under a UDP channel's refused bind, and `None` for any other
/// error or interface.
fn udp_bind_hint(udp: bool, error: Option<&str>) -> Option<&'static str> {
    (udp && error.is_some_and(|e| e.starts_with(crate::runtime::BIND_FAILURE)))
        .then_some(wiredata_ui::format::UDP_BIND_HINT)
}

fn headline_phrase(message: &str) -> String {
    // First, drop a `→ target` tail (recording destinations etc.).
    let head = message.split('→').next().unwrap_or(message).trim();
    // Then drop an explanatory clause after the *second* `: ` (the first `: ` is the
    // "<name>: <kind>" separator we want to keep) or after a ` — ` dash.
    let mut cut = head.len();
    if let Some(dash) = head.find(" — ") {
        cut = cut.min(dash);
    }
    // Keep the first "<name>: <kind>" but trim a second ": <detail>".
    if let Some(first_colon) = head.find(": ") {
        if let Some(rel) = head[first_colon + 2..].find(": ") {
            cut = cut.min(first_colon + 2 + rel);
        }
    }
    head[..cut].trim_end().to_string()
}

/// The facts line under a running recording's header (§56.2); nothing when it
/// is not running. Hovering shows the full path of the file being written.
fn show_recording_facts(ui: &mut egui::Ui, status: Option<&crate::runtime::RecordingStatus>) {
    let Some(status) = status else {
        return;
    };
    let line = recording_facts(status, std::time::SystemTime::now());
    let label = ui.label(egui::RichText::new(unbroken_facts(&line)).weak());
    if let Some(path) = &status.current_file {
        label.on_hover_text(path.display().to_string());
    }
}

/// A facts line that wraps only between facts: each fact's own spaces become
/// non-breaking, so "next file in 24 min" never leaves "24 min" on a line of
/// its own.
fn unbroken_facts(line: &str) -> String {
    line.split(" · ")
        .map(|fact| fact.replace(' ', "\u{a0}"))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// A collapsible "Setup" section for one recording (collapsed by default): the
/// closed header carries a one-line `path · rotation · on-exists` summary so the
/// configured destination stays visible without the controls; open shows the full
/// editor. Shared by the Raw and Display blocks (ADR-013 — same options).
fn recording_setup_section(
    ui: &mut egui::Ui,
    salt: impl std::hash::Hash,
    summary: &str,
    body: impl FnOnce(&mut egui::Ui),
) {
    let setup_id = ui.make_persistent_id(salt);
    let state =
        egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), setup_id, false);
    let open = state.is_open();
    state
        .show_header(ui, |ui| {
            ui.label("Setup");
            // The summary rides the (closed) header so it reads as one line; when
            // open, the full editor is in the body below, so keep the header terse.
            if !open {
                ui.label(egui::RichText::new(summary).weak());
            }
        })
        .body(body);
}

/// A one-line summary of a recording setup for the collapsed Setup header:
/// `path · rotation · on-exists` (e.g. `C:\logs\gps.raw · Daily · Append`). The path
/// reads "(no destination)" when unset; rotation/on-exists use short words. Shared
/// by the Raw and Display blocks — their configs carry the same fields (ADR-013).
fn record_summary(
    destination: &Option<std::path::PathBuf>,
    file_rotation: crate::record::FileRotationPolicy,
    overwrite_policy: crate::record::OverwritePolicy,
) -> String {
    use crate::record::{FileRotationPolicy, OverwritePolicy};
    let path = destination
        .as_ref()
        .map(|p| shorten_path(p))
        .unwrap_or_else(|| "(no destination)".to_string());
    let rotation = match file_rotation {
        FileRotationPolicy::None => "no rotation",
        FileRotationPolicy::Hourly => "Hourly",
        FileRotationPolicy::Daily => "Daily",
    };
    let on_exists = match overwrite_policy {
        OverwritePolicy::Refuse => "Refuse",
        OverwritePolicy::Overwrite => "Overwrite",
        OverwritePolicy::AppendIfExists => "Append",
    };
    format!("{path} · {rotation} · {on_exists}")
}

/// Shorten a path for a compact display: collapse the user's home directory to `~`
/// (the OS-idiomatic shorthand — `USERPROFILE` on Windows, `HOME` elsewhere), then, if
/// still long, middle-ellipsize so the start and the filename stay visible
/// (`C:\logs\…\gps.raw`). Display-only — never used for the actual path.
fn shorten_path(path: &std::path::Path) -> String {
    const MAX: usize = 28; // characters before middle-ellipsizing (aggressive)

    // Collapse $HOME / %USERPROFILE% to ~.
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(std::path::PathBuf::from);
    let s = match home.as_deref().and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        None => path.display().to_string(),
    };

    if s.chars().count() <= MAX {
        return s;
    }
    // Keep the filename whole; ellipsize the directory prefix in the middle.
    let sep = std::path::MAIN_SEPARATOR;
    let (dir, file) = match s.rfind(sep) {
        Some(i) => (&s[..i], &s[i + sep.len_utf8()..]),
        None => return s, // single component longer than MAX — leave it
    };
    // Budget for the directory part after reserving the filename + "…\" markers.
    let keep = MAX.saturating_sub(file.chars().count() + 3);
    let head: String = dir.chars().take(keep).collect();
    format!("{head}…{sep}{file}")
}

/// Whether the port problem shown for channel `id` has just appeared or
/// cleared, given whether one shows now. `seen` holds the channel last shown
/// and whether it had one. Moving to another channel counts only when that
/// one shows a problem. Once per change, not on every frame.
fn port_problem_changed(seen: &mut Option<(ChannelId, bool)>, id: ChannelId, shown: bool) -> bool {
    let changed = match *seen {
        Some((was_id, was)) if was_id == id => was != shown,
        _ => shown,
    };
    *seen = Some((id, shown));
    changed
}

#[cfg(test)]
mod tests {
    use super::{
        headline_phrase, port_problem_changed, problem_text, udp_bind_hint, unbroken_facts,
        FINAL_SNAPSHOT_TOOLTIP, THROUGHPUT_TOOLTIP,
    };
    use crate::core::ChannelId;
    use crate::transport::serial::open_error_prefix;

    /// The facts line wraps only at its separators: within a fact every
    /// space is non-breaking, and the separators keep their plain spaces.
    #[test]
    fn a_facts_line_breaks_only_between_facts() {
        assert_eq!(
            unbroken_facts("0 B in this file · next file in 24 min"),
            "0\u{a0}B\u{a0}in\u{a0}this\u{a0}file · next\u{a0}file\u{a0}in\u{a0}24\u{a0}min"
        );
    }

    #[test]
    fn the_port_list_is_read_again_as_a_port_problem_comes_and_goes() {
        let (a, b) = (ChannelId::new(), ChannelId::new());
        let mut seen = None;
        assert!(!port_problem_changed(&mut seen, a, false), "no problem");
        assert!(
            port_problem_changed(&mut seen, a, true),
            "the problem appears"
        );
        assert!(
            !port_problem_changed(&mut seen, a, true),
            "the same problem, a frame later, reads nothing"
        );
        assert!(
            port_problem_changed(&mut seen, a, false),
            "the problem clears: the port may be back"
        );
        assert!(
            port_problem_changed(&mut seen, b, true),
            "another channel, shown with a problem"
        );
        assert!(
            !port_problem_changed(&mut seen, a, false),
            "back to a channel with none"
        );
    }

    #[test]
    fn a_serial_open_error_names_the_port_once() {
        let error = format!("{}Access is denied.", open_error_prefix("COM3"));
        assert_eq!(
            problem_text(&error, Some("COM3")),
            "COM3 could not be opened: Access is denied."
        );
        // Another error, or another port's, is shown as it is.
        assert_eq!(problem_text("read failed", Some("COM3")), "read failed");
        assert_eq!(problem_text(&error, Some("COM4")), error);
        assert_eq!(problem_text(&error, None), error);
    }

    /// The hint follows the runtime's own bind error, whatever the system's
    /// words after it, and nothing else.
    #[test]
    fn a_refused_bind_gets_the_hint_and_other_errors_do_not() {
        let refused = crate::runtime::OrchestratorError::Bind {
            address: "0.0.0.0:5005".parse().unwrap(),
            source: std::io::Error::from(std::io::ErrorKind::AddrInUse),
        }
        .to_string();
        assert!(
            refused.contains("0.0.0.0:5005"),
            "the error names the address: {refused}"
        );
        assert_eq!(
            udp_bind_hint(true, Some(&refused)),
            Some(wiredata_ui::format::UDP_BIND_HINT)
        );
        assert_eq!(udp_bind_hint(true, Some("read failed")), None);
        assert_eq!(udp_bind_hint(true, None), None);
        assert_eq!(udp_bind_hint(false, Some(&refused)), None, "not UDP");
    }

    #[test]
    fn headline_phrase_cuts_at_natural_boundaries() {
        // `→ target` is dropped (recording destination).
        assert_eq!(
            headline_phrase("Raw recording started → C:\\Users\\me\\Desktop\\poop"),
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
    fn throughput_and_final_snapshot_help_prevent_false_precision() {
        let throughput_hover = THROUGHPUT_TOOLTIP;
        let throughput = throughput_hover.text();
        // The rate is an average over five seconds, divided by the time the
        // window covers (the time since Start while it fills), and zero once
        // stopped.
        assert!(throughput.contains("divided by the time they cover"));
        assert!(throughput.contains("average since Start"));
        assert!(throughput.contains("After Stop it is zero, while Received stays"));
        // It is Listener's receive rate, not the line's.
        assert!(throughput.contains("It is not the speed of the line"));
        assert!(THROUGHPUT_TOOLTIP.heading().contains("since it started"));

        let last_run_hover = FINAL_SNAPSHOT_TOOLTIP;
        let last_run = last_run_hover.text();
        // The hover names the on-screen warning and says a zero there is not
        // a measurement.
        assert!(last_run.contains("final snapshot incomplete"));
        assert!(last_run.contains("does not mean that zero was measured"));
        assert!(FINAL_SNAPSHOT_TOOLTIP.heading().contains("last run"));
    }
}
