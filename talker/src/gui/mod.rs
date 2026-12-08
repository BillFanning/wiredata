mod channels;
mod detail;
mod diagnostics;
mod display;
mod draft;
mod notice;
mod placement;
mod view;
mod widgets;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::Context as _;
use egui::{Align, Layout, ScrollArea};
use wiredata_telemetry::RollingRate;
use wiredata_ui::diagnostics::{attention_callout, SignalTone};
use wiredata_ui::selection;

use crate::core::{
    channel::{
        AddressList, ChannelConfig, ChannelId, ChannelProblem, InterfaceConfig, LocalAddress,
        PortList, PreparedRun,
    },
    logging::{
        FileLogConfig, FileLogState, FileLogToggle, GuiLogHealth, LogEvent, LogFolderOpener,
        LogFolderState, LogLevel, LogLevelHandle, LoggingConfig,
    },
    message::{code_page_replacements, CodePage, CodePageReplacementSummary, MessageConfig},
    profile::Profile,
    runner,
    supervisor::TalkerSupervisor,
};

use draft::{ConnDraft, ConnKind, ScheduleDraft, UdpModeDraft};
use view::ChannelView;
use wiredata_ui::hover::{Hover, ShowHover};

// ── Entry point ───────────────────────────────────────────────────────────────

/// Detach the inherited console when going graphical. The `talker` binary is a
/// console-subsystem app so the headless CLI works when launched from a
/// terminal; the cost is that a double-click into the GUI leaves a console
/// window behind. Freeing it here removes that window. `talker-gui.exe` never
/// allocates one in the first place. No-op off Windows.
#[cfg(windows)]
fn detach_console() {
    // SAFETY: `FreeConsole` takes no arguments and is always safe to call; it
    // simply detaches the process from its console if it has one.
    unsafe {
        let _ = windows_sys::Win32::System::Console::FreeConsole();
    }
}

#[cfg(not(windows))]
fn detach_console() {}

/// Launch the graphical interface.
///
/// **Shared GUI-startup funnel (two-binary invariant — see
/// `src/bin/talker-gui.rs`).** Both GUI entry points route through here: the
/// `talker-gui` (windows-subsystem) binary and `talker.exe`'s `--gui` path.
/// Put ALL GUI startup (console detach, logging, window options) in this
/// function so the two binaries stay identical — never in either `main`.
///
/// `profile_dir` is the folder `--profile-dir` names; `None` uses the
/// default profile folder.
pub fn run(initial_profile: Option<PathBuf>, profile_dir: Option<PathBuf>) -> anyhow::Result<()> {
    let profile_dir = profile_dir.or_else(crate::core::profile::default_dir);
    detach_console(); // drop the double-click console before the window opens

    // Windows 11 would otherwise ignore the high-rate timer request while
    // the window is minimized — the usual state of a long soak (ADR-017).
    crate::core::timing::keep_timer_resolution_when_minimized();
    let (log_tx, log_rx) = crossbeam_channel::bounded::<LogEvent>(GUI_LOG_QUEUE_CAP);
    // `logging` stays in scope until `run_native` returns so the
    // file-appender worker guards aren't dropped early. The reload
    // handle is cloned out for the GUI's log-level ComboBox.
    let logging = crate::core::logging::init(&LoggingConfig::default(), Some(log_tx))
        .context("initializing logging")?;
    let level_handle = logging.level_handle();
    let file_log = logging
        .file_log_toggle()
        .context("GUI file-log control was not installed")?;
    let gui_log_health = logging
        .gui_log_health()
        .context("GUI pane-log health was not installed")?;

    let options = eframe::NativeOptions {
        // Opens where it was when it closed (ADR-084), from talker's own
        // record, applied before the window exists, so it does not jump.
        viewport: placement::restore(
            egui::ViewportBuilder::default()
                .with_icon(window_icon())
                .with_inner_size([1100.0, 740.0])
                .with_min_inner_size([640.0, 480.0]),
        ),
        // eframe's own restore of the window's geometry comes after the
        // window is shown, which made it jump on every launch (ADR-016), so
        // it stays off; `placement` restores it instead. Zoom is egui's own
        // `zoom_factor`, persisted with egui memory.
        persist_window: false,
        ..Default::default()
    };
    let result = eframe::run_native(
        APP_ID,
        options,
        Box::new(move |cc| {
            Ok(Box::new(TalkerApp::new(
                log_rx,
                ProfileStart {
                    file: initial_profile,
                    folder: profile_dir,
                },
                &cc.egui_ctx,
                cc.storage,
                level_handle,
                file_log,
                gui_log_health,
            )))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"));
    if let Err(error) = &result {
        report_startup_failure("Talker", error, None);
    }
    result
}

/// The window could not start. A windows-subsystem program has no stderr,
/// and the GUI detaches the console a launch from a shell had, so an error
/// returned from here was printed nowhere: a double-click opened nothing and
/// said nothing (XC-2). It is logged and shown in a native dialog instead.
pub(crate) fn report_startup_failure(program: &str, error: &anyhow::Error, hint: Option<&str>) {
    tracing::error!("{program} could not open its window: {error:#}");
    let mut text = format!("{program} could not open its window.\n\n{error:#}");
    if let Some(hint) = hint {
        text.push_str("\n\n");
        text.push_str(hint);
    }
    let _ = rfd::MessageDialog::new()
        .set_title(format!("{program} did not start"))
        .set_description(text)
        .set_level(rfd::MessageLevel::Error)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

/// The name eframe keys talker's storage on.
const APP_ID: &str = "Talker";

// ── App ───────────────────────────────────────────────────────────────────────

// The status-queue bound moved into core with the supervisor (ADR-019); the
// detail header's performance readouts still reference it via this path.
pub(crate) use crate::core::supervisor::STATUS_QUEUE_CAP;

/// Talker's window icon (listener ADR-085), drawn by
/// `assets/icons/make_icons.py`; `build.rs` embeds the same image in each
/// `.exe`.
const ICON_PNG: &[u8] = include_bytes!("../../../assets/icons/talker.png");

/// The window icon. An image that does not decode leaves the window without
/// an icon rather than with egui's: eframe shows none for an empty
/// `IconData`. A test decodes it, so this is only a guard.
fn window_icon() -> std::sync::Arc<egui::IconData> {
    std::sync::Arc::new(eframe::icon_data::from_png_bytes(ICON_PNG).unwrap_or_default())
}

/// eframe-storage key for the newline-joined recent-profiles list.
const RECENT_PROFILES_KEY: &str = "recent_profiles";
/// How many entries the Profile menu's Recent section keeps.
const MAX_RECENT_PROFILES: usize = 8;

/// The window's profile at start: the file to open, if any, and the
/// profile folder its dialogs open in.
struct ProfileStart {
    file: Option<PathBuf>,
    folder: Option<PathBuf>,
}

/// Where the Load and Save As dialogs open: beside the open profile, or
/// else in the profile folder, so a profile saved from a new window lands
/// where `talker --profile <NAME>` finds it (spec §3.2).
fn dialog_folder(open_profile: Option<&Path>, profile_dir: Option<&Path>) -> Option<PathBuf> {
    open_profile
        .and_then(Path::parent)
        .filter(|parent| !parent.as_os_str().is_empty())
        .or(profile_dir)
        .map(Path::to_path_buf)
}
/// Bounded handoff from tracing call sites to the on-screen Log pane. A full
/// queue never blocks application work and is reported through `GuiLogHealth`.
const GUI_LOG_QUEUE_CAP: usize = 512;
/// Maximum log entries formatted into pane rows in one frame. Producers can
/// refill the bounded queue while it is being drained, so the queue bound alone
/// would not bound UI-thread work.
const GUI_LOG_DRAIN_PER_FRAME: usize = GUI_LOG_QUEUE_CAP;
/// One chronological, all-severity history backs the GUI Log pane. Visibility
/// switches filter this retained set; they do not reserve per-level capacity.
const LOG_HISTORY_CAP: usize = 2_000;

/// All-or-none draft → profile conversion, **index-preserving**: any channel
/// or message that cannot convert aborts the whole flush with human-readable
/// reasons, so `profile.channels[i]` always corresponds to `conn_drafts[i]`.
/// Free function (not a method) so it is unit-testable without a `TalkerApp`.
fn drafts_to_channels(
    conn_drafts: &[ConnDraft],
    sched_drafts: &[Vec<ScheduleDraft>],
) -> Result<Vec<ChannelConfig>, Vec<String>> {
    let mut channels = Vec::with_capacity(conn_drafts.len());
    let mut problems = Vec::new();
    for (i, draft) in conn_drafts.iter().enumerate() {
        let label = if draft.name.is_empty() {
            format!("Channel {}", i + 1)
        } else {
            format!("Channel {} (\u{201C}{}\u{201D})", i + 1, draft.name)
        };
        let drafts = sched_drafts.get(i).map(Vec::as_slice).unwrap_or(&[]);
        let interface = draft.to_config();
        if interface.is_none() {
            // Name each field, as the Start hover does, rather than one
            // generic line that hid the rest of the channel's problems.
            let whys = widgets::interface_blockers(draft);
            if whys.is_empty() {
                // A field the hover does not check; never pass silently.
                problems.push(format!(
                    "{label}: interface configuration is incomplete or invalid"
                ));
            }
            problems.extend(whys.iter().map(|why| format!("{label}: {why}")));
        }
        let mut messages = Vec::new();
        let mut complete = true;
        for (m, d) in drafts.iter().enumerate() {
            match d.to_message_config() {
                Ok(mc) => messages.push(mc),
                Err(why) => {
                    problems.push(format!("{label}, message {}: {why}", m + 1));
                    complete = false;
                }
            }
        }
        let Some(interface) = interface else {
            // The core's check needs an interface; its one rule about the
            // messages alone is said in its words here.
            if drafts.is_empty() {
                problems.push(format!("{label}: {}", ChannelProblem::NoMessages));
            }
            continue;
        };
        let mut cfg = ChannelConfig::new(interface, messages);
        cfg.name = draft.name.clone();
        cfg.cadence_alignment = draft.cadence_alignment;
        // The core's own check, so Save refuses what the CLI would: a channel
        // with no messages was saved, then refused at the CLI (TG-7). Only
        // when every message converted, so their numbers still line up.
        if complete {
            problems.extend(
                cfg.problems()
                    .iter()
                    .map(|problem| format!("{label}: {problem}")),
            );
        }
        channels.push(cfg);
    }
    if problems.is_empty() {
        Ok(channels)
    } else {
        Err(problems)
    }
}

/// A loaded profile after every fallible read, parse, conversion, and payload
/// validation has completed. Building this is side-effect free with respect to
/// the active workspace, so the GUI can replace runners only after it exists.
struct PreparedProfileLoad {
    profile: Profile,
    conn_drafts: Vec<ConnDraft>,
    sched_drafts: Vec<Vec<ScheduleDraft>>,
}

enum MessagePreview {
    Incomplete,
    Invalid(String),
    Text(String),
    Hex(String),
    Ascii {
        bytes: Vec<u8>,
        code_page: CodePage,
        replacement_wire_offsets: Vec<usize>,
    },
}

/// Everything derived from one message draft that was previously rebuilt in
/// several widgets every repaint. One content revision performs one conversion,
/// one compile, and one fixed-time preview render; all consumers borrow it.
struct MessageDraftAnalysis {
    config: Option<MessageConfig>,
    validation_error: Option<String>,
    /// Exact wire length from the one fixed-time preview render. Dynamic
    /// fields are fixed-width, so capacity preflight can reuse it without
    /// rendering or cloning the message on every frame.
    wire_len: Option<usize>,
    replacements: Option<CodePageReplacementSummary>,
    preview: MessagePreview,
}

impl MessageDraftAnalysis {
    fn build(draft: &ScheduleDraft) -> Self {
        use std::fmt::Write as _;

        let replacements = (draft.payload_kind == draft::PayloadKind::Ascii)
            .then(|| code_page_replacements(&draft.ascii_text, draft.ascii_code_page))
            .flatten();
        let Ok(config) = draft.to_message_config() else {
            return Self {
                config: None,
                validation_error: None,
                wire_len: None,
                replacements,
                preview: MessagePreview::Incomplete,
            };
        };

        let reference =
            jiff::Timestamp::from_second(1_704_110_400).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
        match config.compile() {
            Ok(compiled) => {
                let timestamp_len = config
                    .timestamp
                    .as_ref()
                    .map(|timestamp| timestamp.format(reference).len())
                    .unwrap_or(0);
                let bytes = compiled.render_at(reference);
                let wire_len = bytes.len();
                let preview = match draft.payload_kind {
                    draft::PayloadKind::Ascii => MessagePreview::Ascii {
                        replacement_wire_offsets: replacements
                            .as_ref()
                            .map(|summary| {
                                summary
                                    .payload_offsets
                                    .iter()
                                    .map(|offset| timestamp_len + offset)
                                    .collect()
                            })
                            .unwrap_or_default(),
                        bytes,
                        code_page: draft.ascii_code_page,
                    },
                    draft::PayloadKind::Utf8 | draft::PayloadKind::Nmea => {
                        MessagePreview::Text(widgets::preview_text(&bytes))
                    }
                    draft::PayloadKind::Hex | draft::PayloadKind::Utf16 => {
                        let mut text = String::with_capacity(bytes.len().saturating_mul(3));
                        for (index, byte) in bytes.iter().enumerate() {
                            if index > 0 {
                                text.push(' ');
                            }
                            let _ = write!(text, "{byte:02X}");
                        }
                        MessagePreview::Hex(text)
                    }
                };
                Self {
                    config: Some(config),
                    validation_error: None,
                    wire_len: Some(wire_len),
                    replacements,
                    preview,
                }
            }
            Err(error) => {
                let error = format!("{error:#}");
                Self {
                    config: Some(config),
                    validation_error: Some(error.clone()),
                    wire_len: None,
                    replacements,
                    preview: MessagePreview::Invalid(error),
                }
            }
        }
    }
}

#[derive(Default)]
struct MessageAnalysisCache {
    revision: Option<u64>,
    analysis: Option<MessageDraftAnalysis>,
    #[cfg(test)]
    rebuilds: usize,
}

impl MessageAnalysisCache {
    fn refresh(&mut self, draft: &ScheduleDraft) -> &MessageDraftAnalysis {
        if self.revision != Some(draft.revision()) {
            self.analysis = Some(MessageDraftAnalysis::build(draft));
            self.revision = Some(draft.revision());
            #[cfg(test)]
            {
                self.rebuilds += 1;
            }
        }
        self.analysis
            .as_ref()
            .expect("assigned above whenever the revision was recorded")
    }
}

fn analyzed_messages_match(
    analyses: Option<&[MessageAnalysisCache]>,
    target: &[MessageConfig],
) -> bool {
    let Some(analyses) = analyses else {
        return false;
    };
    analyses.len() == target.len()
        && analyses.iter().zip(target).all(|(cached, target)| {
            cached
                .analysis
                .as_ref()
                .and_then(|a| a.config.as_ref())
                .is_some_and(|config| config == target)
        })
}

/// Whether an interval committed in message `index`'s box goes to the
/// running channel at once (TD-1). Only when the value differs from the
/// interval the run has for that message, and the drafts line up with the
/// run message for message apart from their intervals. The command names a
/// message by position, so after a message was added or removed in the
/// editor it retuned another message; and an unchanged value re-phased the
/// message, moving its next send with nothing recorded as late. Anything
/// else waits for Apply & Restart.
fn is_live_interval_change(
    analyses: Option<&[MessageAnalysisCache]>,
    applied: &[MessageConfig],
    index: usize,
    interval_ms: u64,
) -> bool {
    let Some(analyses) = analyses else {
        return false;
    };
    let Some(running) = applied.get(index) else {
        return false;
    };
    running.interval_ms != interval_ms
        && analyses.len() == applied.len()
        && analyses.iter().zip(applied).all(|(cached, running)| {
            cached
                .analysis
                .as_ref()
                .and_then(|a| a.config.as_ref())
                .is_some_and(|config| {
                    MessageConfig {
                        interval_ms: running.interval_ms,
                        ..config.clone()
                    } == *running
                })
        })
}

fn prepare_profile_load(path: &Path) -> anyhow::Result<PreparedProfileLoad> {
    let mut profile = Profile::load(path)?;
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        profile.name = stem.to_string();
    }
    profile
        .validate()
        .with_context(|| format!("validating profile '{}'", profile.name))?;

    let conn_drafts: Vec<_> = profile
        .channels
        .iter()
        .map(|channel| {
            let mut draft = ConnDraft::from(&channel.interface);
            draft.name = channel.name.clone();
            draft.cadence_alignment = channel.cadence_alignment;
            draft
        })
        .collect();
    let sched_drafts: Vec<Vec<_>> = profile
        .channels
        .iter()
        .map(|channel| channel.messages.iter().map(ScheduleDraft::from).collect())
        .collect();

    let rebuilt = drafts_to_channels(&conn_drafts, &sched_drafts).map_err(|problems| {
        anyhow::anyhow!(
            "loaded profile cannot be represented by the GUI:\n{}",
            problems.join("\n")
        )
    })?;
    anyhow::ensure!(
        rebuilt == profile.channels,
        "loaded profile cannot be represented by the GUI without changing it"
    );

    Ok(PreparedProfileLoad {
        profile,
        conn_drafts,
        sched_drafts,
    })
}

/// A fully built replacement run, through the core's one check
/// ([`PreparedRun::new`]). Building it is pure draft preflight: it performs no
/// I/O and does not mutate supervisor state, so a failure cannot disturb an
/// already-running channel.
fn prepare_channel_run(conn: &ConnDraft, drafts: &[ScheduleDraft]) -> anyhow::Result<PreparedRun> {
    let interface = conn
        .to_config()
        .context("interface configuration is incomplete or invalid")?;
    let messages = drafts
        .iter()
        .enumerate()
        .map(|(i, draft)| {
            draft
                .to_message_config()
                .map_err(|why| anyhow::anyhow!("message {}: {why}", i + 1))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut channel = ChannelConfig::new(interface, messages);
    channel.cadence_alignment = conn.cadence_alignment;
    PreparedRun::new(channel).map_err(|problems| {
        anyhow::anyhow!(
            "{}",
            problems
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        )
    })
}

/// Replace one supervisor slot only after its complete candidate run has
/// compiled. This ordering is the safety boundary: every error return occurs
/// before [`TalkerSupervisor::start`] can stop or reset the existing runner.
fn replace_channel_run(
    supervisor: &mut TalkerSupervisor,
    index: usize,
    label: String,
    conn: &ConnDraft,
    drafts: &[ScheduleDraft],
) -> anyhow::Result<()> {
    let prepared = prepare_channel_run(conn, drafts)?;
    supervisor.start(index, label, prepared);
    Ok(())
}

struct TalkerApp {
    /// Cross-thread repaint coalescer shared with channel runners and the pane,
    /// file, and folder logging observers. N notifications between frames cost
    /// **one** winit wake (see `wiredata_ui::repaint`). Re-armed at the top of
    /// each frame, before the inbox drains.
    repaint: std::sync::Arc<wiredata_ui::repaint::RepaintCoalescer>,
    profile: Profile,
    profile_path: Option<PathBuf>,
    /// The profile folder the dialogs open in when no profile is open:
    /// `--profile-dir`, else the default (spec §3.2). `None` when the
    /// platform has no config folder.
    profile_dir: Option<PathBuf>,
    dirty: bool,
    conn_drafts: Vec<ConnDraft>,
    sched_drafts: Vec<Vec<ScheduleDraft>>,
    /// Revision-keyed compile/validation/preview results, shape-matched to
    /// `sched_drafts`. This keeps long message text off unchanged repaint paths.
    message_analysis: Vec<Vec<MessageAnalysisCache>>,
    /// The channel collection (ADR-019): runner threads, command/status
    /// channels, draining buckets, and per-channel telemetry all live in
    /// core's supervisor — the GUI keeps only view-state and reads
    /// [`TalkerSupervisor::telemetry`] when rendering.
    sup: TalkerSupervisor,
    log_rx: crossbeam_channel::Receiver<LogEvent>,
    /// Buffered log lines paired with their level. The level (not a
    /// baked colour) is stored so the log re-colours live when the
    /// theme is toggled — see [`level_color`].
    log_lines: Vec<(String, tracing::Level)>,
    log_level: LogLevel,
    log_level_handle: LogLevelHandle,
    /// Per-channel GUI view state — Output buffer, acknowledged warnings, and
    /// rate estimator — indexed by slot position. One vector rather than one
    /// per field, so no lifecycle path can update some and forget the rest;
    /// see [`view`] for the bug that argued for it.
    views: Vec<ChannelView>,
    last_title: String,
    /// The serial ports last listed, `None` until the first list arrives.
    serial_ports: Option<Vec<String>>,
    /// Lists the serial ports on a helper thread, never on this one.
    port_list: PortList,
    /// The read count of the list in `serial_ports`.
    port_list_seen: u64,
    /// This computer's network addresses, for the multicast interface
    /// choice; `None` until the first list arrives.
    local_addresses: Option<Vec<LocalAddress>>,
    /// Lists the network addresses on a helper thread, never on this one.
    address_list: AddressList,
    /// The read count of the list in `local_addresses`.
    address_list_seen: u64,
    /// `true` = dark theme, `false` = light. Persisted; toggled from
    /// the top-bar sun/moon button next to the zoom control.
    dark_mode: bool,
    /// Index of the channel shown in the detail pane. `None` only when
    /// there are no channels.
    selected: Option<usize>,
    /// Whether the channel list is collapsed to the thin status strip.
    channels_collapsed: bool,
    /// Per-channel log-event tallies for the channel-list rows, keyed by the
    /// slot's stable [`ChannelId`] (ADR-020) — a positional Vec misrouted a
    /// running runner's events after a channel above it was removed.
    log_counts: HashMap<ChannelId, LogCounts>,
    /// Per-severity display filters for the retained log panel. These never
    /// change what the recording threshold admits to the pane or file.
    log_visibility: LogVisibility,
    /// Session-cumulative loss at the independent bounded GUI-pane transport.
    gui_log_health: GuiLogHealth,
    /// Runtime GUI file destination. The worker behind this handle owns every
    /// open/write/flush/close operation.
    file_log: FileLogToggle,
    file_log_state: FileLogState,
    file_log_config: Option<FileLogConfig>,
    /// Independent helper for creating/opening the fixed GUI log directory.
    /// It never shares the UI or file-writer thread.
    log_folder: LogFolderOpener,
    log_folder_state: LogFolderState,
    /// Recently loaded/saved profile paths, most recent first (max
    /// [`MAX_RECENT_PROFILES`]); persisted via eframe storage.
    recent_profiles: Vec<PathBuf>,
    /// A pending "remove this channel?" confirmation; `Some(index)` while
    /// the modal is up.
    /// The channel a Remove confirmation is open for, by its stable id: a
    /// position goes stale when the list changes under the open dialog, and
    /// removing by it panicked or removed another channel (TG-1).
    confirm_remove: Option<ChannelId>,
    /// Where the window is, saved with the rest of the GUI state (ADR-084).
    placement: wiredata_ui::placement::PlacementWatch,
    /// Mutations that the channel-card render loop has requested. Drained at
    /// the END of each frame (after egui's layout passes complete) — never
    /// mid-frame — so the state changes can't cause widgets to appear,
    /// disappear, or change identity between egui's first and second layout
    /// passes (which trips the "Widget rect changed id between passes" warn).
    deferred: DeferredActions,
}

#[derive(Default)]
struct DeferredActions {
    apply: Vec<usize>,
    /// Switch the detail pane to this channel (from a list-row click).
    select: Option<usize>,
    start: Option<usize>,
    stop: Option<usize>,
    start_all: bool,
    stop_all: bool,
    /// By stable id, resolved when the removal is carried out (TG-1).
    remove: Option<ChannelId>,
    /// Add a channel of this kind (from the list header's `+ Add` menu).
    add_channel: Option<ConnKind>,
    refresh_ports: bool,
    refresh_addresses: bool,
}

/// Per-channel tallies of log events attributed via the structured
/// `channel` tracing field (see `LogEvent::channel`), shown on the
/// channel-list rows. Reset when the channel starts, like the send counts.
#[derive(Clone, Copy, Default)]
struct LogCounts {
    info: u32,
    warn: u32,
    error: u32,
}

impl LogCounts {
    fn record(&mut self, level: tracing::Level) {
        match level {
            tracing::Level::ERROR => self.error = self.error.saturating_add(1),
            tracing::Level::WARN => self.warn = self.warn.saturating_add(1),
            tracing::Level::INFO => self.info = self.info.saturating_add(1),
            // Channel cards report technician-facing signal. Diagnostic detail
            // remains in the global log and must not inflate the INFO badge.
            tracing::Level::DEBUG | tracing::Level::TRACE => {}
        }
    }
}

#[derive(Clone, Copy)]
struct LogVisibility {
    trace: bool,
    debug: bool,
    info: bool,
    warn: bool,
    error: bool,
}

impl Default for LogVisibility {
    fn default() -> Self {
        // This preserves the old panel behavior: every admitted event was
        // visible until the reader hid its severity group.
        Self {
            trace: true,
            debug: true,
            info: true,
            warn: true,
            error: true,
        }
    }
}

impl LogVisibility {
    fn includes(self, level: tracing::Level) -> bool {
        match level {
            tracing::Level::TRACE => self.trace,
            tracing::Level::DEBUG => self.debug,
            tracing::Level::INFO => self.info,
            tracing::Level::WARN => self.warn,
            tracing::Level::ERROR => self.error,
        }
    }
}

fn trim_log_history(lines: &mut Vec<(String, tracing::Level)>) {
    if lines.len() > LOG_HISTORY_CAP {
        lines.drain(..lines.len() - LOG_HISTORY_CAP);
    }
}

/// Lightweight bounded throughput estimator for a channel. Deltas from the
/// cumulative locally accepted message/byte totals feed two shared
/// [`wiredata_telemetry::RollingRate`] meters, so the displayed rate is a true
/// rolling five-second average that decays to zero during a quiet period.
#[derive(Clone, Copy)]
struct RateTracker {
    last_total: u64,
    last_bytes: u64,
    messages: RollingRate,
    bytes: RollingRate,
    per_sec: f32,
    bytes_per_sec: f32,
}

impl RateTracker {
    fn new() -> Self {
        Self::with_epoch(Instant::now())
    }

    fn with_epoch(epoch: Instant) -> Self {
        Self {
            last_total: 0,
            last_bytes: 0,
            messages: RollingRate::new(epoch),
            bytes: RollingRate::new(epoch),
            per_sec: 0.0,
            bytes_per_sec: 0.0,
        }
    }

    fn reset_window(&mut self, now: Instant) {
        self.messages.reset(now);
        self.bytes.reset(now);
        self.per_sec = 0.0;
        self.bytes_per_sec = 0.0;
    }

    fn sample(&mut self, now: Instant, total: u64, bytes: u64, running: bool) {
        if !running {
            self.reset_window(now);
            self.last_total = total;
            self.last_bytes = bytes;
            return;
        }

        // A new run resets cumulative telemetry before its first UI sample.
        // If that first update already includes accepted messages, count them
        // from zero instead of losing them to saturating subtraction against
        // the preceding run's larger totals.
        if total < self.last_total || bytes < self.last_bytes {
            self.reset_window(now);
            self.last_total = 0;
            self.last_bytes = 0;
        }

        self.messages
            .record(now, total.saturating_sub(self.last_total));
        self.bytes
            .record(now, bytes.saturating_sub(self.last_bytes));
        self.last_total = total;
        self.last_bytes = bytes;
        self.per_sec = self.messages.rate_at(now) as f32;
        self.bytes_per_sec = self.bytes.rate_at(now) as f32;
    }
}

impl TalkerApp {
    fn new(
        log_rx: crossbeam_channel::Receiver<LogEvent>,
        profile_start: ProfileStart,
        ctx: &egui::Context,
        storage: Option<&dyn eframe::Storage>,
        log_level_handle: LogLevelHandle,
        file_log: FileLogToggle,
        gui_log_health: GuiLogHealth,
    ) -> Self {
        // Default to dark; persisted across runs. Stored as the string
        // "false" only when the user has switched to light.
        let dark_mode = storage
            .and_then(|s| s.get_string("dark_mode"))
            .map(|s| s != "false")
            .unwrap_or(true);
        // The shared wiredata look (ADR-016): font stack, both themes'
        // visuals, and the style tweaks come from `wiredata-ui`, so talker
        // and listener read as one product. Talker keeps its dark/light
        // toggle; `apply_theme` just picks which installed theme is active.
        wiredata_ui::install_chrome(ctx);
        apply_theme(ctx, dark_mode);
        let repaint = wiredata_ui::repaint::RepaintCoalescer::for_ctx(ctx.clone());
        {
            let repaint = std::sync::Arc::clone(&repaint);
            file_log.set_notify(std::sync::Arc::new(move || repaint.notify()));
        }
        {
            let repaint = std::sync::Arc::clone(&repaint);
            gui_log_health.set_notify(std::sync::Arc::new(move || repaint.notify()));
        }
        let log_folder = LogFolderOpener::default();
        {
            let repaint = std::sync::Arc::clone(&repaint);
            log_folder.set_notify(std::sync::Arc::new(move || repaint.notify()));
        }
        // Sampled lanes (ADR-018): the GUI's display cost stays constant
        // regardless of send rate; statuses wake the UI via the coalescer.
        let mut sup = TalkerSupervisor::new(runner::ObserverPolicy::sampled());
        {
            let r = std::sync::Arc::clone(&repaint);
            sup.set_notify(std::sync::Arc::new(move || r.notify()));
        }
        let file_log_state = file_log.state();
        let port_list = PortList::default();
        {
            let repaint = std::sync::Arc::clone(&repaint);
            port_list.set_notify(std::sync::Arc::new(move || repaint.notify()));
        }
        let address_list = AddressList::default();
        {
            let repaint = std::sync::Arc::clone(&repaint);
            address_list.set_notify(std::sync::Arc::new(move || repaint.notify()));
        }
        let mut app = Self {
            repaint,
            profile: Profile::default(),
            profile_path: None,
            profile_dir: profile_start.folder,
            dirty: false,
            conn_drafts: Vec::new(),
            sched_drafts: Vec::new(),
            message_analysis: Vec::new(),
            sup,
            log_rx,
            log_lines: Vec::new(),
            log_level: LogLevel::default(),
            log_level_handle,
            views: Vec::new(),
            last_title: String::new(),
            serial_ports: None,
            port_list,
            port_list_seen: 0,
            local_addresses: None,
            address_list,
            address_list_seen: 0,
            dark_mode,
            selected: None,
            channels_collapsed: false,
            log_counts: HashMap::new(),
            log_visibility: LogVisibility::default(),
            gui_log_health,
            file_log,
            file_log_state,
            file_log_config: crate::core::logging::default_log_dir().map(FileLogConfig::new),
            log_folder_state: log_folder.state(),
            log_folder,
            recent_profiles: storage
                .and_then(|s| s.get_string(RECENT_PROFILES_KEY))
                .map(|joined| {
                    joined
                        .lines()
                        .filter(|l| !l.is_empty())
                        .map(PathBuf::from)
                        .collect()
                })
                .unwrap_or_default(),
            confirm_remove: None,
            deferred: DeferredActions::default(),
            placement: wiredata_ui::placement::PlacementWatch::default(),
        };
        app.refresh_serial_ports();
        app.address_list.refresh();

        // The window opens with an empty profile (§3) unless the command line
        // names one; the profiles used recently are under Profile.
        if let Some(p) = profile_start.file {
            app.load_profile_from_path(&p);
        }

        app
    }

    fn is_connection_running(&self, i: usize) -> bool {
        self.sup.is_running(i)
    }

    fn can_start_connection(&self, i: usize) -> bool {
        !self.is_connection_running(i) && self.drafts_are_startable(i)
    }

    fn refresh_message_analysis(&mut self) {
        self.message_analysis
            .resize_with(self.sched_drafts.len(), Vec::new);
        for (drafts, caches) in self
            .sched_drafts
            .iter()
            .zip(self.message_analysis.iter_mut())
        {
            caches.resize_with(drafts.len(), MessageAnalysisCache::default);
            for (draft, cache) in drafts.iter().zip(caches.iter_mut()) {
                cache.refresh(draft);
            }
        }
    }

    /// Whether the current drafts form a complete, compilable candidate run.
    /// Unlike [`Self::can_start_connection`], this deliberately ignores the
    /// current lifecycle so it can also gate a running channel's replacement.
    fn drafts_are_startable(&self, i: usize) -> bool {
        let (Some(conn), Some(messages), Some(analyses)) = (
            self.conn_drafts.get(i),
            self.sched_drafts.get(i),
            self.message_analysis.get(i),
        ) else {
            return false;
        };
        // The lazy predicate: stops at the first blocker, formats nothing —
        // this runs for every channel on every frame via `can_start_any`.
        !widgets::any_start_blocker_analyzed(conn, messages, analyses)
    }

    fn can_start_any(&self) -> bool {
        (0..self.conn_drafts.len()).any(|i| self.can_start_connection(i))
    }

    /// Compare the draft for channel `i` against the applied config (what
    /// the talker thread is actually using). Returns `(interface_drift,
    /// run_drift)`:
    ///
    /// - `interface_drift`: the draft's interface params don't match the
    ///   applied interface. Can be applied live by pressing Enter (sends
    ///   `UpdateInterface` to the talker thread).
    /// - `run_drift`: the message list or Timing mode differs from the
    ///   applied run. Both require a stop+start; the scheduler and its wait
    ///   policy are fixed at channel start.
    fn detect_drift(&self, i: usize, draft_interface: Option<&InterfaceConfig>) -> (bool, bool) {
        let draft_cadence_alignment = self
            .conn_drafts
            .get(i)
            .map(|draft| draft.cadence_alignment)
            .unwrap_or_default();
        let analyses = self.message_analysis.get(i).map(Vec::as_slice);
        let messages_complete = analyses.is_some_and(|analyses| {
            analyses.iter().all(|cached| {
                cached
                    .analysis
                    .as_ref()
                    .is_some_and(|analysis| analysis.config.is_some())
            })
        });

        if self.sup.is_running(i) {
            // Interface and schedule are compared with what the channel was
            // started with: the runner-confirmed run once open, the start
            // request before. Before the open, comparing with nothing made
            // every draft read as pending, so Apply & Restart showed with no
            // edit made.
            let Some(started) = self.sup.started_run_config(i) else {
                return (draft_interface.is_some(), messages_complete);
            };
            return drift_from(started, draft_interface, analyses, draft_cadence_alignment);
        }

        // A stopped channel starts from its drafts, so nothing is pending
        // (TG-11).
        (false, false)
    }

    /// Ask for a fresh port list. It arrives on a later frame.
    fn refresh_serial_ports(&mut self) {
        self.port_list.refresh();
    }

    fn window_title(&self) -> String {
        // Profile name + dirty marker live next to the `Profile:`
        // text field in the top row — see `show_top_bar`. The title
        // bar is just the app identity.
        format!("Talker v{}", env!("CARGO_PKG_VERSION"))
    }

    // ── Profile actions ───────────────────────────────────────────────────────

    fn load_profile_from_path(&mut self, path: &Path) {
        // Complete every fallible operation before touching the active workspace.
        // A missing, malformed, or unrepresentable profile leaves healthy runners
        // and all current drafts exactly as they were.
        match prepare_profile_load(path) {
            Ok(prepared) => {
                let PreparedProfileLoad {
                    profile,
                    conn_drafts,
                    sched_drafts,
                } = prepared;
                let n = profile.channels.len();

                self.stop_all();
                self.conn_drafts = conn_drafts;
                self.sched_drafts = sched_drafts;
                self.message_analysis.clear();
                self.refresh_message_analysis();
                self.sup.resize_slots(0); // orphan any old runners, then size fresh
                self.sup.resize_slots(n);
                self.views = (0..n).map(|_| ChannelView::default()).collect();
                // Fresh slots minted fresh ids, so old entries are unreachable
                // — clear rather than leak them.
                self.log_counts.clear();
                self.confirm_remove = None;
                self.selected = if n > 0 { Some(0) } else { None };
                self.profile = profile;
                self.profile_path = Some(path.to_path_buf());
                self.push_recent(path);
                self.dirty = false;
                tracing::info!("profile '{}' loaded", self.profile.name);
            }
            Err(e) => tracing::error!("load failed: {e:#}"),
        }
    }

    fn confirm_discard(&self) -> bool {
        !self.dirty
            || rfd::MessageDialog::new()
                .set_title("Unsaved Changes")
                .set_description("Discard unsaved changes?")
                .set_buttons(rfd::MessageButtons::OkCancel)
                .show()
                == rfd::MessageDialogResult::Ok
    }

    /// Every per-channel collection is indexed by the same channel position, so
    /// they must all be the length the supervisor reports.
    ///
    /// The three profile-owned vectors are maintained by five lifecycle paths
    /// (new, load, add, remove, start) that each have to touch all of them, and
    /// one that falls out of step hands out another channel's drafts rather
    /// than panicking. Checked once a frame in debug builds, so a mismatch is
    /// loud where it happens rather than silent wherever it is read.
    #[cfg(debug_assertions)]
    fn debug_assert_channel_state_aligned(&self) {
        let n = self.sup.len();
        for (what, len) in [
            ("conn_drafts", self.conn_drafts.len()),
            ("sched_drafts", self.sched_drafts.len()),
            ("message_analysis", self.message_analysis.len()),
            ("views", self.views.len()),
        ] {
            debug_assert_eq!(len, n, "{what} is out of step with the supervisor's slots");
        }
    }

    #[cfg(not(debug_assertions))]
    fn debug_assert_channel_state_aligned(&self) {}

    fn new_profile(&mut self) {
        if !self.confirm_discard() {
            return;
        }
        self.stop_all();
        self.profile = Profile::default();
        self.profile_path = None;
        self.dirty = true;
        self.conn_drafts.clear();
        self.sched_drafts.clear();
        self.message_analysis.clear();
        self.sup.resize_slots(0);
        self.views.clear();
        self.log_counts.clear();
        self.confirm_remove = None;
        self.selected = None;
        tracing::info!("new profile");
    }

    /// Move `path` to the front of the recent-profiles list (deduplicated,
    /// capped at [`MAX_RECENT_PROFILES`]).
    fn push_recent(&mut self, path: &Path) {
        self.recent_profiles.retain(|p| p != path);
        self.recent_profiles.insert(0, path.to_path_buf());
        self.recent_profiles.truncate(MAX_RECENT_PROFILES);
    }

    fn load_profile_dialog(&mut self) {
        if !self.confirm_discard() {
            return;
        }
        let mut dialog = rfd::FileDialog::new().add_filter("TOML Profile", &["toml"]);
        // A folder that does not exist yet has nothing in it to load.
        if let Some(folder) =
            dialog_folder(self.profile_path.as_deref(), self.profile_dir.as_deref())
                .filter(|folder| folder.is_dir())
        {
            dialog = dialog.set_directory(folder);
        }
        let Some(path) = dialog.pick_file() else {
            return;
        };
        self.load_profile_from_path(&path);
    }

    fn save_profile(&mut self) {
        if !self.flush_or_report() {
            return;
        }
        let path = match &self.profile_path {
            Some(p) => p.clone(),
            None => match self.pick_save_path() {
                Some(p) => p,
                None => return,
            },
        };
        self.write_profile_to(&path);
    }

    /// Always opens the native save dialog, so the user can fork the
    /// current profile to a new file. On success the new path becomes
    /// the bound `profile_path`, so subsequent plain Save writes there.
    fn save_profile_as(&mut self) {
        if !self.flush_or_report() {
            return;
        }
        let Some(path) = self.pick_save_path() else {
            return;
        };
        self.write_profile_to(&path);
    }

    fn pick_save_path(&self) -> Option<PathBuf> {
        let stem = if self.profile.name.is_empty() {
            "profile"
        } else {
            &self.profile.name
        };
        let name = format!("{stem}.toml");
        let mut dialog = rfd::FileDialog::new()
            .add_filter("TOML Profile", &["toml"])
            .set_file_name(&name);
        // Save As lands next to the original, and a new profile in the
        // profile folder, which is made on first use. If it cannot be
        // made, the dialog opens where the system chooses.
        if let Some(folder) =
            dialog_folder(self.profile_path.as_deref(), self.profile_dir.as_deref())
        {
            if std::fs::create_dir_all(&folder).is_ok() {
                dialog = dialog.set_directory(folder);
            }
        }
        dialog.save_file()
    }

    fn write_profile_to(&mut self, path: &Path) {
        match self.profile.save(path) {
            Ok(()) => {
                self.profile_path = Some(path.to_path_buf());
                self.push_recent(path);
                // Keep the in-memory display name in sync with the
                // file root — see [`Profile::name`]. Especially
                // matters after Save As to a new path.
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    self.profile.name = stem.to_string();
                }
                self.dirty = false;
                tracing::info!("profile '{}' saved", self.profile.name);
            }
            Err(e) => tracing::error!("save failed: {e:#}"),
        }
    }

    // ── Talker thread lifecycle ────────────────────────────────────────────────

    fn start_connection(&mut self, i: usize) {
        // Starting (or attempting to start) is an explicit commit —
        // flip the active UDP destination into strict validation so
        // missing / malformed fields surface as red immediately.
        if let Some(draft) = self.conn_drafts.get_mut(i) {
            if matches!(draft.kind(), ConnKind::Udp) {
                let pair = match draft.udp_mode {
                    UdpModeDraft::Unicast => &mut draft.udp_unicast,
                    UdpModeDraft::Broadcast => &mut draft.udp_broadcast,
                    UdpModeDraft::Multicast => &mut draft.udp_multicast,
                };
                pair.submitted = true;
            }
        }

        // Log text names the channel by its start-time label; the structured
        // field carries the slot's stable id (ADR-020) so the tally lands on
        // this row whatever happens above it later.
        let label = self.channel_label(i);
        let cid = self.sup.channel_id(i).map_or(0, |id| id.as_u64());

        // These three fire on the most ordinary failure in the application —
        // pressing Start with something unfilled — so they say what is missing
        // in the words the screen uses. "Preflight" and "draft" are this
        // module's own vocabulary and appear nowhere the reader was looking.
        let Some(conn) = self.conn_drafts.get(i) else {
            tracing::error!(
                channel = cid,
                "channel {label} could not start: no interface settings"
            );
            return;
        };
        let Some(drafts) = self.sched_drafts.get(i) else {
            tracing::error!(
                channel = cid,
                "channel {label} could not start: no messages configured"
            );
            return;
        };
        // Build the complete candidate before touching the supervisor, then
        // replace through the one ordering boundary shared with the regression
        // test. A malformed edit leaves the healthy run untouched.
        if let Err(e) = replace_channel_run(&mut self.sup, i, label.clone(), conn, drafts) {
            tracing::error!(
                channel = cid,
                "channel {label} could not start; nothing was changed: {e:#}"
            );
            return;
        }

        // Lifecycle, telemetry reset, predecessor joining, and the runner
        // spawn all live in the supervisor (ADR-019); the GUI resets only
        // its own view-state (log tallies reset per run, like send counts).
        if let Some(id) = self.sup.channel_id(i) {
            self.log_counts.remove(&id);
        }
        if let Some(view) = self.views.get_mut(i) {
            view.start_run();
        }
        // A start is often a port plugged back in after a failure that took it
        // out of the list; read the list again so it is current from here.
        if self
            .conn_drafts
            .get(i)
            .is_some_and(|draft| draft.kind() == ConnKind::Serial)
        {
            self.refresh_serial_ports();
        }
    }

    /// Stop channel `i` without blocking the UI (the supervisor parks the
    /// runner to drain in the background; enqueue failures surface in the
    /// channel's telemetry).
    fn stop_connection(&mut self, i: usize) {
        let _ = self.sup.stop(i);
    }

    fn start_all(&mut self) {
        let n = self.conn_drafts.len();
        for i in 0..n {
            if self.can_start_connection(i) {
                self.start_connection(i);
            }
        }
    }

    fn stop_all(&mut self) {
        self.sup.stop_all();
    }

    /// Commit every draft into `profile.channels`, **all or none**. On any
    /// invalid draft the profile is left untouched and the reasons are
    /// returned (and logged) — never silently drop or reindex a user's
    /// channels. (The previous `filter_map` dropped invalid entries: Save
    /// lost drafts permanently, and the compressed indices made Start read
    /// another channel's messages.)
    fn flush_drafts_to_profile(&mut self) -> Result<(), Vec<String>> {
        match drafts_to_channels(&self.conn_drafts, &self.sched_drafts) {
            Ok(channels) => {
                self.profile.channels = channels;
                Ok(())
            }
            Err(problems) => {
                for p in &problems {
                    tracing::error!("{p}");
                }
                Err(problems)
            }
        }
    }

    /// Flush for a save; on invalid drafts, block the save with a dialog
    /// listing exactly what to fix (nothing is written).
    fn flush_or_report(&mut self) -> bool {
        if let Err(problems) = self.flush_drafts_to_profile() {
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("Profile not saved")
                .set_description(format!(
                    "Fix or remove these first — nothing was written:\n\n{}",
                    problems.join("\n")
                ))
                .show();
            return false;
        }
        true
    }

    /// A committed interface edit. The draft holds it already, and it is
    /// what Save and Start read, so a stopped channel needs nothing more; an
    /// open one takes it live. The profile's channels are rebuilt from the
    /// drafts on Save, not kept in step edit by edit: that copy was read
    /// only by drift checks a stopped channel never shows, and the push for
    /// a new channel could put it at the wrong index (TG-11).
    fn apply_connection(&mut self, i: usize) {
        self.dirty = true;
        // A channel still waiting to open takes no live change (TR-1); it
        // restarts its open with the edit instead (ADR-080 correction), or a
        // stopped one keeps it in the draft for its next start.
        if !self.sup.takes_live_changes(i) {
            self.restart_unopened(i);
            return;
        }
        // A running channel takes only a checked interface; the Start
        // blockers already show what is wrong with one that is not.
        let Some(Ok(checked)) = self.conn_drafts[i]
            .to_config()
            .map(InterfaceConfig::checked)
        else {
            return;
        };
        // Enqueue is not application. The supervisor retains the interface;
        // only the runner's reliable success result updates the applied
        // baseline.
        let _ = self.sup.update_interface(i, checked);
    }

    /// Restart channel `i`'s open with the drafts, as Apply & Restart does,
    /// when it has started but not opened and the drafts would start
    /// (ADR-080 correction). Nothing was sent before the open, so the
    /// restart loses nothing, and the newest edit is the one used. Returns
    /// whether it restarted.
    pub(super) fn restart_unopened(&mut self, i: usize) -> bool {
        if !restarts_for_edit(self.sup.phase(i), self.drafts_are_startable(i)) {
            return false;
        }
        self.deferred.start = Some(i);
        if let Some(view) = self.views.get_mut(i) {
            view.restarted_for_edit = true;
        }
        true
    }

    // ── Channel polling ───────────────────────────────────────────────────────

    fn poll_channels(&mut self, ctx: &egui::Context) {
        // Keyboard shortcuts
        let (new, load, save, save_as) = ctx.input(|inp| {
            let ctrl = inp.modifiers.ctrl || inp.modifiers.mac_cmd;
            let shift = inp.modifiers.shift;
            (
                ctrl && !shift && inp.key_pressed(egui::Key::N),
                ctrl && !shift && inp.key_pressed(egui::Key::O),
                ctrl && !shift && inp.key_pressed(egui::Key::S),
                ctrl && shift && inp.key_pressed(egui::Key::S),
            )
        });
        if new {
            self.new_profile();
        }
        if load {
            self.load_profile_dialog();
        }
        if save {
            self.save_profile();
        }
        if save_as {
            self.save_profile_as();
        }

        for event in self.log_rx.try_iter().take(GUI_LOG_DRAIN_PER_FRAME) {
            // Tally channel-attributed events (structured `channel` field — a
            // stable ChannelId, ADR-020) for the channel-list rows. Keyed by
            // id, so a runner below a removed channel keeps counting into its
            // own row instead of the one that slid into its old position.
            if let Some(id) = event.channel {
                let c = self.log_counts.entry(id).or_default();
                c.record(event.level);
            }
            // Milliseconds are cut, never rounded.
            let ts = format!(
                "{:02}:{:02}:{:02}.{:03}",
                event.timestamp.hour(),
                event.timestamp.minute(),
                event.timestamp.second(),
                event.timestamp.subsec_nanosecond() / 1_000_000
            );
            let line = format!("[{ts}] [{:<5}] {}", event.level, event.message);
            self.log_lines.push((line, event.level));
        }
        trim_log_history(&mut self.log_lines);
        if !self.log_rx.is_empty() {
            // Entries already waiting before `frame_started` have no pending
            // wake of their own. Keep this frame bounded, then immediately
            // schedule another until the backlog is gone.
            self.repaint.notify();
        }

        // Drain runner telemetry (ADR-019: the supervisor owns the statuses;
        // the GUI gets back only the display samples) and route the sampled
        // payloads into the Output panes.
        for sample in self.sup.poll() {
            if let Some(view) = self.views.get_mut(sample.slot) {
                view.display
                    .push(sample.payload, sample.replacement_wire_offsets);
            }
        }
        // The supervisor has already reconciled applied runtime state and
        // telemetry. The GUI currently needs no per-completion animation, but
        // drains the public completion feed so it stays bounded.
        let _ = self.sup.take_command_completions();

        if let Some((seen, ports)) = self.port_list.newer_than(self.port_list_seen) {
            self.port_list_seen = seen;
            self.serial_ports = Some(ports);
        }
        if let Some((seen, addresses)) = self.address_list.newer_than(self.address_list_seen) {
            self.address_list_seen = seen;
            self.local_addresses = Some(addresses);
        }

        // Refresh the per-channel rolling five-second acceptance rates.
        let now = Instant::now();
        for i in 0..self.views.len() {
            let (count, bytes) = self
                .sup
                .telemetry_ref(i)
                .map(|t| (t.total_count, t.total_bytes))
                .unwrap_or_default();
            self.views[i]
                .rate
                .sample(now, count, bytes, self.sup.is_running(i));
        }

        if self.sup.any_running() || self.sup.any_draining() {
            // Runner and logging callbacks wake the UI for new observations.
            // This slower heartbeat advances quiet-period rate displays,
            // refreshes the window title, and reaps drained threads.
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }

        // Update window title when it changes.
        let title = self.window_title();
        if title != self.last_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_title = title;
        }
    }
}

// ── eframe::App ───────────────────────────────────────────────────────────────

impl eframe::App for TalkerApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.placement.observe(ui.ctx());
        // Re-arm the repaint coalescer BEFORE draining statuses, so a status
        // arriving mid-drain either lands in this frame's batch or triggers a
        // fresh wake — never lost.
        self.repaint.frame_started();
        self.debug_assert_channel_state_aligned();
        self.sync_file_log_state(ui.ctx());
        self.sync_log_folder_state();
        self.poll_channels(ui.ctx());
        self.refresh_message_analysis();
        self.handle_tab_keys(ui.ctx());
        // Trial 3 px window frame: white / blue / white, one pixel each. Three
        // nested frames rather than one thick stroke, because egui paints a
        // frame's stroke with `StrokeKind::Inside` — a 1 px stroke sits wholly
        // within its own rect, so a 1 px inner margin per level lands the next
        // line exactly against it with no gap. The outermost carries the panel
        // fill so no band is left unpainted (an unfilled margin was the earlier
        // "black outline").
        let fill = ui.visuals().panel_fill;
        let line = |colour: egui::Color32| {
            egui::Frame::new()
                .stroke(egui::Stroke::new(1.0_f32, colour))
                .inner_margin(1.0)
        };
        let blue = egui::Color32::from_rgb(60, 110, 200);
        egui::Frame::new().fill(fill).show(ui, |ui| {
            line(egui::Color32::WHITE).show(ui, |ui| {
                line(blue).show(ui, |ui| {
                    line(egui::Color32::WHITE).show(ui, |ui| {
                        self.show_top_bar(ui);
                        self.show_status_bar(ui);
                        self.show_log_panel(ui);
                        // Master–detail (spec §3.2): the channel list on the left
                        // (or its collapsed status strip), the selected channel's
                        // detail pane in the centre.
                        let channels_collapsed = self.channels_collapsed;
                        let channel_panel = if channels_collapsed {
                            egui::Panel::left("channel_strip")
                                .resizable(false)
                                .show_separator_line(false)
                                .show_inside(ui, |ui| self.show_channel_strip(ui))
                        } else {
                            egui::Panel::left("channel_list")
                                .resizable(true)
                                .default_size(280.0)
                                .show_separator_line(false)
                                .show_inside(ui, |ui| self.show_channel_list(ui))
                        };
                        egui::CentralPanel::default().show_inside(ui, |ui| self.show_detail(ui));
                        selection::connect_tab_to_page(
                            ui,
                            channel_panel.response.rect,
                            channel_panel.inner,
                            (!channels_collapsed).then(|| egui::Id::new("channel_list")),
                        );
                    });
                });
            });
        });
        self.show_remove_confirm(ui.ctx());
        // Apply user-requested mutations AFTER the layout closes — never
        // inside it — so egui's two-pass layout sees one consistent state.
        self.process_deferred();
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        storage.set_string("dark_mode", self.dark_mode.to_string());
        let recents = self
            .recent_profiles
            .iter()
            .filter_map(|p| p.to_str())
            .collect::<Vec<_>>()
            .join("\n");
        storage.set_string(RECENT_PROFILES_KEY, recents);
        placement::save(&self.placement);
    }

    /// On window close (the X button) or any app exit: orderly shutdown.
    /// Every runner gets Stop and is then waited for, so serial ports and
    /// sockets close cleanly before the process dies instead of being killed
    /// mid-write. The wait is the CLI's stop limit, so a call stuck in a
    /// driver cannot hold the window open (ADR-076); see
    /// [`TalkerSupervisor::join_all`](crate::core::supervisor::TalkerSupervisor::join_all).
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop_all();
        self.sup.join_all(crate::core::runner::STOP_LIMIT);
    }
}

// ── Panel renderers ───────────────────────────────────────────────────────────

/// The status bar's Errors hover: the same count as each channel row's.
const STATUS_ERRORS_HOVER: Hover = Hover::new(
    "Log entries at the Error level, from every channel since it last started.\n\n\
     These are the err counts on the channel rows, added up. The Log pane lists them.",
);

/// The status bar's Warnings hover: the same count as each channel row's.
const STATUS_WARNINGS_HOVER: Hover = Hover::new(
    "Log entries at the Warning level, from every channel since it last started.\n\n\
     These are the warn counts on the channel rows, added up. A send or an open that \
     failed and is being retried is a warning. The Log pane lists them.",
);

impl TalkerApp {
    fn show_top_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("top_bar").show_inside(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                // Profile UI (menu + name/dirty status) lives in the channel-
                // list header next to "+ Add", as in listener — see
                // `show_profile_menu` in `channels.rs`. The top bar keeps the
                // app-wide controls: zoom and theme.
                //
                // egui's own zoom, not a hand-rolled one. It scales *relative*
                // to the OS DPI rather than replacing it, which is what the old
                // control did — a 1.15 base multiplied whatever the user had
                // already set for their display. It also brings Ctrl +/−/0 and
                // Ctrl+scroll for free, and egui persists the factor itself.
                ui.menu_button(
                    format!("Zoom {:.0}%", ui.ctx().zoom_factor() * 100.0),
                    |ui| {
                        egui::gui_zoom::zoom_menu_buttons(ui);
                    },
                );

                ui.separator();
                // Theme toggle — the shared button (same storage key as
                // listener, so the two apps read and behave identically).
                wiredata_ui::style::theme_toggle_button(ui, &mut self.dark_mode);
            });
            ui.add_space(4.0);
        });
    }

    fn show_status_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("status_bar").show_inside(ui, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                let total = self.sup.len();
                // Only an open interface counts as running; one not open yet
                // is starting or retrying (ADR-074, TR-3).
                use crate::core::supervisor::ChannelPhase;
                let count = |wanted: &[ChannelPhase]| {
                    (0..total)
                        .filter(|&i| wanted.contains(&self.sup.phase(i)))
                        .count()
                };
                let sending = count(&[ChannelPhase::Running]);
                let starting = count(&[ChannelPhase::Opening, ChannelPhase::WaitingForPrevious]);
                let retrying = count(&[ChannelPhase::Retrying]);
                let idle = (0..total).filter(|&i| self.sup.sends_nothing(i)).count();
                let palette = wiredata_ui::palette::active(ui);
                let (glyph, color) = if retrying + starting > 0 {
                    (wiredata_ui::glyphs::RECONNECTING, palette.warning)
                } else if sending > 0 {
                    (wiredata_ui::glyphs::RUNNING, palette.running)
                } else {
                    (wiredata_ui::glyphs::STOPPED, palette.idle)
                };
                // The colour is on the dot only. The words are in the theme's
                // text colour: drawn in the state's colour they were too faint
                // to read, and they carry the state without it (raised in a
                // hand check on 2026-11-30).
                // The state's glyph at the size of every status glyph; it was a
                // small bullet (ADR-085).
                wiredata_ui::glyphs::paint_glyph(
                    ui,
                    glyph,
                    wiredata_ui::glyphs::glyph_size(glyph),
                    color,
                );
                ui.label(widgets::run_summary(
                    total, sending, idle, starting, retrying,
                ));
                ui.separator();
                let total_sent = (0..total)
                    .filter_map(|i| self.sup.telemetry_ref(i))
                    .map(|t| t.total_count)
                    .sum::<u64>();
                // The same counts as the channel rows, added up: log entries
                // since each channel last started.
                let (warnings, errors) = (0..total)
                    .filter_map(|i| self.sup.channel_id(i))
                    .filter_map(|id| self.log_counts.get(&id))
                    .fold((0u64, 0u64), |(w, e), c| {
                        (w + u64::from(c.warn), e + u64::from(c.error))
                    });
                ui.label(format!("Sent: {total_sent}"))
                    .on_hover(&Hover::new(
                        "The messages the interfaces accepted, across all channels.\n\n\
                     This does not confirm that anything reached the wire or a receiver.",
                    ));
                ui.separator();
                ui.label(format!("Errors: {errors}"))
                    .on_hover(&STATUS_ERRORS_HOVER);
                ui.separator();
                ui.label(format!("Warnings: {warnings}"))
                    .on_hover(&STATUS_WARNINGS_HOVER);
                if let Some(path) = &self.profile_path {
                    ui.separator();
                    let display = path.display().to_string();
                    ui.label(&display).on_hover_text(&display);
                }
            });
            ui.add_space(2.0);
        });
    }

    fn sync_file_log_state(&mut self, ctx: &egui::Context) {
        let next = self.file_log.state();
        if next != self.file_log_state {
            let previous = std::mem::replace(&mut self.file_log_state, next.clone());
            match &next {
                FileLogState::Enabled { directory, prefix } => tracing::info!(
                    "file logging enabled for files beginning with {:?} in {:?}",
                    prefix,
                    directory
                ),
                FileLogState::Disabled
                    if matches!(
                        previous,
                        FileLogState::Disabling | FileLogState::Enabled { .. }
                    ) =>
                {
                    tracing::info!("file logging disabled");
                }
                FileLogState::Failed(error) => {
                    tracing::error!("file logging is unavailable: {error}");
                }
                FileLogState::Disabled | FileLogState::Enabling | FileLogState::Disabling => {}
            }
        }
        if matches!(
            self.file_log_state,
            FileLogState::Enabling | FileLogState::Disabling
        ) {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }

    fn sync_log_folder_state(&mut self) {
        let next = self.log_folder.state();
        if next == self.log_folder_state {
            return;
        }
        self.log_folder_state = next.clone();
        if let LogFolderState::Failed(error) = next {
            tracing::error!("the log folder could not be opened: {error}");
        }
    }

    fn show_log_panel(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("log_panel")
            .resizable(true)
            .default_size(190.0)
            .show_inside(ui, |ui| {
                let file_failure = match &self.file_log_state {
                    FileLogState::Failed(error) => Some(error.clone()),
                    _ => None,
                };
                let folder_failure = match &self.log_folder_state {
                    LogFolderState::Failed(error) => Some(error.clone()),
                    LogFolderState::Idle | LogFolderState::Opening => None,
                };
                let file_dropped = self.file_log.dropped_events();
                let pane_dropped = self.gui_log_health.dropped_events();

                ui.horizontal(|ui| {
                    ui.strong("Log");
                    ui.separator();
                    ui.label("Detail:").on_hover(&Hover::new(
                        "How much logging to collect from now on.\n\n\
                         Debug entries are collected at Debug or Trace, and Trace entries only at \
                         Trace. What is collected is also saved when Log file is on.\n\n\
                         This setting lasts until Talker closes. Profiles do not change it.",
                    ));
                    let before = self.log_level;
                    egui::ComboBox::from_id_salt("log_level")
                        .selected_text(log_level_label(self.log_level))
                        .show_ui(ui, |ui| {
                            for lvl in [
                                LogLevel::Trace,
                                LogLevel::Debug,
                                LogLevel::Info,
                                LogLevel::Warn,
                                LogLevel::Error,
                            ] {
                                ui.selectable_value(&mut self.log_level, lvl, log_level_label(lvl));
                            }
                        });
                    if self.log_level != before {
                        // Don't log on success — the new filter may hide
                        // an info-level confirmation, and the ComboBox
                        // itself shows the active level.
                        if let Err(e) = self.log_level_handle.set(self.log_level) {
                            tracing::error!("log level change failed: {e:#}");
                        }
                    }
                    ui.separator();

                    let pending = matches!(
                        self.file_log_state,
                        FileLogState::Enabling | FileLogState::Disabling
                    );
                    let mut file_enabled = matches!(
                        self.file_log_state,
                        FileLogState::Enabling | FileLogState::Enabled { .. }
                    );
                    let file_available = self.file_log_config.is_some();
                    let response = ui.add_enabled(
                        file_available && !pending,
                        egui::Checkbox::new(&mut file_enabled, "Log file"),
                    );
                    let mut file_hint = Hover::from(match &self.file_log_state {
                        FileLogState::Enabled { directory, prefix } => format!(
                            "Saving logs in {}.\n\n\
                             Files begin with {prefix}, and a new file starts each day. Old log \
                             files are not deleted automatically.\n\n\
                             The folder cannot be changed in this window. Show in pane does not \
                             change what is saved. File logging stays on only until Talker \
                             closes.",
                            directory.display()
                        ),
                        FileLogState::Enabling => "Starting file logging…".to_owned(),
                        FileLogState::Disabling => "Finishing the current log file…".to_owned(),
                        FileLogState::Failed(error) => match &self.file_log_config {
                            Some(config) => format!(
                                "File logging is off: {error}.\n\n\
                                 Select Log file to try again. Talker saves logs in {}; that \
                                 folder cannot be changed in this window, and old log files are \
                                 not deleted automatically.",
                                config.directory.display()
                            ),
                            None => format!("File logging is off: {error}."),
                        },
                        FileLogState::Disabled => match &self.file_log_config {
                            Some(config) => format!(
                                "Saves logs in {}.\n\n\
                                 Files begin with {}, and a new file starts each day. Old log \
                                 files are not deleted automatically.\n\n\
                                 The folder cannot be changed in this window. File logging is off \
                                 each time Talker opens, and profiles do not turn it on.",
                                config.directory.display(),
                                config.prefix
                            ),
                            None => "File logging is unavailable: this computer has no local \
                                     data folder for it."
                                .to_owned(),
                        },
                    });
                    if file_dropped > 0 {
                        file_hint = file_hint.with_paragraph(&format!(
                            "{file_dropped} log entries were not saved this session because \
                             saving could not keep up. As long as file logging stays available, \
                             the saved logs mark the gap once saving catches up or file logging \
                             stops."
                        ));
                    }
                    response.clone().on_hover(&file_hint);
                    if response.changed() {
                        let result = if file_enabled {
                            self.file_log_config
                                .clone()
                                .context("no default file-log directory is available")
                                .and_then(|config| self.file_log.enable(config))
                        } else {
                            self.file_log.disable()
                        };
                        if let Err(error) = result {
                            tracing::error!("file log change failed: {error:#}");
                        }
                    }
                    ui.separator();

                    let opening_folder = matches!(self.log_folder_state, LogFolderState::Opening);
                    let folder_button = ui
                        .add_enabled(
                            file_available && !opening_folder,
                            egui::Button::new(if opening_folder {
                                "Opening folder…"
                            } else {
                                "Open folder"
                            }),
                        )
                        .on_hover(&Hover::from(match &self.file_log_config {
                            Some(config) => format!(
                                "Opens {}, creating it if needed.\n\n\
                                 This does not turn on file logging.",
                                config.directory.display()
                            ),
                            None => "No local log folder is available on this computer.".to_owned(),
                        }));
                    if folder_button.clicked() {
                        if let Some(config) = &self.file_log_config {
                            if self.log_folder.open(config.directory.clone()) {
                                // Preserve the accepted edge locally. A fast
                                // retry can otherwise go Failed -> Opening ->
                                // the same Failed value between two frames,
                                // making the click appear to do nothing.
                                self.log_folder_state = LogFolderState::Opening;
                            }
                        }
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .small_button("Clear")
                            .on_hover(&Hover::new(
                                "Clears the on-screen log.\n\n\
                                 Channel counts, saved log files and notices about lost entries \
                                 are not changed.",
                            ))
                            .clicked()
                        {
                            self.log_lines.clear();
                        }
                    });
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label("Show in pane:").on_hover(&Hover::new(
                        "These boxes choose which levels the pane shows.\n\n\
                         The pane keeps the newest 2,000 entries collected at the Detail setting, \
                         with one limit shared by all five levels. Hidden entries still take up \
                         space, and can push older visible entries out.\n\n\
                         The boxes do not change what Detail collects or what the log file \
                         contains. They last until Talker closes.",
                    ));
                    ui.checkbox(&mut self.log_visibility.trace, "Trace");
                    ui.checkbox(&mut self.log_visibility.debug, "Debug");
                    ui.checkbox(&mut self.log_visibility.info, "Info");
                    ui.checkbox(&mut self.log_visibility.warn, "Warn");
                    ui.checkbox(&mut self.log_visibility.error, "Error");
                });
                ui.weak("keeps newest 2,000 entries").on_hover(&Hover::new(
                    "The pane keeps the newest 2,000 entries, all levels together.\n\n\
                     Trace, Debug, Info, Warn and Error share one history, in time order. Hidden \
                     entries count toward the same limit.",
                ));
                if let Some(error) = file_failure {
                    let hover = Hover::from(format!(
                        "The log file is off: {error}.\n\n\
                         Select Log file to try again."
                    ))
                    .layout(ui.style());
                    attention_callout(
                        ui,
                        "file_log_unavailable",
                        "File unavailable",
                        SignalTone::Fault,
                        hover,
                    );
                }
                if file_dropped > 0 {
                    let hover = Hover::new(
                        "Talker produced log entries faster than they could be saved.\n\n\
                         As long as file logging stays available, the saved logs say how many \
                         are missing once saving catches up or file logging stops.\n\n\
                         Sending carried on without waiting. The on-screen log is collected \
                         separately.",
                    )
                    .layout(ui.style());
                    attention_callout(
                        ui,
                        "file_log_entries_not_saved",
                        format!("{file_dropped} log entries not saved this session"),
                        SignalTone::Fault,
                        hover,
                    );
                }
                if pane_dropped > 0 {
                    let hover = Hover::new(
                        "The on-screen log could not keep up, so these entries are missing from \
                         it.\n\n\
                         The Info, Warn and Error counts on each channel may be lower than what \
                         happened.\n\n\
                         Sending carried on without waiting. Saved log files are collected \
                         separately.",
                    )
                    .layout(ui.style());
                    attention_callout(
                        ui,
                        "pane_log_entries_not_shown",
                        format!("{pane_dropped} log entries not shown this session"),
                        SignalTone::Fault,
                        hover,
                    );
                }
                if let Some(error) = folder_failure {
                    let hover = Hover::from(format!(
                        "The log folder could not be created or opened: {error}.\n\n\
                         Select Open folder to try again."
                    ))
                    .layout(ui.style());
                    attention_callout(
                        ui,
                        "log_folder_unavailable",
                        "Log folder did not open",
                        SignalTone::Fault,
                        hover,
                    );
                }
                ui.separator();
                // Filter first, then virtualize: `show_rows` lays out only the
                // visible rows instead of all (up to 2,000) lines every
                // repaint. Rows must be uniform height for virtualization, so
                // long lines truncate (hover shows the full text) rather than
                // wrap.
                let visible: Vec<(&str, tracing::Level)> = self
                    .log_lines
                    .iter()
                    .filter(|(_, level)| self.log_visibility.includes(*level))
                    .map(|(line, level)| (line.as_str(), *level))
                    .collect();
                let row_h = ui.text_style_height(&egui::TextStyle::Monospace);
                ui.spacing_mut().item_spacing.y = 0.0;
                ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show_rows(ui, row_h, visible.len(), |ui, range| {
                        for &(line, level) in &visible[range] {
                            ui.add(egui::Label::new(log_line(ui, line, level)).truncate())
                                .on_hover_text(line);
                        }
                    });
            });
    }

    /// Ctrl+Tab / Ctrl+Shift+Tab cycles the channel selection (same keys as
    /// listener). Plain Tab is left to egui's widget-focus traversal.
    fn handle_tab_keys(&mut self, ctx: &egui::Context) {
        let (tab, shift, ctrl) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::Tab),
                i.modifiers.shift,
                i.modifiers.ctrl,
            )
        });
        if tab && ctrl {
            let n = self.conn_drafts.len();
            if n > 0 {
                self.selected = Some(match self.selected {
                    Some(s) if !shift => (s + 1) % n,
                    Some(s) => (s + n - 1) % n,
                    None => 0,
                });
            }
        }
    }

    /// The "are you sure?" dialog for channel Remove. A modal so it can't be
    /// ignored; confirming queues the removal (selection then falls to the
    /// neighbour). Clicking the dimmed backdrop or pressing Escape cancels.
    fn show_remove_confirm(&mut self, ctx: &egui::Context) {
        let Some(id) = self.confirm_remove else {
            return;
        };
        // The channel may have gone while the dialog was open: a new or
        // loaded profile replaces every channel, with new ids.
        let Some(i) = self.sup.slot_index(id) else {
            self.confirm_remove = None;
            return;
        };
        match wiredata_ui::dialog::confirm_remove_channel(ctx, &self.channel_name(i)) {
            wiredata_ui::dialog::Confirm::Pending => {}
            wiredata_ui::dialog::Confirm::Cancelled => self.confirm_remove = None,
            wiredata_ui::dialog::Confirm::Confirmed => {
                self.deferred.remove = Some(id);
                self.confirm_remove = None;
            }
        }
    }

    /// Apply every mutation queued on `self.deferred` during the just-
    /// completed egui layout. Called from the end of `ui()`, OUTSIDE any
    /// egui `show()` closure, so the state changes can't interleave with
    /// egui's two-pass layout.
    fn process_deferred(&mut self) {
        let mut d = std::mem::take(&mut self.deferred);
        // Dedup applies: multiple committed field edits in one frame on the
        // same channel are pointless to apply twice.
        d.apply.sort_unstable();
        d.apply.dedup();
        for i in d.apply {
            self.apply_connection(i);
        }
        if let Some(i) = d.select {
            if i < self.conn_drafts.len() {
                self.selected = Some(i);
            }
        }
        if d.start_all {
            self.start_all();
        }
        if d.stop_all {
            self.stop_all();
        }
        if let Some(i) = d.start {
            self.start_connection(i);
        }
        if let Some(i) = d.stop {
            self.stop_connection(i);
        }
        if let Some(i) = d
            .remove
            .and_then(|id| self.sup.slot_index(id))
            .filter(|&i| i < self.conn_drafts.len())
        {
            // Drop the removed channel's tally by its id — the other rows'
            // tallies stay keyed to their own ids, untouched by the shift.
            if let Some(id) = self.sup.channel_id(i) {
                self.log_counts.remove(&id);
            }
            // The supervisor stops the runner and parks it in its orphan
            // bucket (reaped by poll — never joined on the UI thread).
            self.sup.remove_slot(i);
            self.conn_drafts.remove(i);
            self.sched_drafts.remove(i);
            self.message_analysis.remove(i);
            self.views.remove(i);
            // Keep the selection on the same visual position: the row that
            // slid into the removed slot, else the new last row, else none.
            self.selected = match self.selected {
                Some(s) if s == i => {
                    let n = self.conn_drafts.len();
                    if n == 0 {
                        None
                    } else {
                        Some(i.min(n - 1))
                    }
                }
                Some(s) if s > i => Some(s - 1),
                other => other,
            };
            self.dirty = true;
        }
        if let Some(kind) = d.add_channel {
            self.conn_drafts.push(ConnDraft::new(kind));
            self.sched_drafts.push(Vec::new());
            self.message_analysis.push(Vec::new());
            self.sup.push_slot();
            self.views.push(ChannelView::default());
            // log_counts: entries appear on demand, keyed by the new slot's id.
            // Jump straight to the new channel for editing.
            self.selected = Some(self.conn_drafts.len() - 1);
            self.dirty = true;
        }
        if d.refresh_ports {
            self.refresh_serial_ports();
        }
        if d.refresh_addresses {
            self.address_list.refresh();
        }
    }
}

// ── Theme ─────────────────────────────────────────────────────────────────────

/// Apply `dark`/light to `ctx` via [`egui::ThemePreference`]. The visuals for
/// both themes are installed by `wiredata_ui::style::install_visuals` (ADR-016).
fn apply_theme(ctx: &egui::Context, dark: bool) {
    ctx.set_theme(if dark {
        egui::ThemePreference::Dark
    } else {
        egui::ThemePreference::Light
    });
}

/// Stable title-case names for the GUI's logging-detail control.
fn log_level_label(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Trace => "Trace",
        LogLevel::Debug => "Debug",
        LogLevel::Info => "Info",
        LogLevel::Warn => "Warn",
        LogLevel::Error => "Error",
    }
}

/// Log-line colour for `level`, adapted to the active theme.
///
/// ERROR / WARN keep saturated reds/ambers that read on either
/// background. INFO follows the theme's body text. DEBUG / TRACE are
/// muted greys, lightened on dark and darkened on light so they
/// stay legible and still read as "less important than INFO".
/// One log line as the pane draws it. An ERROR or WARN line leads with a ⚠
/// in its level's colour, and its words are in the text colour: the whole line
/// in red or amber was too faint to read, and told the level by colour
/// (ADR-085). The ⚠ is at text size, not enlarged like other status glyphs, so
/// every row keeps the one height the pane's virtual scrolling needs. Below
/// INFO the line recedes; INFO is the baseline the others are read against.
fn log_line(ui: &egui::Ui, line: &str, level: tracing::Level) -> egui::text::LayoutJob {
    let palette = wiredata_ui::palette::active(ui);
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let format = |color| egui::text::TextFormat {
        font_id: font.clone(),
        color,
        ..egui::text::TextFormat::default()
    };
    let mark = match level {
        // The same red as every other "something is wrong" in both apps.
        tracing::Level::ERROR => Some(palette.fault),
        tracing::Level::WARN => Some(palette.warning),
        _ => None,
    };
    let words = match level {
        // DEBUG and TRACE share one faded colour: every line prints its level,
        // so the word tells them apart.
        tracing::Level::DEBUG | tracing::Level::TRACE => ui.visuals().weak_text_color(),
        _ => ui.visuals().text_color(),
    };
    let mut job = egui::text::LayoutJob::default();
    if let Some(mark) = mark {
        job.append("\u{26A0} ", 0.0, format(mark));
    }
    job.append(line, 0.0, format(words));
    job
}

/// How the drafts differ from what a running channel was `started` with:
/// the interface, and the messages or Timing mode (see `detect_drift`).
fn drift_from(
    started: &crate::core::supervisor::AppliedRunConfig,
    draft_interface: Option<&InterfaceConfig>,
    analyses: Option<&[MessageAnalysisCache]>,
    draft_cadence_alignment: crate::core::timing::CadenceAlignment,
) -> (bool, bool) {
    (
        draft_interface != Some(&started.interface),
        !analyzed_messages_match(analyses, &started.messages)
            || draft_cadence_alignment != started.cadence_alignment,
    )
}

/// Whether a live change to a channel in `phase` restarts its open instead:
/// it has started but not opened, and the drafts would start (ADR-080
/// correction). A stopped channel keeps the edit for its next start, and an
/// open one takes it live.
fn restarts_for_edit(phase: crate::core::supervisor::ChannelPhase, can_start: bool) -> bool {
    use crate::core::supervisor::ChannelPhase;
    can_start
        && matches!(
            phase,
            ChannelPhase::WaitingForPrevious | ChannelPhase::Opening | ChannelPhase::Retrying
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-080 correction: only a channel started but not open restarts for
    /// an edit, and only when its drafts would start.
    #[test]
    fn only_a_channel_not_yet_open_restarts_for_an_edit() {
        use crate::core::supervisor::ChannelPhase;
        for phase in [
            ChannelPhase::WaitingForPrevious,
            ChannelPhase::Opening,
            ChannelPhase::Retrying,
        ] {
            assert!(restarts_for_edit(phase, true), "{phase:?}");
            assert!(!restarts_for_edit(phase, false), "{phase:?}, blocked");
        }
        for phase in [ChannelPhase::Stopped, ChannelPhase::Running] {
            assert!(!restarts_for_edit(phase, true), "{phase:?}");
        }
    }

    #[test]
    fn log_detail_choices_use_technician_facing_title_case() {
        assert_eq!(log_level_label(LogLevel::Trace), "Trace");
        assert_eq!(log_level_label(LogLevel::Debug), "Debug");
        assert_eq!(log_level_label(LogLevel::Info), "Info");
        assert_eq!(log_level_label(LogLevel::Warn), "Warn");
        assert_eq!(log_level_label(LogLevel::Error), "Error");
    }

    #[test]
    fn each_log_level_has_an_independent_display_switch() {
        let levels = [
            tracing::Level::TRACE,
            tracing::Level::DEBUG,
            tracing::Level::INFO,
            tracing::Level::WARN,
            tracing::Level::ERROR,
        ];
        let cases = [
            LogVisibility {
                trace: true,
                debug: false,
                info: false,
                warn: false,
                error: false,
            },
            LogVisibility {
                trace: false,
                debug: true,
                info: false,
                warn: false,
                error: false,
            },
            LogVisibility {
                trace: false,
                debug: false,
                info: true,
                warn: false,
                error: false,
            },
            LogVisibility {
                trace: false,
                debug: false,
                info: false,
                warn: true,
                error: false,
            },
            LogVisibility {
                trace: false,
                debug: false,
                info: false,
                warn: false,
                error: true,
            },
        ];

        for (wanted, visibility) in levels.into_iter().zip(cases) {
            for level in levels {
                assert_eq!(
                    visibility.includes(level),
                    level == wanted,
                    "{wanted} must not share a display switch with {level}"
                );
            }
        }
        for level in levels {
            assert!(
                LogVisibility::default().includes(level),
                "defaults preserve the old all-admitted-lines-visible behavior"
            );
        }
    }

    #[test]
    fn channel_card_info_excludes_debug_and_trace_detail() {
        let mut counts = LogCounts::default();
        for level in [
            tracing::Level::TRACE,
            tracing::Level::DEBUG,
            tracing::Level::INFO,
            tracing::Level::WARN,
            tracing::Level::ERROR,
        ] {
            counts.record(level);
        }

        assert_eq!(counts.info, 1);
        assert_eq!(counts.warn, 1);
        assert_eq!(counts.error, 1);
    }

    #[test]
    fn log_history_cap_is_shared_by_hidden_and_visible_levels() {
        let mut lines = vec![("old error".to_owned(), tracing::Level::ERROR)];
        lines.extend(
            (0..LOG_HISTORY_CAP).map(|index| (format!("trace {index}"), tracing::Level::TRACE)),
        );

        trim_log_history(&mut lines);

        assert_eq!(lines.len(), LOG_HISTORY_CAP);
        assert!(
            lines
                .iter()
                .all(|(_, level)| *level == tracing::Level::TRACE),
            "hidden low-detail entries still use the chronological history and can evict an error"
        );
        let error_only = LogVisibility {
            trace: false,
            debug: false,
            info: false,
            warn: false,
            error: true,
        };
        assert!(
            lines.iter().all(|(_, level)| !error_only.includes(*level)),
            "display filtering happens after retention"
        );
    }

    /// Log severities come from the shared palette, in both themes, on the
    /// mark and never on the words.
    ///
    /// They used to be six hardcoded literals, so "error" in the log panel was a
    /// different red from "faulted" everywhere else. INFO is the exception by
    /// design: it is the baseline the other levels are read against, so it takes
    /// the theme's body colour and no accent at all.
    #[test]
    fn log_severity_colors_come_from_the_shared_palette() {
        for dark in [false, true] {
            let ctx = egui::Context::default();
            ctx.set_theme(if dark {
                egui::ThemePreference::Dark
            } else {
                egui::ThemePreference::Light
            });
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
                let palette = wiredata_ui::palette::active(ui);
                // ERROR and WARN: the ⚠ carries the level's colour, the words
                // the text colour (ADR-085).
                for (level, mark) in [
                    (tracing::Level::ERROR, palette.fault),
                    (tracing::Level::WARN, palette.warning),
                ] {
                    let job = log_line(ui, "line", level);
                    assert_eq!(job.sections.len(), 2);
                    assert_eq!(job.sections[0].format.color, mark);
                    assert_eq!(job.sections[1].format.color, ui.visuals().text_color());
                }
                let info = log_line(ui, "line", tracing::Level::INFO);
                assert_eq!(info.sections.len(), 1, "INFO is the baseline, unmarked");
                assert_eq!(info.sections[0].format.color, ui.visuals().text_color());
                // Below INFO the theme supplies the emphasis, not the palette.
                for below in [tracing::Level::DEBUG, tracing::Level::TRACE] {
                    let job = log_line(ui, "line", below);
                    assert_eq!(job.sections[0].format.color, ui.visuals().weak_text_color());
                }
            });
        }
    }

    /// A tinted surface is derived from the panel behind it, so one accent
    /// covers both themes — the reason the palette holds no background pairs.
    #[test]
    fn a_tinted_status_strip_follows_the_theme_from_one_accent() {
        let mut fills = Vec::new();
        for dark in [false, true] {
            let ctx = egui::Context::default();
            ctx.set_theme(if dark {
                egui::ThemePreference::Dark
            } else {
                egui::ThemePreference::Light
            });
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
                let accent = wiredata_ui::palette::active(ui).running;
                let fill = wiredata_ui::palette::tint(ui, accent, detail::STATUS_STRIP_TINT_ALPHA);
                assert_ne!(fill, accent, "a strip is a tint, not the accent itself");
                assert_ne!(fill, ui.visuals().panel_fill, "the tint must be visible");
                fills.push(fill);
            });
        }
        assert_ne!(fills[0], fills[1], "light and dark strips must differ");
    }

    #[test]
    fn throughput_uses_a_five_second_rolling_window_and_decays() {
        let base = Instant::now();
        let mut rate = RateTracker::with_epoch(base);

        // Under a second in, the divisor is one second.
        rate.sample(base + std::time::Duration::from_millis(100), 10, 100, true);
        assert_eq!(rate.per_sec, 10.0);
        assert_eq!(rate.bytes_per_sec, 100.0);

        rate.sample(
            base + std::time::Duration::from_millis(1_100),
            20,
            300,
            true,
        );
        // 20 messages and 300 bytes over the 1.1 s since the epoch.
        assert!((rate.per_sec - 20.0 / 1.1).abs() < 1e-3);
        assert!((rate.bytes_per_sec - 300.0 / 1.1).abs() < 1e-2);

        rate.sample(base + std::time::Duration::from_secs(6), 20, 300, true);
        assert_eq!(rate.per_sec, 0.0);
        assert_eq!(rate.bytes_per_sec, 0.0);
    }

    #[test]
    fn a_steady_stream_reads_true_at_any_point_in_the_second() {
        let base = Instant::now();
        let mut rate = RateTracker::with_epoch(base);
        // One 100-byte message every 10 ms is 100 msg/s and 10,000 B/s,
        // sampled as often as it arrives.
        for step in 1..=1_000u64 {
            let now = base + std::time::Duration::from_millis(step * 10);
            rate.sample(now, step, step * 100, true);
            if step >= 500 {
                assert!(
                    (rate.per_sec - 100.0).abs() <= 1.0,
                    "at {} ms: {}",
                    step * 10,
                    rate.per_sec
                );
                assert!((rate.bytes_per_sec - 10_000.0).abs() <= 100.0);
            }
        }
    }

    #[test]
    fn stopped_throughput_resets_without_recounting_old_totals() {
        let base = Instant::now();
        let mut rate = RateTracker::with_epoch(base);
        rate.sample(base + std::time::Duration::from_millis(100), 10, 100, true);

        rate.sample(base + std::time::Duration::from_secs(1), 10, 100, false);
        assert_eq!(rate.per_sec, 0.0);
        assert_eq!(rate.bytes_per_sec, 0.0);

        rate.sample(base + std::time::Duration::from_secs(2), 10, 100, true);
        assert_eq!(rate.per_sec, 0.0);
        assert_eq!(rate.bytes_per_sec, 0.0);
    }

    #[test]
    fn throughput_counts_the_first_update_after_cumulative_totals_reset() {
        let base = Instant::now();
        let mut rate = RateTracker::with_epoch(base);
        rate.sample(base + std::time::Duration::from_millis(100), 10, 100, true);
        rate.sample(base + std::time::Duration::from_secs(1), 10, 100, false);

        let first_new_run = base + std::time::Duration::from_secs(2);
        rate.sample(first_new_run, 1, 10, true);
        assert!((rate.per_sec - 1.0).abs() < f32::EPSILON);
        assert_eq!(rate.bytes_per_sec, 10.0);

        // Repainting the same cumulative snapshot must not count it twice.
        rate.sample(
            first_new_run + std::time::Duration::from_millis(100),
            1,
            10,
            true,
        );
        // 1 message over the 0.1 s since the new epoch, still read over one second.
        assert!((rate.per_sec - 1.0).abs() < f32::EPSILON);
        assert_eq!(rate.bytes_per_sec, 10.0);
    }

    fn serial_draft(name: &str) -> ConnDraft {
        let mut draft = ConnDraft::new(ConnKind::Serial);
        draft.name = name.to_string();
        draft.serial_port = "COM9".to_string();
        draft
    }

    fn message_draft(interval: &str) -> ScheduleDraft {
        use crate::core::message::{MessageConfig, PayloadConfig};
        let mut d = ScheduleDraft::from(&MessageConfig::new(PayloadConfig::raw_hex("AB"), 100));
        d.interval_ms = interval.to_string();
        d
    }

    #[test]
    fn message_analysis_reuses_unchanged_revisions_and_rebuilds_after_an_edit() {
        let mut draft = message_draft("100");
        let mut cache = MessageAnalysisCache::default();

        cache.refresh(&draft);
        cache.refresh(&draft);
        assert_eq!(cache.rebuilds, 1, "unchanged repaint reused analysis");

        draft.hex_data.push_str("CD");
        draft.mark_changed();
        cache.refresh(&draft);
        assert_eq!(cache.rebuilds, 2, "wire edit invalidated analysis");
    }

    fn temp_profile_path(label: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "talker_gui_{label}_{}_{nonce}.toml",
            std::process::id()
        ))
    }

    #[test]
    fn profile_load_preparation_rejects_bad_payloads_before_workspace_replacement() {
        use crate::core::message::{MessageConfig, PayloadConfig};

        let path = temp_profile_path("bad_payload");
        let mut profile = Profile::new("bad_payload");
        profile.channels.push(ChannelConfig::new(
            serial_draft("active").to_config().unwrap(),
            vec![MessageConfig::new(
                PayloadConfig::Ascii {
                    text: "broken‹marker".to_string(),
                    code_page: Default::default(),
                },
                100,
            )],
        ));
        profile.save(&path).unwrap();

        let error = match prepare_profile_load(&path) {
            Ok(_) => panic!("bad payload must not be prepared"),
            Err(error) => error,
        };
        assert!(format!("{error:#}").contains("complete ‹XX› byte marker"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn profile_load_preparation_is_complete_before_it_returns_success() {
        let path = temp_profile_path("valid");
        let mut profile = Profile::new("valid");
        let mut channel = ChannelConfig::new(
            serial_draft("A").to_config().unwrap(),
            vec![message_draft("250").to_message_config().unwrap()],
        );
        channel.name = "A".to_string();
        channel.cadence_alignment = crate::core::timing::CadenceAlignment::UtcPhase;
        profile.channels.push(channel);
        profile.save(&path).unwrap();

        let prepared = prepare_profile_load(&path).expect("valid candidate");
        assert_eq!(prepared.profile.channels.len(), 1);
        assert_eq!(prepared.conn_drafts[0].name, "A");
        assert_eq!(
            prepared.conn_drafts[0].cadence_alignment,
            crate::core::timing::CadenceAlignment::UtcPhase
        );
        assert_eq!(prepared.sched_drafts[0][0].interval_ms, "250");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn replacement_preflight_reports_the_exact_one_based_message_error() {
        let conn = serial_draft("active");
        let message = ScheduleDraft {
            payload_kind: draft::PayloadKind::Ascii,
            ascii_text: "broken‹marker".to_string(),
            ..ScheduleDraft::default()
        };

        let err = prepare_channel_run(&conn, &[message])
            .expect_err("malformed marker must fail preflight");
        let text = format!("{err:#}");
        assert!(text.starts_with("message 1: "), "error was: {text}");
        assert!(
            text.contains("complete ‹XX› byte marker"),
            "error was: {text}"
        );
    }

    #[test]
    fn replacement_preflight_builds_the_complete_candidate_run() {
        let mut conn = serial_draft("active");
        conn.cadence_alignment = crate::core::timing::CadenceAlignment::UtcPhase;
        let prepared =
            prepare_channel_run(&conn, &[message_draft("100")]).expect("valid candidate");

        let (config, schedule) = prepared.into_parts();
        assert_eq!(config.messages.len(), 1);
        assert_eq!(schedule.len(), 1);
        assert_eq!(config.interface, conn.to_config().unwrap());
        assert_eq!(
            schedule.cadence_alignment(),
            crate::core::timing::CadenceAlignment::UtcPhase
        );
    }

    #[test]
    fn malformed_replacement_leaves_the_active_run_unchanged() {
        use std::time::Duration;

        use crate::core::channel::UdpConfig;

        let interface =
            InterfaceConfig::Udp(UdpConfig::unicast("127.0.0.1:49152".parse().unwrap()));
        let conn = ConnDraft::from(&interface);
        let valid = vec![message_draft("1000")];
        let mut supervisor = TalkerSupervisor::new(runner::ObserverPolicy::sampled());
        supervisor.push_slot();
        replace_channel_run(&mut supervisor, 0, "active".to_string(), &conn, &valid)
            .expect("initial run starts");

        let deadline = Instant::now() + Duration::from_secs(1);
        while supervisor.applied_run_config(0).is_none() && Instant::now() < deadline {
            supervisor.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        let applied = supervisor
            .applied_run_config(0)
            .cloned()
            .expect("initial interface opens");

        let malformed = ScheduleDraft {
            payload_kind: draft::PayloadKind::Ascii,
            ascii_text: "broken‹marker".to_string(),
            ..ScheduleDraft::default()
        };
        let error = replace_channel_run(
            &mut supervisor,
            0,
            "replacement".to_string(),
            &conn,
            &[malformed],
        )
        .expect_err("malformed replacement must fail before restart");

        assert!(format!("{error:#}").contains("complete ‹XX› byte marker"));
        assert!(supervisor.is_running(0));
        assert_eq!(supervisor.applied_run_config(0), Some(&applied));

        supervisor.stop_all();
        supervisor.join_all(crate::core::runner::STOP_LIMIT);
    }

    #[test]
    fn the_window_icon_is_a_256_pixel_image() {
        let icon = eframe::icon_data::from_png_bytes(ICON_PNG).expect("the icon decodes");
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(*window_icon(), icon);
    }

    /// The dialogs open beside the open profile, else in the profile folder,
    /// so a profile saved from a new window lands where the command line
    /// finds it by name.
    #[test]
    fn profile_dialogs_open_beside_the_profile_or_in_the_profile_folder() {
        let folder = Path::new("profiles");
        assert_eq!(
            dialog_folder(Some(Path::new("elsewhere/gps.toml")), Some(folder)),
            Some(PathBuf::from("elsewhere"))
        );
        assert_eq!(
            dialog_folder(None, Some(folder)),
            Some(folder.to_path_buf())
        );
        // A bare file name has no folder of its own to open in.
        assert_eq!(
            dialog_folder(Some(Path::new("gps.toml")), Some(folder)),
            Some(folder.to_path_buf())
        );
        assert_eq!(dialog_folder(None, None), None);
    }

    /// The flush is all-or-none and index-preserving: one bad entry aborts
    /// everything with a reason naming it — nothing is silently dropped or
    /// shifted (a filter_map here once lost drafts on Save and made Start
    /// read another channel's messages through compressed indices).
    #[test]
    fn drafts_to_channels_is_all_or_none_with_reasons() {
        let conn = vec![serial_draft("A"), serial_draft("B")];
        let sched = vec![
            vec![message_draft("100")],
            vec![message_draft("100"), message_draft("not-a-number")],
        ];
        let problems = drafts_to_channels(&conn, &sched).unwrap_err();
        assert_eq!(problems.len(), 1);
        assert!(
            problems[0].contains("Channel 2") && problems[0].contains("message 2"),
            "reason names the exact entry: {}",
            problems[0]
        );

        // An invalid interface reports too, without dropping the channel.
        let mut broken = serial_draft("C");
        broken.serial_port.clear();
        let conn = vec![serial_draft("A"), broken];
        let sched = vec![vec![message_draft("100")], vec![message_draft("100")]];
        let problems = drafts_to_channels(&conn, &sched).unwrap_err();
        assert!(problems[0].contains("Channel 2"));

        // Conversion alone is not enough: Save and profile replacement must also
        // reject payloads that core compilation cannot represent safely.
        let malformed = ScheduleDraft {
            payload_kind: draft::PayloadKind::Ascii,
            ascii_text: "broken‹marker".to_string(),
            ..ScheduleDraft::default()
        };
        let problems = drafts_to_channels(&[serial_draft("A")], &[vec![malformed]])
            .expect_err("malformed payload must block the whole conversion");
        assert!(problems[0].contains("complete ‹XX› byte marker"));
    }

    /// TG-7: Save wrote a channel with no messages, which the CLI then
    /// refused to run. Save now refuses it, in the core's words.
    #[test]
    fn a_channel_with_no_messages_cannot_be_saved() {
        let problems = drafts_to_channels(&[serial_draft("A")], &[Vec::new()])
            .expect_err("a channel with no messages cannot run");
        assert_eq!(
            problems,
            ["Channel 1 (\u{201C}A\u{201D}): the channel has no messages"]
        );
    }

    /// A new UDP channel with no port and no messages: Save names both,
    /// not one generic line that hid the second.
    #[test]
    fn save_names_every_problem_when_the_interface_cannot_be_read() {
        let mut udp = ConnDraft::new(ConnKind::Udp);
        udp.name = "U".to_string();
        udp.udp_unicast.addr = "127.0.0.1".to_string();
        udp.udp_unicast.port.clear();
        let problems = drafts_to_channels(&[udp], &[Vec::new()])
            .expect_err("no port and no messages cannot be saved");
        assert_eq!(
            problems,
            [
                "Channel 1 (\u{201C}U\u{201D}): destination port must be 1–65535",
                "Channel 1 (\u{201C}U\u{201D}): the channel has no messages",
            ]
        );
    }

    /// Before the open, the drafts are compared with the start request: as
    /// they were started, nothing is pending, and an edit since is.
    #[test]
    fn only_an_edit_since_the_start_is_pending() {
        let interface = InterfaceConfig::Udp(crate::core::channel::UdpConfig::unicast(
            "127.0.0.1:9".parse().unwrap(),
        ));
        let started = crate::core::supervisor::AppliedRunConfig {
            interface: interface.clone(),
            cadence_alignment: Default::default(),
            messages: vec![message_draft("100").to_message_config().unwrap()],
        };
        let analyses = |draft: &ScheduleDraft| {
            let mut cache = MessageAnalysisCache::default();
            cache.refresh(draft);
            vec![cache]
        };
        let as_started = analyses(&message_draft("100"));
        assert_eq!(
            drift_from(
                &started,
                Some(&interface),
                Some(&as_started),
                Default::default()
            ),
            (false, false),
        );
        let mut payload = message_draft("100");
        payload.hex_data = "CD".to_owned();
        let payload = analyses(&payload);
        assert_eq!(
            drift_from(
                &started,
                Some(&interface),
                Some(&payload),
                Default::default()
            ),
            (false, true),
            "a payload edit waits for Apply & Restart"
        );
    }

    /// TD-1: an interval commit goes live only when it changes the interval
    /// of the same message in the run.
    #[test]
    fn only_a_changed_interval_of_the_same_message_goes_live() {
        let analyses = |intervals: &[&str]| -> Vec<MessageAnalysisCache> {
            intervals
                .iter()
                .map(|interval| {
                    let mut cache = MessageAnalysisCache::default();
                    cache.refresh(&message_draft(interval));
                    cache
                })
                .collect()
        };
        let running: Vec<MessageConfig> = ["100", "200"]
            .iter()
            .map(|interval| message_draft(interval).to_message_config().unwrap())
            .collect();

        let edited = analyses(&["100", "250"]);
        assert!(is_live_interval_change(Some(&edited), &running, 1, 250));
        let unchanged = analyses(&["100", "200"]);
        assert!(
            !is_live_interval_change(Some(&unchanged), &running, 1, 200),
            "an unchanged value would re-phase the message"
        );
        let one_removed = analyses(&["250"]);
        assert!(
            !is_live_interval_change(Some(&one_removed), &running, 0, 250),
            "the editor's first message is the run's second"
        );
        let one_added = analyses(&["100", "200", "300"]);
        assert!(
            !is_live_interval_change(Some(&one_added), &running, 2, 300),
            "the run has no third message"
        );
        let mut other = message_draft("250");
        other.hex_data = "CD".to_owned();
        let mut cache = MessageAnalysisCache::default();
        cache.refresh(&other);
        let content_changed = vec![analyses(&["100"]).remove(0), cache];
        assert!(
            !is_live_interval_change(Some(&content_changed), &running, 1, 250),
            "a message whose content changed is a different message"
        );
    }

    #[test]
    fn drafts_to_channels_preserves_indices_when_valid() {
        let conn = vec![serial_draft("A"), serial_draft("B")];
        let sched = vec![vec![message_draft("100")], vec![message_draft("200")]];
        let channels = drafts_to_channels(&conn, &sched).unwrap();
        assert_eq!(channels.len(), 2);
        assert_eq!(channels[0].name, "A");
        assert_eq!(channels[1].name, "B");
        assert_eq!(channels[1].messages[0].interval_ms, 200);
    }
}
