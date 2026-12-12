//! The detail pane: everything about the **selected** channel — header
//! (name, summary, actions), the Connection editor, the Messages
//! editor, and the Output display pane. One channel on screen at a time;
//! the channel list in [`super::channels`] picks which.

use egui::{Align, Layout};

use crate::core::{
    capacity::{
        measured_service_estimate, serial_line_estimate, service_sample_count, ChannelDemand,
        MessageDemand, MIN_SERVICE_SAMPLES,
    },
    channel::InterfaceConfig,
    message::NmeaChecksumMode,
    run_summary::RunSummary,
    supervisor::ChannelPhase,
    telemetry::{recent_snapshot_state, RecentSnapshotState},
    timing::{ActiveCadence, CadenceAlignment, TimerIntent},
};

use wiredata_ui::{
    diagnostics::{
        attention_callout, diagnostic_card, dismissible_attention_callout, signal_grid, signal_row,
        SignalTone,
    },
    fonts::bold,
    format::{
        compact_duration, data_bits_hint, human_byte_rate, human_bytes, percent, serial_port_hint,
        thousands,
    },
    glyphs,
};

use super::channel_log::ChannelLog;
use super::draft::{ConnKind, PayloadKind, ScheduleDraft};
use super::widgets::{
    checksum_label, code_page_label, lifecycle_indicator, live_lines, marker_aware_text_edit,
    message_editor_max_height, message_refusals, output_request, plain_text_edit_with_cursor,
    preview_ascii_layout_job, red_bordered, retry_status_words, rts_by_flow, serial_editor_id,
    show_display_pane, show_insert_byte_button, show_insert_unit_button, show_interface_summary,
    show_serial_fields, show_udp_fields, start_button, Field, LiveUpdateQueueGauge, Refusals,
    UppercaseHex,
};
use super::{MessageAnalysisCache, MessageDraftAnalysis, MessagePreview, TalkerApp};
use wiredata_ui::hover::{Hover, ShowHover};
use wiredata_ui::log_view;
use wiredata_ui::palette::active as theme_palette;
// The decision layer this panel renders. Imported wholesale: every item in
// `diagnostics` exists to be shown here, and the two stay in step as signals
// are added.
use super::diagnostics::*;

/// The per-message breakdown: one row per message, with what it suffered and
/// what it cost the others side by side (ADR-045).
/// Why the Name box is greyed out while a channel is not stopped (ADR-086).
const NAME_LOCKED: Hover = Hover::new(
    "Stop this channel to rename it.

     Its log lines carry the name it started under.",
);

/// Whether a channel in `phase` can be renamed: only while stopped, since a
/// run's log lines carry the name it started under (ADR-086).
fn renamable(phase: ChannelPhase) -> bool {
    phase == ChannelPhase::Stopped
}

fn show_per_message_table(ui: &mut egui::Ui, rows: &[MessageRow]) {
    egui::Grid::new("per_message_grid")
        .num_columns(7)
        .spacing(egui::vec2(14.0, 4.0))
        .striped(true)
        .show(ui, |ui| {
            for heading in [
                "Msg",
                "Interval",
                "Sends",
                "Late",
                "Send call",
                "Longest block",
                "Cost to others",
            ] {
                ui.label(bold(heading).size(12.0));
            }
            ui.end_row();

            for row in rows {
                ui.label(egui::RichText::new(&row.label).size(12.0));
                ui.label(egui::RichText::new(&row.interval).size(12.0));
                ui.label(egui::RichText::new(&row.sends).size(12.0));
                ui.label(egui::RichText::new(&row.late).size(12.0));
                ui.label(egui::RichText::new(&row.send_call).size(12.0));
                // Only the culprit column is toned. Lateness is not scored
                // against an invented budget, so a late row stays neutral;
                // having delayed another message is an attributable fact.
                // The culprit's cells carry the ⚠; their words stay in the
                // text colour (ADR-085).
                let tone = if row.costs_others {
                    wiredata_ui::diagnostics::SignalTone::Warning
                } else {
                    wiredata_ui::diagnostics::SignalTone::Neutral
                };
                let small = egui::FontId::proportional(12.0);
                ui.label(wiredata_ui::diagnostics::attention_text(
                    ui,
                    &row.longest_block,
                    tone,
                    Some(small.clone()),
                ));
                ui.label(wiredata_ui::diagnostics::attention_text(
                    ui,
                    &row.cost_to_others,
                    tone,
                    Some(small),
                ));
                ui.end_row();
            }
        });
}

fn show_last_run_summary(ui: &mut egui::Ui, summary: &RunSummary) {
    let unsent = summary.totals.unsent_sends();
    let heading = format!(
        "Last completed run · {} · {} sent · {unsent} unsent",
        compact_duration(summary.elapsed),
        summary.totals.total_count,
    );
    egui::CollapsingHeader::new(heading)
        .id_salt("last_completed_run")
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.button("Copy summary").clicked() {
                    ui.ctx().copy_text(summary.to_report_text());
                }
                ui.weak(format!(
                    "Talker {} · {} · {}/{}",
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
                summary.finished_local(),
            ));
            // Same shape as the live send-outcomes line: the aggregate, then
            // its parts in parentheses.
            ui.weak(format!(
                "Sent: {} · {} messages · {} unsent ({} failed · {} possibly partial · {} \
                 withheld · {} missed)",
                human_bytes(summary.totals.total_bytes),
                summary.totals.total_count,
                unsent,
                summary.totals.failed_sends,
                summary.totals.possibly_partial_sends,
                summary.totals.withheld_sends,
                summary.totals.missed_sends,
            ))
            .on_hover(&SENT_MEANING_TOOLTIP);
            let (timer_detail, timer_hot) = timer_status_detail(summary.totals.timer);
            let timer = format!("Timer: {timer_detail}");
            if timer_hot {
                ui.label(wiredata_ui::diagnostics::attention_text(
                    ui,
                    &timer,
                    wiredata_ui::diagnostics::SignalTone::Warning,
                    None,
                ))
            } else {
                ui.label(egui::RichText::new(timer).weak())
            }
            .on_hover(&TIMER_TOOLTIP);

            // Same timing model as every live readout (ADR-046): the worst
            // value with its sample count, and a percentile only where it
            // differs. A completed run had its own p99-only form, which read as
            // a different measurement of the same thing.
            let timing = summary.totals.timing.cumulative;
            let timing_text = if timing.deadline_lateness.sample_count() == 0 {
                "Timing: no deadline samples".to_owned()
            } else {
                {
                    let samples = timing.send_duration.sample_count();
                    format!(
                        "Timing (run, {} sends): {} · {} · {}",
                        thousands(samples),
                        timing_metric("late", timing.deadline_lateness, samples),
                        longest_metric("render", timing.render_duration, samples),
                        longest_metric("send call", timing.send_duration, samples),
                    )
                }
            };
            ui.weak(timing_text).on_hover(&TIMING_TOOLTIP);
        });
}

impl TalkerApp {
    /// Render the central detail pane for the selected channel (or a hint
    /// when there is none).
    pub(super) fn show_detail(&mut self, ui: &mut egui::Ui) {
        let Some(i) = self.selected.filter(|&i| i < self.conn_drafts.len()) else {
            ui.centered_and_justified(|ui| {
                ui.weak(if self.conn_drafts.is_empty() {
                    "No channels — use “+ Add” in the channel list to create one."
                } else {
                    "Select a channel on the left."
                });
            });
            return;
        };
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.push_id(i, |ui| {
                let running = self.is_connection_running(i);
                self.show_channel_header(ui, i, running);
                ui.separator();
                // The sent total proves whether Output payload updates
                // were omitted; retained Output history is a separate concern.
                // Dropped updates are the pane's other completeness limit and
                // are read from the same snapshot.
                let (sent_total, dropped_updates, queue) = self
                    .sup
                    .telemetry_ref(i)
                    .map(|telemetry| {
                        (
                            telemetry.total_count,
                            telemetry.dropped_statuses,
                            LiveUpdateQueueGauge {
                                len: telemetry.queue_len,
                                peak: telemetry.queue_peak,
                                capacity: super::STATUS_QUEUE_CAP,
                            },
                        )
                    })
                    .unwrap_or((
                        0,
                        0,
                        LiveUpdateQueueGauge {
                            len: 0,
                            peak: 0,
                            capacity: super::STATUS_QUEUE_CAP,
                        },
                    ));
                let view = &mut self.views[i];
                show_display_pane(
                    ui,
                    &mut view.display,
                    &mut view.notices.dropped_updates,
                    sent_total,
                    dropped_updates,
                    queue,
                );
            });
        });
    }

    /// The detail header, laid out like listener's channel block so the two
    /// apps read as one product: name row (status glyph · name · label), a
    /// `status · interface` row, sent/unsent totals, throughput, the
    /// lifecycle button pair, the interface and message editors, and then the
    /// performance readouts for high-rate health. Channel removal lives on the channel-list rows (the ✕ overlay),
    /// as in listener.
    fn show_channel_header(&mut self, ui: &mut egui::Ui, i: usize, running: bool) {
        let pal = theme_palette(ui);
        // Owned snapshot of the channel's telemetry (ADR-019): the readouts
        // are rendered across several `&mut self` widget closures.
        let telemetry = self.sup.telemetry(i);
        let recent_snapshot_state = recent_snapshot_state(
            telemetry.recent_timing_captured_at,
            std::time::Instant::now(),
            telemetry.recent_timing_is_final,
        );
        let error: Option<String> = telemetry.banner_error().map(str::to_owned);
        let open_failure = telemetry.banner_is_open_failure();
        // A port can vanish and come back while talker runs; the list is
        // otherwise only as fresh as the last refresh, and would say an
        // unplugged port is there, or a returned one is not found.
        if self.views[i].open_failure_changed(open_failure) {
            self.refresh_serial_ports();
        }
        let phase = self.sup.phase(i);
        let retry = telemetry
            .open_retry
            .filter(|_| phase == ChannelPhase::Retrying);
        let (glyph, glyph_color, status_word) =
            lifecycle_indicator(phase, self.sup.sends_nothing(i), error.is_some(), pal);
        // A channel waiting to open says when it tries again (ADR-074).
        let status_word = retry.map_or_else(
            || status_word.to_owned(),
            |retry| retry_status_words(retry.next_try_at, std::time::Instant::now()),
        );
        let status_word = restart_note(&mut self.views[i].restarted_for_edit, phase, status_word);
        let draft_kind = self.conn_drafts[i].kind();
        let draft_interface = self.conn_drafts.get(i).and_then(|draft| draft.to_config());
        let (iface_drift, run_drift) = self.detect_drift(i, draft_interface.as_ref());

        // Name row: status glyph (listener's symbol set/colors, painted into
        // a fixed cell so status changes never shift the row) + editable
        // name + label.
        ui.horizontal(|ui| {
            glyphs::paint_glyph(ui, glyph, glyphs::glyph_size(glyph), glyph_color);
            // Editable display name (cosmetic — channels are positional),
            // only while stopped: a run's log lines carry the name it started
            // under (ADR-086). The hint shows the positional fallback the
            // list uses when the name is empty.
            let hint = format!("Channel {}", i + 1);
            let name_r = ui.add_enabled(
                renamable(phase),
                egui::TextEdit::singleline(&mut self.conn_drafts[i].name)
                    .id_salt("channel_name")
                    .desired_width(140.0)
                    .hint_text(hint),
            );
            let name_r = name_r.on_disabled_hover_ui(|ui| {
                ui.set_max_width(ui.spacing().tooltip_width);
                ui.label(NAME_LOCKED.layout(ui.style()));
            });
            if name_r.changed() {
                self.dirty = true;
            }
            ui.label(bold("Name"))
                .on_hover_text("This channel's display name, shown in the channel list.");
            // Duplicate names are allowed (nothing is keyed by them) but
            // worth a nudge — two identical rows in the list are confusing.
            let name = &self.conn_drafts[i].name;
            let duplicate = !name.is_empty()
                && self
                    .conn_drafts
                    .iter()
                    .enumerate()
                    .any(|(j, d)| j != i && d.name == *name);
            ui.push_id("dup_name_hint", |ui| {
                if duplicate {
                    ui.label(wiredata_ui::diagnostics::attention_text(
                        ui,
                        "duplicate name",
                        wiredata_ui::diagnostics::SignalTone::Warning,
                        Some(egui::FontId::proportional(11.0)),
                    ))
                    .on_hover_text("Another channel has the same name — allowed, but confusing.");
                }
            });
        });

        // Status · interface row (listener's `running · details` line).
        // A stable id scopes the summary, whose red `?` pills may come and go
        // between egui's two layout passes.
        ui.horizontal(|ui| {
            ui.label(status_word);
            ui.label("·");
            ui.push_id("iface_summary", |ui| {
                show_interface_summary(ui, &self.conn_drafts[i]);
            });
        });

        // Decision-level diagnostics stay compact; the evidence and caveats
        // remain one click away in the card's details section.
        let detail_line = |ui: &mut egui::Ui, text: String, hot: bool, tip: &Hover| {
            if hot {
                ui.label(wiredata_ui::diagnostics::attention_text(
                    ui,
                    &text,
                    wiredata_ui::diagnostics::SignalTone::Warning,
                    None,
                ))
            } else {
                ui.label(egui::RichText::new(text).weak())
            }
            .on_hover(tip);
        };

        let msgs = telemetry.total_count;
        let bytes = telemetry.total_bytes;
        let (mps, bps) = self
            .views
            .get(i)
            .map(|v| (v.rate.per_sec, v.rate.bytes_per_sec))
            .unwrap_or((0.0, 0.0));
        let missed = telemetry.missed_sends;
        let failed = telemetry.failed_sends;
        let partial = telemetry.possibly_partial_sends;
        let withheld = telemetry.withheld_sends;
        let outcomes = send_outcomes(msgs, failed, partial, withheld, missed);
        let outcomes_tip = send_outcomes_tooltip(msgs, failed, partial, withheld, missed);

        // Capacity describes the configuration that is actually sending. The
        // runner reports each message's wire size and interval, so a running
        // channel's demand is its own; the settings on screen are used only
        // when there is no run to describe, and are labelled a projection.
        let running_demand = (!telemetry.per_message_timing.is_empty()).then(|| {
            ChannelDemand::from_messages(
                telemetry
                    .per_message_timing
                    .iter()
                    .map(|message| MessageDemand::new(message.wire_bytes, message.interval_ms())),
            )
        });
        // Never re-renders payloads in this per-frame header path: the draft
        // path folds already-memoized wire lengths.
        let drafted_demand = self
            .sched_drafts
            .get(i)
            .zip(self.message_analysis.get(i))
            .and_then(|(messages, analyses)| analyzed_channel_demand(messages.len(), analyses));
        let projecting = running_demand.is_none();
        let demand = running_demand.or(drafted_demand);

        // The interface follows the same rule: the one the runner confirmed
        // open, so a serial verdict is about the baud that is carrying bytes.
        let applied_interface = self.sup.applied_interface(i).cloned();
        let capacity_interface = applied_interface.as_ref().or(draft_interface.as_ref());
        let serial = demand.and_then(|demand| {
            if !demand.is_active() {
                return None;
            }
            let InterfaceConfig::Serial(config) = capacity_interface? else {
                return None;
            };
            serial_line_estimate(demand, config)
        });
        let (service_source, service_timing) = select_service_timing(
            recent_snapshot_state,
            telemetry.recent_timing,
            telemetry.timing,
        );
        let service_source_label =
            service_timing_source_label(service_source, recent_snapshot_state);
        let service_estimate = demand
            .filter(|demand| demand.is_active())
            .and_then(|demand| measured_service_estimate(demand, service_timing));
        let service_samples = service_sample_count(service_timing);
        // Demand now comes from the running schedule whenever there is one, so
        // unapplied edits no longer make this figure describe something other
        // than the run. Only a channel with no run to describe is a projection.
        let app_label = if projecting { "app (projected)" } else { "app" };

        let app_capacity = if let Some(estimate) = service_estimate {
            let mut text = format!(
                "{app_label} ~{} headroom",
                compact_factor(estimate.headroom_factor())
            );
            if service_source == ServiceTimingSource::Run
                && matches!(recent_snapshot_state, RecentSnapshotState::Expired(_))
            {
                text.push_str(" · run-wide timing · recent timing unavailable");
            }
            text
        } else if service_samples == 0 {
            format!("{app_label} unmeasured")
        } else if service_samples < MIN_SERVICE_SAMPLES {
            // "of", not a slash: this row's rates already use "/" for "per".
            format!("{app_label} warming up ({service_samples} of {MIN_SERVICE_SAMPLES} sends)")
        } else {
            format!("{app_label} estimate unavailable")
        };
        let capacity = match demand {
            None => DecisionSignal {
                text: format!(
                    "Complete message setup to calculate · {} sent (~5 s)",
                    compact_rate(f64::from(mps), "msg/s")
                ),
                tone: SignalTone::Neutral,
            },
            Some(demand) if !demand.is_active() => DecisionSignal {
                text: format!(
                    "No active messages · {} sent (~5 s)",
                    compact_rate(f64::from(mps), "msg/s")
                ),
                tone: SignalTone::Neutral,
            },
            Some(demand) => {
                let line_capacity = if let Some(line) = serial {
                    format!("serial {}", percent(line.utilization * 100.0))
                } else {
                    unavailable_line_capacity_label(draft_kind).to_owned()
                };
                DecisionSignal {
                    text: format!(
                        "{} requested, {} sent (~5 s) · {line_capacity} · {app_capacity}",
                        compact_rate(demand.messages_per_second, "msg/s"),
                        compact_rate(f64::from(mps), "msg/s"),
                    ),
                    tone: if serial.is_some_and(|line| line.is_oversubscribed()) {
                        SignalTone::Fault
                    } else if serial.is_some_and(|line| line.utilization >= 0.8)
                        || service_estimate.is_some_and(|estimate| estimate.utilization >= 0.8)
                    {
                        SignalTone::Warning
                    } else {
                        SignalTone::Neutral
                    },
                }
            }
        };

        let cumulative_timing = telemetry.timing;
        let timing = telemetry.recent_timing;
        let timing_text = timing_detail_text(timing, cumulative_timing, recent_snapshot_state);
        // Runtime truth first: the running schedule's own active cadences. The
        // draft's shortest interval is only a fallback for a channel that has
        // not run yet, and carries no message count, so a draft-only channel
        // says how often it will send without claiming how many messages did.
        let active_cadence = telemetry.timer.active_cadence.or_else(|| {
            let demand = demand?;
            let shortest = demand.shortest_interval?;
            Some(ActiveCadence {
                messages: demand.active_messages,
                shortest,
            })
        });
        // Interval detail for the schedule phrase, from exactly one source: the
        // running schedule's own per-message intervals once the channel has
        // reported any, the on-screen draft otherwise. Mixing them would let a
        // stale draft interval appear inside a line of measured runtime facts.
        let drafted_intervals = self
            .message_analysis
            .get(i)
            .and_then(|analyses| draft_intervals(analyses));
        let has_runtime_timing = !telemetry.per_message_timing.is_empty();
        let cadence_groups = if has_runtime_timing {
            cadence_groups(
                telemetry
                    .per_message_timing
                    .iter()
                    .map(|message| message.interval),
            )
        } else {
            drafted_intervals
                .clone()
                .map(cadence_groups)
                .unwrap_or_default()
        };
        // An unparseable interval is an unfinished edit, not an idle channel.
        let cadence_setup_incomplete = !has_runtime_timing && drafted_intervals.is_none();
        let cadence_decision = cadence_decision(
            timing,
            cumulative_timing,
            active_cadence,
            &cadence_groups,
            cadence_setup_incomplete,
            recent_snapshot_state,
        );

        let timer_prefix = if running {
            "Timer"
        } else if telemetry.timer.active_cadence.is_some()
            || telemetry.timer.intent != TimerIntent::None
        {
            "Timer (last run)"
        } else {
            "Timer"
        };
        let (timer_detail, timer_hot) = timer_status_detail(telemetry.timer);
        let cadence = match telemetry.timer.cadence_alignment {
            CadenceAlignment::Immediate => "immediate start".to_owned(),
            CadenceAlignment::UtcPhase if telemetry.timer.clock_realignments == 0 => {
                "UTC phase".to_owned()
            }
            CadenceAlignment::UtcPhase => format!(
                "UTC phase · {} wall-clock rebases",
                telemetry.timer.clock_realignments
            ),
        };
        // Read before the card so the closure below can stay free of `self`.
        // `showing` mutates — it re-arms a record left over from a previous run
        // — so this is the one call per frame, and dismissal is applied after.
        let missed_notice_showing = self.views[i].notices.missed_sends.showing(missed);
        let mut missed_acknowledged = false;

        // Counted facts sit directly beneath the status · interface row, in
        // exactly one place: the run's send outcomes, then what was sent.
        // The card below holds only the readouts that need interpretation.
        // With no badge on the card (ADR-066), this line's ⚠ is what says the
        // run had trouble once the missed-send callout is dismissed.
        ui.add(
            egui::Label::new(egui::RichText::new(send_outcomes_line(&outcomes)).color(
                match outcomes.tone {
                    SignalTone::Fault => pal.fault,
                    SignalTone::Warning => pal.warning,
                    _ => ui.visuals().text_color(),
                },
            ))
            .wrap()
            .sense(egui::Sense::hover()),
        )
        .on_hover(&outcomes_tip);
        detail_line(
            ui,
            format!(
                "Sent: {} total · {} · {:.1} msg/s (~5 s)",
                human_bytes(bytes),
                human_byte_rate(f64::from(bps)),
                mps
            ),
            false,
            &THROUGHPUT_TOOLTIP,
        );

        // Lifecycle controls sit directly under the basic readouts, matching
        // listener's control block. Below the diagnostics they were reachable
        // only after scrolling past several collapsible sections, so the same
        // pair of buttons lived in visibly different places in the two apps.
        if let Some(err) = &error {
            wiredata_ui::diagnostics::attention_label(
                ui,
                err,
                wiredata_ui::diagnostics::SignalTone::Fault,
            );
            // Only the UI knows what is currently enumerated, so only the UI can
            // say whether the port the OS called absent is still in the list.
            // Only a failed open is about that: under a stalled or failed write
            // the hint would point at the wrong cause. Nor is a list being read
            // again: the failure asked for that read, and until it ends the list
            // may still show a port that has gone.
            let fresh_ports = self
                .serial_ports
                .as_deref()
                .filter(|_| !self.port_list.is_reading());
            if let (true, ConnKind::Serial, Some(ports)) = (open_failure, draft_kind, fresh_ports) {
                let port = &self.conn_drafts[i].serial_port;
                if !port.is_empty() {
                    let listed = ports.contains(port);
                    ui.label(serial_port_hint(port, listed));
                }
            }
            // A port that refuses 5 or 6 data bits says only that a parameter
            // is wrong, so say which one it probably is.
            if open_failure && draft_kind == ConnKind::Serial {
                if let Some(hint) = data_bits_hint(self.conn_drafts[i].data_bits) {
                    ui.label(hint);
                }
            }
            // A refused bind of the local port seldom says what holds it, so
            // say what may.
            // Hints explain the ⚠ line above them, in the text colour.
            if let Some(hint) = udp_bind_hint(open_failure, draft_kind, err) {
                ui.label(hint);
            }
        }
        ui.add_space(12.0); // a blank line between the readouts and the buttons
        self.show_lifecycle_buttons(ui, i, running, iface_drift || run_drift, error.is_some());
        ui.add_space(6.0);
        // The editors sit right under Start and Stop, as in listener, so what a
        // Start applies is beside the button that applies it. The readouts that
        // need interpretation follow.
        self.show_channel_body(ui, i, running);
        ui.separator();

        // One drop-down, as in Listener (ADR-090): the card, the last completed
        // run and this channel's own log inside it, and a header that names a card row wanting
        // attention, so a closed drop-down does not hide it.
        let attention = rows_wanting_attention(cadence_decision.tone, capacity.tone);
        let channel_id = self.sup.channel_id(i);
        let log = channel_id.and_then(|id| self.channel_logs.get(&id));
        let counts = log.map(ChannelLog::counts).unwrap_or_default();
        let newest = log
            .and_then(ChannelLog::newest)
            .map(|entry| (entry.severity, entry.text()));
        let last_run = self.sup.last_run_summary(i);
        let diag_id = ui.make_persistent_id(("diagnostics", channel_id));
        egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), diag_id, false)
            .show_header(ui, |ui| {
                let newest = newest.as_ref().map(|(severity, text)| (*severity, text.as_str()));
                log_view::header(ui, counts, &attention, newest);
            })
            .body(|ui| {
        // No header row: every reason the old badge rose for is marked on its
        // own row or callout, or on the Send outcomes line above (ADR-066).
        diagnostic_card(ui, |ui| {
            signal_grid(ui, "send_decisions", |ui| {
                let cadence_hover = cadence_tooltip(
                    active_cadence,
                    &cadence_groups,
                    timing.deadline_lateness.sample_count(),
                    cumulative_timing.deadline_lateness.sample_count(),
                    recent_snapshot_state,
                )
                .layout(ui.style());
                signal_row(
                    ui,
                    "Cadence",
                    &cadence_decision.text,
                    cadence_decision.tone,
                    cadence_hover,
                );
                let capacity_hover = CAPACITY_TOOLTIP.layout(ui.style());
                signal_row(
                    ui,
                    "Capacity",
                    &capacity.text,
                    capacity.tone,
                    capacity_hover,
                );
            });

            // Skipped cadence points name a cause rather than a count: the
            // count is already on the send-outcomes line above, and the message
            // showing the misses is rarely the one causing them (ADR-045).
            //
            // Dismissible because it is advice, not a count: the misses
            // themselves stay on the send-outcomes line above, marked ⚠, so
            // acknowledging the routing hides where to look, never what
            // happened.
            if missed_notice_showing {
                if let Some(routing) = missed_send_routing(
                    &MissedSendEvidence {
                        missed,
                        // A command failure also appears in the banner, but it
                        // says nothing about the interface or retry backoff.
                        // Only the interface-specific state can support this
                        // branch; `failed` remains a run total that may have
                        // recovered.
                        interface_erroring: telemetry.last_error.is_some(),
                        failed,
                        serial_oversubscribed: serial.is_some_and(|line| line.is_oversubscribed()),
                        service: service_estimate,
                    },
                    &telemetry.per_message_timing,
                ) {
                    ui.add_space(4.0);
                    let hover = routing.hover.layout(ui.style());
                    missed_acknowledged = dismissible_attention_callout(
                        ui,
                        "missed_send_routing",
                        routing.text,
                        SignalTone::Warning,
                        hover,
                    );
                }
            }

            // No unsent callout: the send-outcomes line above the card already
            // carries the counts, its own tone and its ⚠. Repeating it here was
            // the third rendering of one fact.
            if let Some(line) = serial.filter(|line| line.is_oversubscribed()) {
                ui.add_space(4.0);
                let hover = Hover::new(
                    "The schedule needs more than the serial line can carry at this baud rate.\n\n\
                     Some sends cannot go out on time, whatever else is changed. Send less \
                     often, send shorter messages, or raise the baud rate if the device allows \
                     it.\n\n\
                     This is a warning, not a block, so a deliberate overload test can still \
                     run.",
                )
                .layout(ui.style());
                attention_callout(
                    ui,
                    "serial_capacity_attention",
                    format!(
                        "Serial demand is {} of line capacity · needs {} (baud {})",
                        percent(line.utilization * 100.0),
                        compact_rate(line.required_bits_per_second, "bit/s"),
                        line.minimum_baud(),
                    ),
                    SignalTone::Fault,
                    hover,
                );
            }
            // Only while the channel runs: the callout says the condition is
            // true now, and a stopped channel's timer status is its last
            // run's, which the Timer row labels as such (TD-15).
            if timer_hot && running {
                ui.add_space(4.0);
                let hover = Hover::new(
                    "Windows refused the channel's request for 1 ms timer resolution.\n\n\
                     The channel keeps sending, using ordinary waits, which on Windows have \
                     about 16 ms granularity. A send can be later than that when the computer \
                     is busy.\n\n\
                     That does not mean any send was late. For what actually happened, see the \
                     Cadence row and the missed count on the Send outcomes line.",
                )
                .layout(ui.style());
                attention_callout(
                    ui,
                    "timer_request_attention",
                    "Windows 1 ms timer request failed; cadence waits are using the fallback",
                    SignalTone::Warning,
                    hover,
                );
            }
            // The dropped-update callout and its one queue gauge are shown
            // together above the Output pane. Do not repeat either here; the
            // tooltip there states that the shared queue can also delay these
            // live readouts.

            ui.add_space(5.0);
            egui::CollapsingHeader::new("Timing & runtime details")
                    .id_salt("timing_runtime_details")
                    .default_open(false)
                    .show(ui, |ui| {
                        // Send outcomes and sent totals/rates are not
                        // repeated here — they are always visible above the
                        // card, so this section carries only what the compact
                        // readouts leave out.
                        match demand {
                            None => detail_line(
                                ui,
                                "Capacity: complete all messages to calculate".to_owned(),
                                false,
                                &Hover::new(
                                    "Capacity needs every message to be complete.\n\n\
                                     It uses each message's exact size on the wire and its \
                                     interval. Fix the errors shown in the Messages editor \
                                     first.",
                                ),
                            ),
                            Some(demand) if !demand.is_active() => detail_line(
                                ui,
                                "Capacity: no active messages".to_owned(),
                                false,
                                &Hover::new(
                                    "No message is sending on a schedule.\n\n\
                                     A message with interval 0 is dormant: it is never sent on a \
                                     schedule, so it adds nothing to the load.",
                                ),
                            ),
                            Some(demand) => {
                                let requested = format!(
                                    "{} · {}",
                                    compact_rate(demand.messages_per_second, "msg/s"),
                                    compact_rate(demand.bytes_per_second, "B/s")
                                );
                                if let Some(line) = serial {
                                    let percentage = percent(line.utilization * 100.0);
                                    let (text, hot) = if line.is_oversubscribed() {
                                        (
                                            format!(
                                                "Capacity: {requested} · serial OVER CAPACITY {percentage} · needs {} (baud {})",
                                                compact_rate(line.required_bits_per_second, "bit/s"),
                                                line.minimum_baud(),
                                            ),
                                            true,
                                        )
                                    } else if let Some(headroom) = line.headroom_factor() {
                                        (
                                            format!(
                                                "Capacity: {requested} · serial {percentage} · {} line headroom",
                                                compact_factor(headroom)
                                            ),
                                            line.utilization >= 0.8,
                                        )
                                    } else {
                                        (format!("Capacity: {requested} · serial idle"), false)
                                    };
                                    detail_line(
                                        ui,
                                        text,
                                        hot,
                                        &Hover::new(
                                            "Serial is how much of the line's capacity the \
                                             schedule needs. It is calculated, not measured.\n\n\
                                             It uses the running schedule and the baud rate the \
                                             channel actually opened. Each byte takes one UART \
                                             frame on the wire: a start bit, then the configured \
                                             data, parity and stop bits.\n\n\
                                             Above 100%, the schedule cannot fit on the line at \
                                             this baud rate. At or below 100% is still not a \
                                             guarantee: flow control, adapter and driver \
                                             buffering, operating system delays, and messages \
                                             due at the same moment can all reduce the real \
                                             headroom.\n\n\
                                             This is a warning, not a block, so a deliberate \
                                             overload test can still run.",
                                        ),
                                    );
                                } else if draft_kind == ConnKind::Serial {
                                    detail_line(
                                        ui,
                                        format!(
                                            "Capacity: requested {requested} · complete Serial setup"
                                        ),
                                        false,
                                        &Hover::new(
                                            "Complete the serial port and line settings to see \
                                             how much of the line the schedule needs.\n\n\
                                             The requested message and byte rates are already \
                                             exact: they come from each message's size on the \
                                             wire and its interval.",
                                        ),
                                    );
                                } else {
                                    detail_line(
                                        ui,
                                        format!("Capacity: requested {requested}"),
                                        false,
                                        &Hover::new(
                                            "Requested is calculated, not measured: each \
                                             message's exact size on the wire against its \
                                             interval.\n\n\
                                             It comes from the running schedule, or from the \
                                             settings shown when the channel is not running.\n\n\
                                             A network link's capacity is unknown, so Talker \
                                             states the load without a headroom figure.",
                                        ),
                                    );
                                }

                                if let Some(estimate) = service_estimate {
                                    // Whose schedule, and whose timing. A live
                                    // channel is described by its own; a
                                    // stopped one can only be projected.
                                    let estimate_kind = if projecting {
                                        "settings shown, timing from the last run"
                                    } else {
                                        "running configuration"
                                    };
                                    detail_line(
                                        ui,
                                        format!(
                                            "Application headroom ({estimate_kind}; {service_source_label}): {} · summed p99 bounds ≤ {} · capacity ~{}",
                                            compact_factor(estimate.headroom_factor()),
                                            compact_duration(estimate.summed_p99_upper_bounds),
                                            compact_rate(estimate.capacity_messages_per_second, "msg/s"),
                                        ),
                                        estimate.utilization >= 0.8,
                                        &Hover::new(
                                            "Application headroom estimates how many times \
                                             faster Talker could build and send messages than the \
                                             schedule needs.\n\n\
                                             It adds the 99th-percentile render time to the \
                                             99th-percentile send-call time, and compares the \
                                             result with the message rate the running schedule \
                                             asks for. A channel that is not running is estimated \
                                             from the settings shown, with timing from its last \
                                             run.\n\n\
                                             It uses timing from the last ~10 s once there are 20 \
                                             sends with both times. Otherwise it uses the whole \
                                             run, once that has enough; recent timing is no \
                                             longer used once its update is ten seconds old.\n\n\
                                             It is an estimate, not a promise. Adding two 99th \
                                             percentiles is not the same as the 99th percentile \
                                             of the total. A write can return as soon as the data \
                                             is in a driver's buffer, and messages due at the \
                                             same moment still go one after another.",
                                        ),
                                    );
                                } else {
                                    let text = if service_samples == 0 {
                                        "Estimated app headroom: run channel to measure".to_owned()
                                    } else if service_samples < MIN_SERVICE_SAMPLES {
                                        format!(
                                            "Estimated app headroom: warming up ({service_samples} of {MIN_SERVICE_SAMPLES} send attempts)"
                                        )
                                    } else {
                                        "Estimated app headroom: unavailable from the observed bounds".to_owned()
                                    };
                                    detail_line(
                                        ui,
                                        text,
                                        false,
                                        &Hover::new(
                                            "App headroom needs at least 20 sends with both a \
                                             render time and a send-call time.\n\n\
                                             A slow schedule can use the whole run's timing once \
                                             it has enough.",
                                        ),
                                    );
                                }
                            }
                        }

                        detail_line(ui, timing_text, false, &TIMING_TOOLTIP);
                        detail_line(
                            ui,
                            format!("{timer_prefix}: {timer_detail}"),
                            timer_hot,
                            &TIMER_TOOLTIP,
                        );
                        detail_line(
                            ui,
                            format!("Cadence alignment: {cadence}"),
                            false,
                            &ALIGNMENT_TOOLTIP,
                        );
                        // No queue gauge here: its one copy sits beside the
                        // live-update warning above Output. That shared queue
                        // also feeds these readouts, as its tooltip explains.
                    });

            // Per-message breakdown (ADR-045). Collapsed by default: it answers
            // "which message is responsible", which only matters once the
            // channel-wide rows say something is wrong.
            let rows =
                per_message_rows(&telemetry.per_message_counts, &telemetry.per_message_timing);
            if !rows.is_empty() {
                ui.add_space(5.0);
                egui::CollapsingHeader::new("Per-message timing")
                    .id_salt("per_message_timing")
                    .default_open(false)
                    .show(ui, |ui| {
                        show_per_message_table(ui, &rows);
                    })
                    .header_response
                    .on_hover(&PER_MESSAGE_TOOLTIP);
            }
        });
        if let Some(summary) = last_run {
            ui.add_space(4.0);
            show_last_run_summary(ui, summary);
        }
        ui.add_space(6.0);
        let empty = log.is_none_or(ChannelLog::is_empty);
        log_view::log_area(ui, "diag_log", empty, |ui| {
            for entry in log.map(ChannelLog::newest_first).unwrap_or_default() {
                let time = log_view::time_of_day(
                    entry.time.hour(),
                    entry.time.minute(),
                    entry.time.second(),
                    entry.time.subsec_nanosecond(),
                );
                log_view::entry(ui, &time, entry.severity, &entry.text());
            }
        });
            });

        if missed_acknowledged {
            self.views[i].notices.missed_sends.dismiss(missed);
        }
    }

    /// The lifecycle button pair (listener's control row): [Start channel /
    /// Apply & Restart / Retry channel] [Stop channel], both always present
    /// at the shared control size; the Start side's label/enabled state is
    /// the pure [`start_button`] decision. Start, Retry, and Apply & Restart
    /// are all the same deferred action — `start_connection` stops any
    /// current runner, applies the drafts (interface + messages), and starts.
    fn show_lifecycle_buttons(
        &mut self,
        ui: &mut egui::Ui,
        i: usize,
        running: bool,
        drift: bool,
        has_error: bool,
    ) {
        // Matches listener's CONTROL_BUTTON_SIZE so the two detail panes
        // read identically; text wider than the min grows the button.
        const SIZE: egui::Vec2 = egui::vec2(96.0, 32.0);
        // A running channel with drift needs the same full draft validation
        // as a stopped channel. Keep the reasons here so the button state and
        // its disabled tooltip are derived from one result.
        let blockers = if running && !drift {
            Vec::new()
        } else {
            super::widgets::start_blockers_analyzed(
                &self.conn_drafts[i],
                &self.sched_drafts[i],
                &self.message_analysis[i],
            )
        };
        let can_start = blockers.is_empty();
        let (label, enabled) = start_button(running, has_error, drift, can_start);
        ui.horizontal(|ui| {
            let mut btn = ui.add_enabled(enabled, egui::Button::new(label).min_size(SIZE));
            if !enabled && (!running || drift) {
                // The disabled hover must chain off the same Response as the
                // add, or egui won't show it.
                let tip = blockers.join("\n");
                btn = btn.on_disabled_hover_text(if tip.is_empty() {
                    "Add a valid message first".to_string()
                } else {
                    tip
                });
            }
            if label == "Apply & Restart" && enabled {
                btn = btn.on_hover(&Hover::new(
                    "Stops sending, applies your changes to the interface and messages, and \
                     starts again.\n\n\
                     A change to the interface alone can also be applied while the channel runs, \
                     by pressing Enter in the field you changed.",
                ));
            }
            if btn.clicked() {
                self.deferred.start = Some(i);
            }
            if ui
                .add_enabled(running, egui::Button::new("Stop channel").min_size(SIZE))
                .clicked()
            {
                self.deferred.stop = Some(i);
            }
        });
    }

    fn show_channel_body(&mut self, ui: &mut egui::Ui, i: usize, running: bool) {
        // A serial channel's control lines belong to the port the runner has
        // open: the last reading while the channel runs (ADR-070), and the
        // flow control the runner confirmed, not the draft's, to word RTS.
        let editor_id = serial_editor_id(self.sup.channel_id(i));
        let live = live_lines(
            running,
            self.sup.telemetry_ref(i).and_then(|t| t.control_lines),
        );
        let rts_wording = rts_by_flow(self.sup.applied_run_config(i).map(|run| &run.interface));
        // "Configure interface" — the shared section title in both apps
        // (listener's Configure section uses the same words). Stays a plain
        // collapsing section — it does NOT auto-collapse on run (you often
        // want the interface params visible while a channel is live).
        // Default open; the user's expand/collapse choice persists via the
        // stable id_salt.
        let edit = egui::CollapsingHeader::new("Configure interface")
            .id_salt(("conn_section", i))
            .default_open(true)
            .show(ui, |ui| {
                let interface_result = match self.conn_drafts[i].kind() {
                    // Each kind gets its own push_id namespace so the very
                    // different widget trees produced by Serial and UDP can't
                    // shift each other's auto-ids across egui's two layout passes.
                    ConnKind::Serial => {
                        ui.push_id("serial_body", |ui| {
                            show_serial_fields(
                                ui,
                                editor_id,
                                &mut self.conn_drafts[i],
                                self.serial_ports.as_deref(),
                                live,
                                rts_wording,
                            )
                        })
                        .inner
                    }
                    ConnKind::Udp => {
                        ui.push_id("udp_body", |ui| {
                            show_udp_fields(
                                ui,
                                &mut self.conn_drafts[i],
                                self.local_addresses.as_deref(),
                            )
                        })
                        .inner
                    }
                };

                // No timer control and no timer preview here (ADR-047). The
                // policy is derived from the shortest active interval and its
                // outcome is the same either way, so a line stating it would
                // read the same on every look. The diagnostics card reports
                // which policy a *running* channel actually got.
                ui.add_space(6.0);
                let mut utc_aligned =
                    self.conn_drafts[i].cadence_alignment == CadenceAlignment::UtcPhase;
                if ui
                    .checkbox(&mut utc_aligned, "Align sends to UTC interval boundaries")
                    .on_hover(
                        &ALIGNMENT_TOOLTIP
                            .clone()
                            .with_paragraph("A change takes effect after Apply & Restart."),
                    )
                    .changed()
                {
                    self.conn_drafts[i].cadence_alignment = if utc_aligned {
                        CadenceAlignment::UtcPhase
                    } else {
                        CadenceAlignment::Immediate
                    };
                    self.dirty = true;
                }
                interface_result
            })
            .body_returned
            .unwrap_or_default();
        if edit.changed {
            self.deferred.apply.push(i);
        }
        if edit.edited {
            self.dirty = true;
        }
        if edit.refresh_ports {
            self.deferred.refresh_ports = true;
        }
        if edit.refresh_addresses {
            self.deferred.refresh_addresses = true;
        }
        if let Some(click) = edit.click {
            let (line, high) = output_request(click);
            // Undeliverable commands surface in the channel's banner, as the
            // interval changes below do.
            let _ = self.sup.set_output(i, line, high);
        }

        ui.separator();
        // Owned (the schedule section takes `&mut self` state alongside it),
        // but clone only the counts Vec, not the whole telemetry struct.
        let per_message_counts = self
            .sup
            .telemetry_ref(i)
            .map(|t| t.per_message_counts.clone())
            .unwrap_or_default();
        // Each message's state comes from the run, not from the draft: the
        // interval in effect is the one the runner confirmed (TD-9).
        let phase = self.sup.phase(i);
        let applied = self.sup.applied_run_config(i);
        let message_states: Vec<MessageState> = (0..self.sched_drafts[i].len())
            .map(|index| {
                let interval = applied
                    .and_then(|run| run.messages.get(index))
                    .map(|message| message.interval_ms);
                message_state(phase, interval)
            })
            .collect();
        let interval_changes = show_schedule_section(
            ui,
            &mut self.sched_drafts[i],
            &mut self.message_analysis[i],
            &mut self.dirty,
            &per_message_counts,
            &message_states,
        );
        // A channel still waiting to open restarts its open with the new
        // interval instead (ADR-080 correction), once however many changed.
        if !interval_changes.is_empty() && !self.sup.takes_live_changes(i) {
            self.restart_unopened(i);
        }
        for (msg_index, interval_ms) in interval_changes {
            // An edit that is not a change to the same message of the run
            // keeps the edit for Apply & Restart (TD-1).
            let live = self.sup.takes_live_changes(i)
                && self.sup.applied_run_config(i).is_some_and(|run| {
                    super::is_live_interval_change(
                        self.message_analysis.get(i).map(Vec::as_slice),
                        &run.messages,
                        msg_index,
                        interval_ms,
                    )
                });
            if live {
                // Undeliverable changes surface in the channel telemetry.
                let _ = self.sup.set_interval(i, msg_index, interval_ms);
            }
        }
    }
}

/// The status word, with the reason a channel restarted its open for an
/// edit (ADR-080) on the same line, so the row keeps its height. The note
/// goes once the channel opens or stops.
fn restart_note(restarted: &mut bool, phase: ChannelPhase, word: String) -> String {
    if matches!(phase, ChannelPhase::Running | ChannelPhase::Stopped) {
        *restarted = false;
    }
    if *restarted {
        format!("{word} \u{00B7} restarted to use the new settings")
    } else {
        word
    }
}

// ── Inline message editor ─────────────────────────────────────────────────────

fn show_schedule_section(
    ui: &mut egui::Ui,
    entries: &mut Vec<ScheduleDraft>,
    analyses: &mut Vec<MessageAnalysisCache>,
    dirty: &mut bool,
    per_message_counts: &[u64],
    message_states: &[MessageState],
) -> Vec<(usize, u64)> {
    let mut to_remove: Option<usize> = None;
    let mut add_one = false;
    // Message indices whose interval was committed this frame, with the new value.
    let mut interval_changes: Vec<(usize, u64)> = Vec::new();

    // Sent totals and drop counts live in the detail header now; this
    // header is just the section title. `id_salt` keeps the persistent
    // open/closed state stable when the message count changes the label.
    // (The old stacked-card layout auto-collapsed this section on
    // Start; in the detail pane there's room, so the section just
    // honours whatever the user last chose.)
    analyses.resize_with(entries.len(), MessageAnalysisCache::default);
    let n = entries.len();
    let header = if n == 0 {
        "Configure messages — (none)".to_string()
    } else {
        format!(
            "Configure messages — {n} message{}",
            if n == 1 { "" } else { "s" }
        )
    };
    egui::CollapsingHeader::new(header)
        .id_salt("messages_section")
        .default_open(true)
        .show(ui, |ui| {
            for (i, entry) in entries.iter_mut().enumerate() {
                let analysis_cache = &mut analyses[i];
                ui.push_id(i, |ui| {
                    ui.group(|ui| {
                        let mut content_changed = false;
                        ui.horizontal(|ui| {
                            ui.strong(format!("Message {}", i + 1));
                            ui.separator();
                            let before_kind = entry.payload_kind;
                            ui.radio_value(&mut entry.payload_kind, PayloadKind::Nmea, "NMEA");
                            ui.radio_value(&mut entry.payload_kind, PayloadKind::Ascii, "ASCII");
                            ui.radio_value(&mut entry.payload_kind, PayloadKind::Utf8, "UTF-8");
                            ui.radio_value(&mut entry.payload_kind, PayloadKind::Utf16, "UTF-16");
                            ui.radio_value(&mut entry.payload_kind, PayloadKind::Hex, "Hex");
                            content_changed |= entry.payload_kind != before_kind;
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if entry.pending_remove {
                                    // Confirm step: ✓ commits, ✕ cancels. The
                                    // confirm button is tinted red so the
                                    // destructive choice is the visually heavy
                                    // one rather than the bare-X-shape default.
                                    if ui
                                        .small_button("Cancel")
                                        .on_hover_text("Keep this message")
                                        .clicked()
                                    {
                                        entry.pending_remove = false;
                                    }
                                    // The one red both apps use for destructive
                                    // and faulted, so "this discards something"
                                    // never arrives in a second shade.
                                    let palette = wiredata_ui::palette::active(ui);
                                    let confirm = egui::Button::new(
                                        egui::RichText::new("Remove")
                                            .color(egui::Color32::WHITE)
                                            .strong(),
                                    )
                                    .fill(palette.fault);
                                    if ui
                                        .add(confirm)
                                        .on_hover_text("Permanently remove this message")
                                        .clicked()
                                    {
                                        to_remove = Some(i);
                                    }
                                    ui.label(wiredata_ui::diagnostics::attention_text(
                                        ui,
                                        "Remove this message?",
                                        wiredata_ui::diagnostics::SignalTone::Warning,
                                        None,
                                    ));
                                } else if ui
                                    .button(egui::RichText::new("\u{00D7}").size(18.0).strong())
                                    .on_hover_text("Remove this message")
                                    .clicked()
                                {
                                    entry.pending_remove = true;
                                }
                            });
                        });

                        // Per-kind Grid id so each payload variant lives in its
                        // own egui id namespace. Without this, switching kinds
                        // makes the layout's widget set change shape inside the
                        // same Grid — and any auto-derived id whose position
                        // shifts triggers "id changed between passes" warnings
                        // on the next layout pass.
                        let grid_id = match entry.payload_kind {
                            PayloadKind::Hex => "message_grid_hex",
                            PayloadKind::Utf8 => "message_grid_utf8",
                            PayloadKind::Utf16 => "message_grid_utf16",
                            PayloadKind::Ascii => "message_grid_ascii",
                            PayloadKind::Nmea => "message_grid_nmea",
                        };
                        egui::Grid::new(grid_id)
                            .num_columns(2)
                            .spacing([8.0, 4.0])
                            .show(ui, |ui| {
                                // Each box is outlined while Start's
                                // reasons name it (ADR-087).
                                let refused = analysis_cache
                                    .analysis
                                    .as_ref()
                                    .map(|analysis| message_refusals(i, entry, analysis))
                                    .unwrap_or_default();
                                content_changed |= show_payload_fields(
                                    ui,
                                    entry,
                                    analysis_cache.analysis.as_ref(),
                                    &MessageRefused {
                                        refused: &refused,
                                        idx: i,
                                    },
                                );

                                let bad_interval = refused.get(Field::Interval(i));
                                ui.label("Interval (ms)");
                                let interval_resp = red_bordered(
                                    ui,
                                    bad_interval.is_some(),
                                    bad_interval.as_deref().unwrap_or_default(),
                                    |ui| {
                                        ui.add(
                                            egui::TextEdit::singleline(&mut entry.interval_ms)
                                                .id_salt("interval_ms")
                                                .desired_width(80.0),
                                        )
                                    },
                                );
                                content_changed |= interval_resp.changed();
                                ui.end_row();
                                if interval_resp.lost_focus() {
                                    if let Ok(ms) = entry.interval_ms.parse::<u64>() {
                                        interval_changes.push((i, ms));
                                    }
                                }
                            });

                        ui.horizontal(|ui| {
                            content_changed |= show_timestamp_editor(ui, entry);
                            ui.separator();
                            content_changed |= show_checksum_editor(ui, entry);
                        });

                        if content_changed {
                            entry.mark_changed();
                            *dirty = true;
                            // The outlines were decided before the edit:
                            // draw again so they follow it (ADR-087).
                            ui.ctx().request_repaint();
                        }
                        let analysis = analysis_cache.refresh(entry);
                        show_message_preview(ui, analysis);

                        let sent = per_message_counts.get(i).copied().unwrap_or(0);
                        let state = message_states.get(i).copied().unwrap_or(MessageState::Idle);
                        show_message_status(ui, state, sent);
                    });
                });
                ui.add_space(4.0);
            }
            if ui.small_button("+ Add Message").clicked() {
                add_one = true;
            }
        });

    if let Some(i) = to_remove {
        entries.remove(i);
        analyses.remove(i);
        *dirty = true;
    }
    if add_one {
        entries.push(ScheduleDraft::default());
        analyses.push(MessageAnalysisCache::default());
        *dirty = true;
    }

    interval_changes
}

/// Render the payload-format fields for one message into the surrounding grid.
/// Each `PayloadKind` arm has its own renderer below.
/// A message's refused boxes, and the message's index their [`Field`]s carry.
struct MessageRefused<'a> {
    refused: &'a Refusals,
    idx: usize,
}

fn show_payload_fields(
    ui: &mut egui::Ui,
    entry: &mut ScheduleDraft,
    analysis: Option<&MessageDraftAnalysis>,
    refused: &MessageRefused,
) -> bool {
    match entry.payload_kind {
        PayloadKind::Hex => show_hex_payload(ui, entry, refused),
        PayloadKind::Utf8 => show_utf8_payload(ui, entry, refused),
        PayloadKind::Utf16 => show_utf16_payload(ui, entry, refused),
        PayloadKind::Ascii => show_ascii_payload(ui, entry, analysis, refused),
        PayloadKind::Nmea => show_nmea_payload(ui, entry, refused),
    }
}

/// Fill a grid cell's known row height while placing its contents at the top.
/// egui grids otherwise center every cell vertically, which is undesirable for
/// the multiline text rows.
fn top_aligned_grid_cell<R>(
    ui: &mut egui::Ui,
    height: f32,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    ui.scope_builder(
        egui::UiBuilder::new().layout(egui::Layout::left_to_right(egui::Align::Min)),
        |ui| {
            ui.set_min_height(height);
            add_contents(ui)
        },
    )
    .inner
}

fn show_hex_payload(
    ui: &mut egui::Ui,
    entry: &mut ScheduleDraft,
    refused: &MessageRefused,
) -> bool {
    let bad_hex = refused.refused.get(Field::Hex(refused.idx));
    ui.label("Data (hex)");
    let response = red_bordered(
        ui,
        bad_hex.is_some(),
        bad_hex.as_deref().unwrap_or_default(),
        |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut UppercaseHex(&mut entry.hex_data))
                    .id_salt("payload_hex")
                    .desired_width(360.0)
                    .hint_text("DE AD BE EF"),
            )
        },
    );
    ui.end_row();
    response.changed()
}

/// A message's text box, outlined while Start refuses its text (ADR-087).
fn refused_text(
    ui: &mut egui::Ui,
    refused: &MessageRefused,
    add: impl FnOnce(&mut egui::Ui) -> egui::Response,
) -> egui::Response {
    let bad = refused.refused.get(Field::Text(refused.idx));
    red_bordered(ui, bad.is_some(), bad.as_deref().unwrap_or_default(), add)
}

fn show_utf8_payload(
    ui: &mut egui::Ui,
    entry: &mut ScheduleDraft,
    refused: &MessageRefused,
) -> bool {
    let row_height = message_editor_max_height(ui, &entry.utf8_text);
    top_aligned_grid_cell(ui, row_height, |ui| ui.label("Text"));
    let changed = top_aligned_grid_cell(ui, row_height, |ui| {
        let edited = refused_text(ui, refused, |ui| {
            marker_aware_text_edit(
                ui,
                &mut entry.utf8_text,
                "payload_utf8",
                None,
                300.0,
                "Unicode text",
            )
        })
        .changed();
        let inserted = show_insert_byte_button(
            ui,
            &mut entry.utf8_text,
            &mut entry.insert_byte_hex,
            "payload_utf8",
        );
        edited || inserted
    });
    ui.end_row();
    changed
}

fn show_utf16_payload(
    ui: &mut egui::Ui,
    entry: &mut ScheduleDraft,
    refused: &MessageRefused,
) -> bool {
    let row_height = message_editor_max_height(ui, &entry.utf16_text);
    top_aligned_grid_cell(ui, row_height, |ui| ui.label("Text"));
    let text_changed = top_aligned_grid_cell(ui, row_height, |ui| {
        // Two editor modes, chosen by `Allow raw bytes`:
        //   off — plain Unicode editor (what you see is what gets
        //         encoded). Insert Code Unit inserts the decoded
        //         glyph (4 hex → one char).
        //   on  — marker-aware editor + Insert Byte button. Insert
        //         Code Unit inserts marker pairs with byte order
        //         applied.
        let mut changed = if entry.utf16_allow_raw_bytes {
            let edited = refused_text(ui, refused, |ui| {
                marker_aware_text_edit(
                    ui,
                    &mut entry.utf16_text,
                    "payload_utf16",
                    None,
                    300.0,
                    "Unicode text",
                )
            })
            .changed();
            let inserted = show_insert_byte_button(
                ui,
                &mut entry.utf16_text,
                &mut entry.insert_byte_hex,
                "payload_utf16",
            );
            edited || inserted
        } else {
            refused_text(ui, refused, |ui| {
                plain_text_edit_with_cursor(
                    ui,
                    &mut entry.utf16_text,
                    "payload_utf16",
                    300.0,
                    "Unicode text",
                )
            })
            .changed()
        };
        changed |= show_insert_unit_button(
            ui,
            &mut entry.utf16_text,
            &mut entry.insert_byte_hex,
            "payload_utf16",
            entry.utf16_big_endian,
            entry.utf16_allow_raw_bytes,
        );
        changed
    });
    ui.end_row();
    let before_options = (
        entry.utf16_big_endian,
        entry.utf16_bom,
        entry.utf16_allow_raw_bytes,
    );
    ui.label("Byte order");
    ui.horizontal(|ui| {
        ui.radio_value(&mut entry.utf16_big_endian, true, "Big-endian");
        ui.radio_value(&mut entry.utf16_big_endian, false, "Little-endian");
        ui.separator();
        ui.checkbox(&mut entry.utf16_bom, "BOM");
        ui.separator();
        ui.checkbox(&mut entry.utf16_allow_raw_bytes, "Allow raw bytes")
            .on_hover(&Hover::new(
                "Treats ‹XX› in the text as one raw byte.\n\n\
                 This lets you send bytes that are not valid UTF-16, to test how a receiver \
                 copes. When it is off, ‹ and › are ordinary characters.",
            ));
    });
    ui.end_row();
    text_changed
        || before_options
            != (
                entry.utf16_big_endian,
                entry.utf16_bom,
                entry.utf16_allow_raw_bytes,
            )
}

fn show_ascii_payload(
    ui: &mut egui::Ui,
    entry: &mut ScheduleDraft,
    analysis: Option<&MessageDraftAnalysis>,
    refused: &MessageRefused,
) -> bool {
    let row_height = message_editor_max_height(ui, &entry.ascii_text);
    top_aligned_grid_cell(ui, row_height, |ui| ui.label("Text"));
    let text_changed = top_aligned_grid_cell(ui, row_height, |ui| {
        let code_page = entry.ascii_code_page;
        let edited = refused_text(ui, refused, |ui| {
            marker_aware_text_edit(
                ui,
                &mut entry.ascii_text,
                "payload_ascii",
                Some(code_page),
                300.0,
                "text",
            )
        })
        .changed();
        let inserted = show_insert_byte_button(
            ui,
            &mut entry.ascii_text,
            &mut entry.insert_byte_hex,
            "payload_ascii",
        );
        edited || inserted
    });
    ui.end_row();
    let code_page_before = entry.ascii_code_page;
    ui.label("Code page");
    ui.horizontal(|ui| {
        egui::ComboBox::from_id_salt("code_page")
            .selected_text(code_page_label(entry.ascii_code_page))
            .show_ui(ui, |ui| {
                for cp in [
                    crate::core::message::CodePage::Iso8859_1,
                    crate::core::message::CodePage::Windows1252,
                    crate::core::message::CodePage::Cp437,
                    crate::core::message::CodePage::MacRoman,
                ] {
                    ui.selectable_value(&mut entry.ascii_code_page, cp, code_page_label(cp));
                }
            });
        if let Some(summary) = analysis.and_then(|analysis| analysis.replacements.as_ref()) {
            let characters = summary
                .characters
                .iter()
                .map(|c| format!("'{c}' (U+{:04X})", *c as u32))
                .collect::<Vec<_>>()
                .join(", ");
            wiredata_ui::diagnostics::attention_label(
                ui,
                &format!("{} replaced with ?; use UTF-8", summary.count),
                wiredata_ui::diagnostics::SignalTone::Warning,
            )
            .on_hover(&Hover::from(format!(
                "{} has no code for: {characters}.\n\n\
                 Each one will be sent as '?' (0x3F). To send them, switch the message Format to \
                 UTF-8 (recommended) or UTF-16, or insert the exact bytes you want.",
                code_page_label(entry.ascii_code_page)
            )));
        }
    });
    ui.end_row();
    text_changed || entry.ascii_code_page != code_page_before
}

fn show_nmea_payload(
    ui: &mut egui::Ui,
    entry: &mut ScheduleDraft,
    refused: &MessageRefused,
) -> bool {
    let mut changed = false;
    let bad_talker = refused.refused.get(Field::NmeaTalker(refused.idx));
    let bad_sentence = refused.refused.get(Field::NmeaSentence(refused.idx));
    ui.label("Talker / Sentence");
    ui.horizontal(|ui| {
        let r = red_bordered(
            ui,
            bad_talker.is_some(),
            bad_talker.as_deref().unwrap_or_default(),
            |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut entry.nmea_talker)
                        .id_salt("payload_nmea_talker")
                        .desired_width(40.0)
                        .hint_text("GP"),
                )
            },
        );
        if r.changed() {
            entry.nmea_talker = entry.nmea_talker.to_ascii_uppercase();
            changed = true;
        }
        ui.menu_button("v", |ui| {
            changed |= show_filtered_picker(
                ui,
                "filter by code or description",
                &mut entry.nmea_talker_filter,
                nmea0183::talker_id::ALL_WITH_DESC,
                &mut entry.nmea_talker,
            );
        });
        ui.separator();
        let r = red_bordered(
            ui,
            bad_sentence.is_some(),
            bad_sentence.as_deref().unwrap_or_default(),
            |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut entry.nmea_sentence_type)
                        .id_salt("payload_nmea_sentence")
                        .desired_width(50.0)
                        .hint_text("GGA"),
                )
            },
        );
        if r.changed() {
            entry.nmea_sentence_type = entry.nmea_sentence_type.to_ascii_uppercase();
            prefill_nmea_fields(entry);
            changed = true;
        }
        ui.menu_button("v", |ui| {
            if show_filtered_picker(
                ui,
                "filter by code or description",
                &mut entry.nmea_sentence_filter,
                nmea0183::sentence_type::ALL_WITH_DESC,
                &mut entry.nmea_sentence_type,
            ) {
                prefill_nmea_fields(entry);
                changed = true;
            }
        });
        ui.separator();
        ui.label("NMEA checksum:").on_hover(&Hover::new(
            "The *XX checksum at the end of an NMEA sentence.\n\n\
             It is part of the sentence itself. The Message checksum option below is separate: \
             it adds an outer checksum after the whole message, timestamp and NMEA checksum \
             included.",
        ));
        let checksum_before = entry.nmea_checksum_mode;
        ui.radio_value(
            &mut entry.nmea_checksum_mode,
            NmeaChecksumMode::Correct,
            "include",
        );
        ui.radio_value(
            &mut entry.nmea_checksum_mode,
            NmeaChecksumMode::Omit,
            "omit",
        );
        ui.radio_value(
            &mut entry.nmea_checksum_mode,
            NmeaChecksumMode::Wrong,
            "wrong",
        );
        changed |= entry.nmea_checksum_mode != checksum_before;
    });
    ui.end_row();

    let sentence_type = nmea0183::SentenceType::from(entry.nmea_sentence_type.as_str());
    let time_fields = sentence_type.time_fields();
    let supports_live_time = !time_fields.is_empty();
    ui.label("Time fields");
    ui.horizontal(|ui| {
        let live_before = entry.nmea_live_time;
        let live_response = ui.add_enabled(
            supports_live_time || entry.nmea_live_time,
            egui::Checkbox::new(&mut entry.nmea_live_time, "Live time (UTC)"),
        );
        if supports_live_time {
            let fields = time_fields
                .iter()
                .map(|(index, kind)| format!("field {}: {}", index + 1, kind.label()))
                .collect::<Vec<_>>()
                .join(", ");
            live_response.on_hover(&Hover::from(format!(
                "Fills in the current UTC time at every send: {fields}.\n\n\
                 Values you type are kept in the profile but replaced on the wire. If the \
                 sentence has too few fields, more are added so that every time field exists."
            )));
        } else {
            live_response
                .on_hover_text("No live UTC field positions are defined for this sentence type.");
        }
        changed |= entry.nmea_live_time != live_before;

        let millis_before = entry.nmea_live_millis;
        ui.add_enabled(
            supports_live_time && entry.nmea_live_time,
            egui::Checkbox::new(&mut entry.nmea_live_millis, "Milliseconds"),
        )
        .on_hover_text("Use hhmmss.sss instead of hhmmss for live UTC time fields.");
        changed |= entry.nmea_live_millis != millis_before;

        if entry.nmea_live_time && !supports_live_time {
            wiredata_ui::diagnostics::attention_label(
                ui,
                "Unsupported sentence type",
                wiredata_ui::diagnostics::SignalTone::Fault,
            )
            .on_hover_text("Turn Live time off or choose a sentence with defined UTC fields.");
        }
    });
    ui.end_row();

    ui.label("Fields");
    let fields_r = ui.add(
        egui::TextEdit::singleline(&mut entry.nmea_fields)
            .id_salt("payload_nmea_fields")
            .desired_width(360.0)
            .hint_text("comma-separated, e.g. 123519,4807.038,N,01131.000,E"),
    );
    if fields_r.changed() {
        // User edited by hand — protect Fields from being overwritten
        // by future auto-fills on sentence-type changes.
        entry.nmea_fields_autofilled = false;
        changed = true;
    }
    ui.end_row();
    changed
}

/// Example comma-separated field values for common NMEA sentence types.
/// Returned with no trailing `*XX` (the checksum is added downstream).
/// Used to auto-fill the Fields box when the user picks a sentence type
/// and the Fields box is currently empty — so brand-new messages start
/// from a realistic sample rather than a blank.
fn nmea_example_fields(sentence: &str) -> Option<&'static str> {
    match sentence {
        "GGA" => Some("123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,"),
        "RMC" => Some("220516,A,5133.82,N,00042.24,W,173.8,231.8,130694,004.2,W"),
        "VTG" => Some("054.7,T,034.4,M,005.5,N,010.2,K"),
        "GLL" => Some("4916.45,N,12311.12,W,225444,A"),
        "GSA" => Some("A,3,19,28,14,18,27,22,31,39,,,,,1.7,1.0,1.3"),
        "GSV" => Some("2,1,08,01,40,083,46,02,17,308,41,12,07,344,39,14,22,228,45"),
        "GNS" => Some("122310.2,3722.425671,N,12258.856215,W,DA,15,0.9,1005.543,6.5,5.2,23"),
        "HDT" => Some("123.4,T"),
        "HDM" => Some("123.4,M"),
        "HDG" => Some("123.4,1.2,E,2.0,W"),
        "THS" => Some("123.4,A"),
        "ROT" => Some("35.6,A"),
        "ZDA" => Some("201530.00,04,07,2002,00,00"),
        "VHW" => Some("123.4,T,123.4,M,1.0,N,1.852,K"),
        "VBW" => Some("11.0,01.0,A,12.0,02.0,A"),
        "VLW" => Some("12345.6,N,123.4,N"),
        "DBT" => Some("5.0,f,1.5,M,0.8,F"),
        "DBK" => Some("5.0,f,1.5,M,0.8,F"),
        "DBS" => Some("5.0,f,1.5,M,0.8,F"),
        "DPT" => Some("3.4,0.5"),
        "MTW" => Some("17.9,C"),
        "MWV" => Some("019.0,R,15.5,N,A"),
        "MWD" => Some("019.0,T,021.0,M,015.5,N,007.97,M"),
        "MDA" => Some("30.12,I,1.02,B,17.9,C,,,53,,,,019.0,T,021.0,M,15.5,N,007.97,M"),
        "XDR" => Some("C,17.9,C,TEMP1"),
        "RSA" => Some("0.5,A,,V"),
        "RPM" => Some("S,1,1000.0,5.0,A"),
        "APB" => Some("A,A,0.10,R,N,V,V,011.0,T,DEST,011.0,T,011.0,T"),
        "BOD" => Some("097.0,T,103.2,M,POINTB,POINTA"),
        "XTE" => Some("A,A,0.10,R,N"),
        "GBS" => Some("125027,1.2,1.3,3.2,12,0.04,-0.3,7.5"),
        "GST" => Some("172814.0,0.006,0.023,0.020,273.6,0.023,0.020,0.031"),
        // Proprietary — pair with talker P. PASHR (Ashtech attitude):
        // hhmmss.ss,heading,T,roll,pitch,heave,roll_acc,pitch_acc,heading_acc,quality
        "ASHR" => Some("123519.00,123.45,T,1.23,-0.50,0.10,0.020,0.020,0.025,1"),
        // PRDID (Teledyne RDI): pitch,roll,heading — has no checksum.
        "RDID" => Some("-1.23,2.34,123.45"),
        _ => None,
    }
}

/// Pre-fill `entry.nmea_fields` with a sample for the current sentence
/// type when it's safe to do so:
///
/// - The Fields box is empty, OR
/// - The Fields box was previously auto-filled and the user hasn't edited
///   it since (`nmea_fields_autofilled == true`).
///
/// Anything the user has typed by hand is left alone.
fn prefill_nmea_fields(entry: &mut ScheduleDraft) {
    let safe_to_overwrite = entry.nmea_fields.is_empty() || entry.nmea_fields_autofilled;
    if !safe_to_overwrite {
        return;
    }
    if let Some(example) = nmea_example_fields(&entry.nmea_sentence_type) {
        entry.nmea_fields = example.to_string();
        entry.nmea_fields_autofilled = true;
    } else if entry.nmea_fields_autofilled {
        // No example for this new sentence type. Clear any stale auto-fill
        // from the previous sentence type — keeping it would confuse the
        // user. (Leave user-typed content alone, which is why we only do
        // this when the autofilled flag is set.)
        entry.nmea_fields.clear();
        entry.nmea_fields_autofilled = false;
    }
}

/// Filterable, scrollable popup body used for the NMEA Talker and Sentence
/// pickers. Renders a small TextEdit at the top, then a scrollable list of
/// `(code, description)` rows. The filter is case-insensitive and matches
/// against BOTH the code and the description, so typing "depth" narrows the
/// sentence list to DBK/DBS/DBT/DPT etc. Clicking a row commits the code
/// into `selected` and closes the popup.
fn show_filtered_picker(
    ui: &mut egui::Ui,
    hint: &str,
    filter: &mut String,
    options: &[(&'static str, &'static str)],
    selected: &mut String,
) -> bool {
    // Pin the popup so the Talker and Sentence pickers look the same and
    // so the (often long) descriptions don't keep widening it.
    ui.set_min_width(360.0);
    let r = ui.add(
        egui::TextEdit::singleline(filter)
            .desired_width(340.0)
            .hint_text(hint),
    );
    r.request_focus();
    let needle = filter.to_ascii_lowercase();
    let mut changed = false;
    egui::ScrollArea::vertical()
        .min_scrolled_height(300.0)
        .max_height(300.0)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // Empty-selection row, always at the top — lets the user
            // clear a previously-picked value without retyping or
            // closing the popup. Skipped when the filter is active so
            // it doesn't visually compete with real matches.
            if needle.is_empty()
                && ui
                    .button(egui::RichText::new("(empty — clear selection)").italics())
                    .clicked()
            {
                selected.clear();
                filter.clear();
                changed = true;
                ui.close();
            }
            for (code, desc) in options {
                let matches = needle.is_empty()
                    || code.to_ascii_lowercase().contains(&needle)
                    || desc.to_ascii_lowercase().contains(&needle);
                if matches && ui.button(format!("{code}  —  {desc}")).clicked() {
                    *selected = (*code).to_string();
                    filter.clear();
                    changed = true;
                    ui.close();
                }
            }
        });
    changed
}

/// Render the read-only "this is what would be sent" preview row.
///
/// The revision-keyed [`MessageDraftAnalysis`] owns conversion, compilation,
/// and fixed-time rendering. This widget only applies theme-dependent styling,
/// so unchanged long messages do no wire-format work during repaints.
///
/// Bytes are shown as text (lossy UTF-8) for payload types that are text
/// at heart (Utf8 / Ascii / NMEA) and as space-separated hex for the
/// binary types (Hex / Utf16), to avoid the U+FFFD-tofu we'd otherwise
/// get for non-UTF-8 bytes.
fn show_message_preview(ui: &mut egui::Ui, analysis: &MessageDraftAnalysis) {
    ui.horizontal(|ui| {
        ui.label("Wire bytes:").on_hover(&Hover::new(
            "The exact bytes this message would put on the wire.\n\n\
             They are shown in the view that suits the format: text for text formats, hex for \
             the others. A timestamp uses a fixed time here so the preview does not keep \
             changing; a real send uses the current time.",
        ));
        let preview: egui::WidgetText = match &analysis.preview {
            MessagePreview::Ascii {
                bytes,
                code_page,
                replacement_wire_offsets,
            } => preview_ascii_layout_job(ui, bytes, *code_page, replacement_wire_offsets).into(),
            MessagePreview::Text(text) | MessagePreview::Hex(text) => {
                egui::RichText::new(text).monospace().into()
            }
            MessagePreview::Invalid(error) => wiredata_ui::diagnostics::attention_text(
                ui,
                &format!("Invalid: {error}"),
                wiredata_ui::diagnostics::SignalTone::Fault,
                Some(egui::TextStyle::Monospace.resolve(ui.style())),
            )
            .into(),
            MessagePreview::Incomplete => egui::RichText::new("(message is incomplete)")
                .monospace()
                .into(),
        };
        ui.label(preview);
    });
}

/// How strongly the message status strip is tinted by its state accent. Enough
/// to read as a strip rather than another row of widgets, light enough that the
/// theme's body text stays the most legible thing on it.
pub(super) const STATUS_STRIP_TINT_ALPHA: u8 = 46;

/// What one message is doing, as its status strip says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MessageState {
    /// The channel's interface is open and the message fires on its interval.
    Active,
    /// The channel runs, but the message's interval is 0, so it never fires.
    Dormant,
    /// The channel is on, but its interface has not opened yet.
    WaitingToOpen,
    /// The channel runs, but the message is not in the run: it was added
    /// since the start, and Apply & Restart sends it.
    NotInRun,
    /// The channel is stopped; the count is the last value seen.
    Idle,
}

impl MessageState {
    fn word(self) -> &'static str {
        match self {
            Self::Active => "Active",
            Self::Dormant => "Dormant",
            Self::WaitingToOpen => "Waiting to open",
            Self::NotInRun => "Not in this run",
            Self::Idle => "Idle",
        }
    }
}

/// A message's state from its channel's phase and the interval the run
/// confirmed for it, `None` when the run has no such message. A message
/// with interval 0 read "Active" with the running dot, though it never
/// fires and the per-message table calls it dormant; so did every message
/// of a channel still waiting to open (TD-9).
pub(super) fn message_state(phase: ChannelPhase, interval_ms: Option<u64>) -> MessageState {
    match phase {
        ChannelPhase::Stopped => MessageState::Idle,
        ChannelPhase::WaitingForPrevious | ChannelPhase::Opening | ChannelPhase::Retrying => {
            MessageState::WaitingToOpen
        }
        ChannelPhase::Running => match interval_ms {
            None => MessageState::NotInRun,
            Some(0) => MessageState::Dormant,
            Some(_) => MessageState::Active,
        },
    }
}

/// Per-message status line at the bottom of each message group: a coloured
/// state dot, the state in words, and the message's local-acceptance count.
fn show_message_status(ui: &mut egui::Ui, state: MessageState, sent: u64) {
    // Footer bar: separator above to split it from the message body, then
    // a tinted Frame so the "Active / Sent: N" line reads as a status
    // strip rather than just another row of widgets. Inner margin
    // matches the channel-summary chrome so all the framed bits in the
    // GUI feel like the same component.
    ui.add_space(2.0);
    ui.separator();
    let palette = wiredata_ui::palette::active(ui);
    let (glyph, dot_color) = match state {
        MessageState::Active => (wiredata_ui::glyphs::RUNNING, palette.running),
        MessageState::WaitingToOpen | MessageState::NotInRun => {
            (wiredata_ui::glyphs::RECONNECTING, palette.warning)
        }
        MessageState::Dormant => (wiredata_ui::glyphs::LINE_LOW, palette.idle),
        MessageState::Idle => (wiredata_ui::glyphs::STOPPED, palette.idle),
    };
    let state = state.word();
    // Tinted strip behind the status line. Blending the same accent into the
    // panel gives a deep green on dark and a pale one on light without naming
    // four background colors that would drift the moment the accent changed —
    // and the label text keeps the theme's body colour, so it stays legible.
    let bg = wiredata_ui::palette::tint(ui, dot_color, STATUS_STRIP_TINT_ALPHA);
    egui::Frame::default()
        .fill(bg)
        .corner_radius(egui::CornerRadius::same(3))
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                // The state's own glyph at the size of every status glyph,
                // so the shape says it as well as the colour (ADR-085).
                wiredata_ui::glyphs::paint_glyph(
                    ui,
                    glyph,
                    wiredata_ui::glyphs::glyph_size(glyph),
                    dot_color,
                );
                ui.label(egui::RichText::new(state).strong());
                ui.separator();
                ui.label(
                    egui::RichText::new(format!("Sent: {sent}"))
                        .strong()
                        .monospace(),
                )
                .on_hover(&SENT_MEANING_TOOLTIP);
            });
        });
}

/// Render the per-message timestamp toggles.
///
/// No inner separator between the `Timestamp` checkbox and its
/// sub-toggles — visual grouping comes from the parent horizontal. The
/// only `ui.separator()` at this nesting level is the one *between* the
/// timestamp group and the message-checksum group, so the hierarchy reads
/// "groups are separated; within a group is just spacing".
fn show_timestamp_editor(ui: &mut egui::Ui, entry: &mut ScheduleDraft) -> bool {
    let before = (
        entry.timestamp_enabled,
        entry.ts_date,
        entry.ts_millis,
        entry.ts_timezone,
        entry.ts_utc,
    );
    ui.horizontal(|ui| {
        ui.checkbox(&mut entry.timestamp_enabled, "Timestamp");
        if entry.timestamp_enabled {
            ui.checkbox(&mut entry.ts_date, "Date");
            ui.checkbox(&mut entry.ts_millis, "Milliseconds");
            ui.checkbox(&mut entry.ts_utc, "UTC").on_hover(&Hover::new(
                "Writes the timestamp in UTC instead of the computer's local time.\n\n\
                 With this off, the timestamp is the time the computer's clock shows. \
                 On a computer set to UTC, as a ship's often is, the two are the same.",
            ));
            ui.checkbox(&mut entry.ts_timezone, "Zone")
                .on_hover(&Hover::new(
                    "Ends the timestamp with the zone it is in.\n\n\
                 That is Z when UTC is on, and otherwise the computer's offset from \
                 UTC, such as -05:00.\n\n\
                 Without it, whoever reads the timestamp cannot tell which zone it is in.",
                ));
        }
    });
    before
        != (
            entry.timestamp_enabled,
            entry.ts_date,
            entry.ts_millis,
            entry.ts_timezone,
            entry.ts_utc,
        )
}

/// Render the per-message checksum controls. See [`show_timestamp_editor`]
/// for the separator hierarchy rationale.
fn show_checksum_editor(ui: &mut egui::Ui, entry: &mut ScheduleDraft) -> bool {
    use crate::core::message::ChecksumAlgorithm;
    let before = (
        entry.checksum_enabled,
        entry.checksum_algorithm,
        entry.checksum_wrong,
    );
    ui.horizontal(|ui| {
        ui.checkbox(&mut entry.checksum_enabled, "Message checksum")
            .on_hover(&Hover::new(
                "Adds a checksum after the complete message, timestamp and payload included.\n\n\
                 It is separate from any checksum inside the payload, such as NMEA's *XX, which \
                 is still sent.",
            ));
        if entry.checksum_enabled {
            egui::ComboBox::from_id_salt("checksum_algorithm")
                .selected_text(checksum_label(entry.checksum_algorithm))
                .show_ui(ui, |ui| {
                    for algo in [
                        ChecksumAlgorithm::Xor,
                        ChecksumAlgorithm::Crc8,
                        ChecksumAlgorithm::Crc16Kermit,
                        ChecksumAlgorithm::Crc16Modbus,
                        ChecksumAlgorithm::Crc32,
                    ] {
                        ui.selectable_value(
                            &mut entry.checksum_algorithm,
                            algo,
                            checksum_label(algo),
                        );
                    }
                });
            ui.checkbox(&mut entry.checksum_wrong, "Intentionally wrong");
        }
    });
    before
        != (
            entry.checksum_enabled,
            entry.checksum_algorithm,
            entry.checksum_wrong,
        )
}

/// The hint under a UDP channel whose local port could not be bound, and
/// `None` for any other failure.
fn udp_bind_hint(open_failure: bool, kind: ConnKind, error: &str) -> Option<&'static str> {
    (open_failure
        && kind == ConnKind::Udp
        && error.contains(crate::core::channel::UDP_BIND_CONTEXT))
    .then_some(wiredata_ui::format::UDP_BIND_HINT)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-080 correction: the restart note shows beside the status while
    /// the channel is not open, and goes once it opens or stops.
    #[test]
    fn the_restart_note_lasts_until_the_channel_opens_or_stops() {
        let mut restarted = true;
        let word = restart_note(
            &mut restarted,
            ChannelPhase::Retrying,
            "retrying in 3 s".into(),
        );
        assert_eq!(
            word,
            "retrying in 3 s \u{00B7} restarted to use the new settings"
        );
        assert_eq!(
            restart_note(&mut restarted, ChannelPhase::Running, "running".into()),
            "running"
        );
        assert!(!restarted);
        assert_eq!(
            restart_note(&mut restarted, ChannelPhase::Opening, "opening".into()),
            "opening",
            "an earlier restart's note does not come back"
        );
        let mut restarted = true;
        restart_note(&mut restarted, ChannelPhase::Stopped, "stopped".into());
        assert!(!restarted);
    }

    /// ADR-086: the Name box opens only for a stopped channel.
    #[test]
    fn only_a_stopped_channel_can_be_renamed() {
        assert!(renamable(ChannelPhase::Stopped));
        for phase in [
            ChannelPhase::WaitingForPrevious,
            ChannelPhase::Opening,
            ChannelPhase::Retrying,
            ChannelPhase::Running,
        ] {
            assert!(!renamable(phase), "{phase:?}");
        }
    }

    /// TD-9: only a message that will fire reads "Active".
    #[test]
    fn a_message_says_whether_it_will_fire() {
        assert_eq!(
            message_state(ChannelPhase::Running, Some(100)),
            MessageState::Active
        );
        assert_eq!(
            message_state(ChannelPhase::Running, Some(0)),
            MessageState::Dormant
        );
        assert_eq!(
            message_state(ChannelPhase::Running, None),
            MessageState::NotInRun
        );
        for phase in [
            ChannelPhase::Opening,
            ChannelPhase::Retrying,
            ChannelPhase::WaitingForPrevious,
        ] {
            assert_eq!(message_state(phase, Some(100)), MessageState::WaitingToOpen);
        }
        assert_eq!(
            message_state(ChannelPhase::Stopped, Some(100)),
            MessageState::Idle
        );
    }

    use crate::gui::draft::ConnKind;

    /// The hint follows a failed open whose error is the bind of the local
    /// port, and nothing else.
    #[test]
    fn a_refused_bind_gets_the_hint_and_other_failures_do_not() {
        let refused = format!(
            "{}: Only one usage of each socket address is permitted.",
            crate::core::channel::UDP_BIND_CONTEXT
        );
        assert_eq!(
            udp_bind_hint(true, ConnKind::Udp, &refused),
            Some(wiredata_ui::format::UDP_BIND_HINT)
        );
        assert_eq!(
            udp_bind_hint(true, ConnKind::Udp, "joining the group"),
            None
        );
        assert_eq!(
            udp_bind_hint(false, ConnKind::Udp, &refused),
            None,
            "not an open"
        );
        assert_eq!(
            udp_bind_hint(true, ConnKind::Serial, &refused),
            None,
            "not UDP"
        );
    }

    #[test]
    fn multiline_grid_cells_share_the_same_top_edge() {
        let mut measured_tops = None;
        egui::__run_test_ui(|ui| {
            egui::Grid::new("top_aligned_grid_test")
                .num_columns(2)
                .show(ui, |ui| {
                    let label = top_aligned_grid_cell(ui, 80.0, |ui| ui.label("Text"));
                    let editor = top_aligned_grid_cell(ui, 80.0, |ui| {
                        ui.allocate_response(egui::vec2(300.0, 60.0), egui::Sense::hover())
                    });
                    ui.end_row();
                    measured_tops = Some((label.rect.top(), editor.rect.top()));
                });
        });

        let (label_top, editor_top) = measured_tops.expect("grid contents should be measured");
        assert!(
            (label_top - editor_top).abs() <= 0.5,
            "label top {label_top} did not align with editor top {editor_top}"
        );
    }
}
