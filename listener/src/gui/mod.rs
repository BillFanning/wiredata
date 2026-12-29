//! GUI presentation layer (spec §3, listener ADR-008).
//!
//! A thin egui App over the runtime [`bridge`]: on startup it spawns the
//! background [`Driver`](bridge::Driver) (which owns the [`Listener`](crate::runtime::Listener)) and then,
//! each frame, drains [`UiUpdate`](bridge::UiUpdate)s into its [`AppState`] and
//! lays out widgets that read that model and emit [`UiCommand`]s.
//! Per AGENTS §5 this layer never owns the runtime, never does I/O, and never
//! blocks — every runtime touch is a non-blocking channel send. The egui-free,
//! unit-tested pieces live in [`bridge`] and [`state`].

pub mod bind_scope;
pub mod bridge;
mod channels;
pub mod command_lanes;
mod detail;
mod dialogs;
mod icon;
mod linemon;
mod linemon_app;
mod linemon_window;
mod placement;
mod popout;
mod port_list;
pub mod result_slots;

pub mod state;
mod view_prefs;
mod widgets;

use anyhow::anyhow;
use wiredata_ui::selection;

use crate::config::{ChannelConfig, InterfaceConfig};
use crate::core::ChannelId;
use crate::display::{CharacterRendering, DisplayMode, StreamRenderer};

use bridge::{BridgeHandle, UiCommand};

use dialogs::{Answer, Dialogs};
use port_list::PortList;
use state::{AppState, ChannelStatus, ResumeState};
use widgets::{
    config_incomplete, config_needs_restart, status_color, status_glyph, template_for, AddKind,
};

/// Whether `config` opens a serial port. Starting one reads the port list again:
/// a start is often a port plugged back in after a failure, and the list should
/// be current from there.
fn is_serial(config: &ChannelConfig) -> bool {
    matches!(config.interface, InterfaceConfig::Serial(_))
}

/// Detach the inherited console when going graphical. The binary is a
/// console-subsystem app so the headless CLI works when launched from a terminal
/// (output, Ctrl-C, and shell-wait all behave); the cost is that a double-click
/// allocates a console window. Freeing it here removes that empty window for the
/// GUI. A brief console flash on double-click is unavoidable without breaking
/// terminal CLI output, so we accept it. No-op off Windows.
#[cfg(windows)]
fn detach_console() {
    // SAFETY: `FreeConsole` takes no arguments and is always safe to call; it simply
    // detaches the process from its console if it has one.
    unsafe {
        let _ = windows_sys::Win32::System::Console::FreeConsole();
    }
}

#[cfg(not(windows))]
fn detach_console() {}

/// The window size a first launch opens at; later ones open where the window
/// was when it closed (ADR-091).
const DEFAULT_WINDOW_SIZE: [f32; 2] = [1100.0, 740.0];
/// Smallest size the window can be dragged to (a usability floor).
const MIN_WINDOW_SIZE: [f32; 2] = [640.0, 480.0];

pub use linemon_app::run as run_linemon;

/// Launch the graphical interface (§3). Owns the eframe event loop on the calling
/// (main) thread; the runtime bridge runs on its own Tokio thread (ADR-008).
///
/// **Shared GUI-startup funnel (two-binary invariant — see `src/main.rs`).** Both
/// GUI entry points route through here: the `listener-gui.exe` (windows-subsystem)
/// binary, which avoids the brief console-window flash on a double-click, and
/// `listener.exe`'s bare-launch / `--gui` path. Put ALL GUI startup (console detach,
/// logging, window options) in this function so the two binaries stay identical —
/// never in either `main`.
pub fn run() -> anyhow::Result<()> {
    detach_console(); // drop the double-click console before the window opens
                      // §114, §118; non-fatal (§117). Held until the window closes, so the event
                      // log drains and flushes on exit.
    let (event_log, _console) = crate::diagnostics::init_logging();
    let event_log_status = event_log.status();
    let options = eframe::NativeOptions {
        // Opens where it was when it closed (ADR-091), from listener's own
        // record, applied before the window exists, so it does not jump.
        viewport: placement::restore(
            APP_ID,
            egui::ViewportBuilder::default()
                // Title carries the version, like talker's. The `run_native`
                // app name stays the bare "Listener" — eframe keys its storage
                // location on it, so changing it would orphan persisted
                // settings.
                .with_title(format!("Listener v{}", env!("CARGO_PKG_VERSION")))
                .with_icon(icon::listener())
                .with_inner_size(DEFAULT_WINDOW_SIZE)
                .with_min_inner_size(MIN_WINDOW_SIZE),
        ),
        // eframe's own restore of the window's geometry comes after the
        // window is shown, so the window appeared at the default size and then
        // jumped: the double frame/title-bar flash on launch. It stays off;
        // `placement` restores the geometry before the window is shown.
        persist_window: false,
        ..Default::default()
    };
    let result = eframe::run_native(
        APP_ID,
        options,
        Box::new(|cc| {
            apply_style(&cc.egui_ctx);
            // The driver wakes the UI by requesting a repaint when it pushes an
            // update, so a streaming source refreshes without busy-polling.
            // Coalesced (wiredata-ui): any number of pushes between frames —
            // a poll pass emits stats/snapshot/delta per channel — cost one
            // winit wake instead of one each.
            let repaint = wiredata_ui::repaint::RepaintCoalescer::for_ctx(cc.egui_ctx.clone());
            let notify = std::sync::Arc::clone(&repaint);
            let bridge = bridge::spawn(move || notify.notify()).map_err(
                |e| -> Box<dyn std::error::Error + Send + Sync> {
                    format!("failed to start the runtime bridge: {e}").into()
                },
            )?;
            Ok(Box::new(ListenerApp::new(
                bridge,
                repaint,
                &cc.egui_ctx,
                cc.storage,
                event_log_status,
            )))
        }),
    )
    .map_err(|e| anyhow!("{e}"));
    if let Err(error) = &result {
        report_startup_failure(
            "Listener",
            error,
            Some(
                "For headless use, run listener from a terminal with a source \
                 (--udp, --serial or --profile), or with --cli.",
            ),
        );
    }
    drop(event_log);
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

/// Apply the app's base style. This fork keeps visuals *per theme* and the active
/// theme separately, so a plain `set_global_style` is ignored — visuals must go
/// through `set_visuals_of` + `set_theme` and sizes through `all_styles_mut` (the
/// same path talker uses). Sets the Noto font, a light theme with the grey backdrop
/// and darker/heavier text, and a nudged text size — no custom UI scale (the OS DPI
/// drives scaling, see below), and no 3-D / outline / button-sizing overrides.
pub(super) fn apply_style(ctx: &egui::Context) {
    // No custom UI scale: the OS DPI setting drives sizing. (We deliberately do not
    // call `set_pixels_per_point` / `set_zoom_factor` — overriding the scale here both
    // ignores the user's system setting and gets persisted into eframe storage, where
    // a stale value then sticks across launches. Text size is nudged by the shared
    // style tweaks instead.)

    // The shared wiredata look (ADR-019): fonts, both themes' visuals, and the
    // style tweaks come from `wiredata-ui` so talker and listener read as one
    // product. Which theme is *active* is restored in `ListenerApp::new`.
    wiredata_ui::install_chrome(ctx);
}

/// The eframe application root: the runtime bridge, the folded view-model, the
/// selected channel, and the add-channel form's draft state.
/// The name eframe keys listener's storage on.
const APP_ID: &str = "Listener";

// Only one identity-changing request may be awaiting the reliable driver reply.
// No optimistic changes to Save's destination or to the recent list.
enum ProfileRequest {
    Load(std::path::PathBuf),
    Resume(std::path::PathBuf),
    Save,
    New,
}

struct ListenerApp {
    bridge: BridgeHandle,
    /// Where the window is, saved with the rest of the GUI state (ADR-091).
    placement: wiredata_ui::placement::PlacementWatch,
    /// The driver's repaint coalescer (shared with the bridge callback);
    /// re-armed at the top of each frame, before the update drain.
    repaint: std::sync::Arc<wiredata_ui::repaint::RepaintCoalescer>,
    state: AppState,
    selected: Option<ChannelId>,
    /// Last selection sent to the driver, so we only send `Select` on change. The
    /// driver full-snapshots only the selected channel (the rest get cheap stats).
    last_selected_sent: Option<ChannelId>,
    /// A working copy of the selected channel's config, edited in the Configure
    /// section and sent on Apply.
    edit_draft: Option<(ChannelId, ChannelConfig)>,
    /// Drafts of channels that are not selected, kept while they hold edits
    /// that are not yet applied, so switching channels loses nothing typed.
    parked_drafts: std::collections::HashMap<ChannelId, ChannelConfig>,
    /// What the edit draft's boxes would have refused when it was last
    /// checked, kept until the draft or another channel's name changes.
    refusal_cache: Option<detail::RefusalCache>,
    /// A pending "remove this channel?" confirmation (#1); `Some` while the dialog
    /// is up.
    confirm_remove: Option<ChannelId>,
    /// One-shot: open the Configure section on the next frame because focus moved to
    /// an unconfigured/faulted channel that needs attention.
    force_config_open: bool,
    /// Why the last in-progress rename was not committed, shown by the Name field:
    /// it duplicated another channel's name (§6, ADR-014), or a rotating
    /// recording could not use it in a filename (§59, §71).
    name_problem: Option<&'static str>,
    /// Per-kind monotonic counter for default channel names (§6): the Nth UDP channel is
    /// `UDP_Channel<N>`. Counts up and is **never** reused — deleting `UDP_Channel2` does
    /// not free the number 2; the next UDP add is 3. Each kind counts independently.
    channel_seq: std::collections::HashMap<AddKind, u32>,
    /// Whether the channel-list (tabs) column is collapsed to a thin strip (#1).
    channels_collapsed: bool,
    /// `true` = dark theme, `false` = light (the default). Persisted; toggled
    /// from the shared ◐ button in the channel-list header. The visuals for
    /// both themes come from `wiredata-ui` (ADR-019); chrome colors follow the
    /// active theme via `wiredata_ui::palette::active`.
    dark_mode: bool,
    /// Available serial port names for the serial port dropdown (§14.4), `None`
    /// until the first list arrives. Refreshed on demand via the ⟳ button.
    serial_ports: Option<Vec<String>>,
    /// Lists the serial ports on a helper thread, never on this one.
    port_list: PortList,
    /// The read count of the list in `serial_ports`.
    port_list_seen: u64,
    /// The channel last shown in the detail pane, and whether it showed a
    /// serial port problem, so the list is read again as one comes or goes.
    port_problem_seen: Option<(ChannelId, bool)>,
    /// Memoized stream-view rows for the detail pane. The scrollback can reach the
    /// 256 KB scroll cap, so rendering + line-splitting it every frame (even at
    /// 5 Hz) is wasteful and, with a non-virtualized layout, was stalling the UI
    /// (regression after the stream-only split). We recompute only when the inputs
    /// change; `show_rows` then lays out just the visible rows.
    stream_cache: Option<StreamRenderCache>,
    /// One-shot: on the next render of this channel's stream view, jump the
    /// scroll to the bottom. Set by the Resume button — egui's
    /// `stick_to_bottom` disengages when the user scrolls up (which is what
    /// Pause is for), so Resume forces the view back onto the newest bytes,
    /// where stickiness re-latches on its own.
    resume_scroll_bottom: Option<ChannelId>,
    /// The open pop-out windows, one per channel at most (spec §50.4). Kept
    /// nowhere: not in a profile, not in eframe storage.
    popouts: Vec<popout::Popout>,
    /// The channels with a pop-out as last sent to the driver, in a fixed order,
    /// so `SetPopouts` goes out only when the set changes.
    last_popouts_sent: Vec<ChannelId>,
    /// The profile file the workspace is currently associated with (last saved or
    /// loaded). `Save` writes here silently; `Save As…` always re-prompts. `None`
    /// until the first save/load, so the first `Save` falls through to a picker.
    current_profile_path: Option<std::path::PathBuf>,
    profile_request: Option<ProfileRequest>,
    /// The native dialog that is open.
    dialogs: Dialogs,
    /// The profile to resume when Listener starts (ADR-045), registered from the
    /// Profile menu. Kept in application state, never in a profile.
    resume_profile: Option<std::path::PathBuf>,
    /// Recently saved/loaded profile paths, most-recent-first (capped). Listed at the
    /// top of the Profile menu for one-click reload. Session-scoped for now.
    recent_profiles: Vec<std::path::PathBuf>,
    /// A UI command the bridge could not accept (§99 non-blocking send): the
    /// user's click did nothing, which must be *visible*, not just a tracing
    /// warning — a silently dropped "Stop all" cost a debugging session once.
    /// Shown as a top banner; auto-expires, or dismiss by button.
    command_drop: Option<(String, std::time::Instant)>,
    /// The persistent event log's status (§118). A problem is shown as a
    /// lasting top banner: unattended logging that silently stopped saving
    /// its log would leave nothing to diagnose later.
    event_log: crate::diagnostics::EventLogStatus,
}

/// How long the dropped-command banner stays up if not dismissed.
const COMMAND_DROP_NOTICE_TTL: std::time::Duration = std::time::Duration::from_secs(8);

/// How many recent profiles to keep in the Profile menu.
pub(super) const MAX_RECENT_PROFILES: usize = 8;

/// Incrementally maintained, line-split render of a channel's accumulated
/// stream bytes for the live viewer.
///
/// The earlier cache re-rendered the **whole** retained window (up to the
/// 256 KB scroll cap) and re-split every row each time the stream cursor advanced —
/// O(buffer) per accepted delta at up to the 5 Hz poll rate, a milder
/// recurrence of the symptom ADR-011 removed. Now only the **new** bytes are
/// rendered, through a persistent [`StreamRenderer`] (ADR-018 — the same
/// carry/tab-column/hex-continuation state the `.disp` recorder uses, so the
/// incremental output equals a one-shot render; chunking-invariance is pinned
/// by the renderer's own tests), and appended as rows. Front rows are trimmed
/// in per-append batches as the byte window evicts.
///
/// A full rebuild happens only when a **setting** changes (channel selection,
/// view mode, ctrl-chars, wrap width), when a Mark appears for (or is pruned
/// from) an already-rendered offset, or when the stream resets/evicts past
/// the rendered point. `wrap_cols` is the wrap width in monospace columns:
/// rows are pre-wrapped so each is exactly one visual line (uniform height),
/// which lets the viewer both soft-wrap *and* virtualize with `show_rows`.
struct StreamRenderCache {
    channel: ChannelId,
    mode: DisplayMode,
    chars: CharacterRendering,
    wrap_cols: usize,
    /// Hex grouping and resolved line length the cached rows were rendered at.
    ///
    /// Part of the rebuild key because they change the *text* of rows already
    /// rendered, not just the text of rows to come — without them, changing the
    /// grouping restyled only newly arriving bytes and left the scrollback in
    /// the old shape until something else forced a rebuild.
    hex_bytes_per_group: usize,
    hex_bytes_per_line: usize,
    /// Signature of the marks already spliced into rendered rows (offset <
    /// `rendered_cursor`). A change — a late mark for an already-rendered
    /// byte, or front-pruning of the mark list — forces a rebuild; marks for
    /// not-yet-rendered bytes ride the incremental path.
    history_marks_sig: u64,
    /// The channel's `marks_version` at the last refresh. The signature above
    /// is recomputed only when this moved — an idle frame compares two u64s
    /// instead of re-hashing the whole mark history.
    marks_version: u64,
    /// Absolute stream offset rendered so far (== the view's `stream_cursor`
    /// at the last refresh).
    rendered_cursor: u64,
    /// The persistent incremental renderer (ADR-018 state).
    renderer: StreamRenderer,
    rows: Vec<String>,
    /// Per-append trim accounting: (`end_offset`, rows owned). When the byte
    /// window's start passes a batch's end offset, its rows are dropped from
    /// the front. Ownership is kept exact across the open-row seam (an append
    /// pops the previous open row, so the previous batch is debited one).
    row_batches: std::collections::VecDeque<(u64, usize)>,
}

/// eframe storage key for the persisted recent-profiles list (newline-joined paths).
const RECENT_PROFILES_KEY: &str = "recent_profiles";
/// eframe storage key for the profile to resume on launch (a path; empty for
/// none). ADR-045.
const RESUME_PROFILE_KEY: &str = "listener.resume_profile";
/// eframe storage key for the dark-theme preference ("true"/"false"; same key
/// talker uses). Light is the default.
const DARK_MODE_KEY: &str = "dark_mode";

impl ListenerApp {
    fn new(
        bridge: BridgeHandle,
        repaint: std::sync::Arc<wiredata_ui::repaint::RepaintCoalescer>,
        ctx: &egui::Context,
        storage: Option<&dyn eframe::Storage>,
        event_log: crate::diagnostics::EventLogStatus,
    ) -> Self {
        // Restore the recent-profiles list from eframe storage (survives restarts).
        let recent_profiles = storage
            .and_then(|s| s.get_string(RECENT_PROFILES_KEY))
            .map(|s| {
                s.lines()
                    .filter(|l| !l.is_empty())
                    .map(std::path::PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        // Restore the theme preference (light default) and activate it —
        // both visuals were installed by `apply_style`; this only picks.
        let dark_mode = storage
            .and_then(|s| s.get_string(DARK_MODE_KEY))
            .map(|v| v == "true")
            .unwrap_or(false);
        ctx.set_theme(if dark_mode {
            egui::ThemePreference::Dark
        } else {
            egui::ThemePreference::Light
        });
        let resume_profile = storage
            .and_then(|s| s.get_string(RESUME_PROFILE_KEY))
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from);
        let port_list = PortList::default();
        {
            let repaint = std::sync::Arc::clone(&repaint);
            port_list.set_notify(std::sync::Arc::new(move || repaint.notify()));
        }
        port_list.refresh();
        let mut app = Self {
            bridge,
            repaint,
            state: AppState::default(),
            selected: None,
            last_selected_sent: None,
            edit_draft: None,
            parked_drafts: std::collections::HashMap::new(),
            refusal_cache: None,
            confirm_remove: None,
            force_config_open: false,
            name_problem: None,
            channel_seq: std::collections::HashMap::new(),
            channels_collapsed: false,
            dark_mode,
            serial_ports: None,
            port_list,
            port_list_seen: 0,
            port_problem_seen: None,
            stream_cache: None,
            resume_scroll_bottom: None,
            popouts: Vec::new(),
            last_popouts_sent: Vec::new(),
            current_profile_path: None,
            profile_request: None,
            dialogs: Dialogs::default(),
            resume_profile,
            recent_profiles,
            command_drop: None,
            event_log,
            placement: wiredata_ui::placement::PlacementWatch::default(),
        };
        // Resume on launch (ADR-045): the driver checks the registered profile,
        // opening nothing; the countdown follows only if the check passes.
        if let Some(path) = app.resume_profile.clone() {
            app.state.start_resume_check();
            app.send(UiCommand::CheckResume(path));
        }
        app.refresh_local_addresses();
        app
    }

    /// Record a profile path as recently used: move/insert it at the front, dedup, and
    /// cap the list. Called on every save/load so the Profile menu's recents are live.
    pub(super) fn remember_recent_profile(&mut self, path: std::path::PathBuf) {
        self.recent_profiles.retain(|p| p != &path);
        self.recent_profiles.insert(0, path);
        self.recent_profiles.truncate(MAX_RECENT_PROFILES);
    }

    /// Ask for a fresh port list. It arrives on a later frame.
    pub(super) fn refresh_serial_ports(&mut self) {
        self.port_list.refresh();
    }

    /// Ask the driver to list the host's local addresses for the UDP bind
    /// choice (§15). The OS is asked off the UI thread; the list arrives as an
    /// update.
    pub(super) fn refresh_local_addresses(&mut self) {
        self.send(UiCommand::ListLocalAddresses);
    }

    /// Drain every pending update into the view-model (non-blocking, §99). A newly
    /// added channel takes focus; a removed one that was selected clears it.
    fn drain_updates(&mut self) {
        while let Ok(update) = self.bridge.updates.try_recv() {
            use bridge::UiUpdate;
            match &update {
                UiUpdate::ProfileLoaded(_) => {
                    self.dialogs.workspace_replaced();
                    if let Some(ProfileRequest::Load(path) | ProfileRequest::Resume(path)) =
                        self.profile_request.take()
                    {
                        self.current_profile_path = Some(path.clone());
                        self.remember_recent_profile(path);
                    }
                }
                UiUpdate::ProfileSaved(path) => {
                    self.profile_request = None;
                    self.current_profile_path = Some(path.clone());
                    self.remember_recent_profile(path.clone());
                }
                UiUpdate::ProfileNew => {
                    self.dialogs.workspace_replaced();
                    self.profile_request = None;
                    self.current_profile_path = None;
                }
                UiUpdate::ResumeChecked(_, Err(_))
                    if matches!(self.profile_request, Some(ProfileRequest::Resume(_))) =>
                {
                    self.profile_request = None;
                }
                UiUpdate::ProfileError(_) => {
                    self.profile_request = None;
                }
                bridge::UiUpdate::ChannelAdded(id, ..) => self.selected = Some(*id),
                // When the selected channel goes away, fall back to the one above it
                // (or below, if it was the first) instead of clearing focus (#2).
                // A refused rename: the Name box shows the draft, so the kept
                // name goes back there too, or a Start would carry the refused one.
                bridge::UiUpdate::RenameRefused(id, kept, _) => {
                    let kept = crate::core::ChannelName::new(kept.clone());
                    if let Some((_, draft)) = self.edit_draft.as_mut().filter(|(e, _)| e == id) {
                        draft.name = kept.clone();
                    }
                    if let Some(draft) = self.parked_drafts.get_mut(id) {
                        draft.name = kept;
                    }
                }
                bridge::UiUpdate::ChannelRemoved(id) => {
                    self.parked_drafts.remove(id);
                    if self.selected == Some(*id) {
                        self.selected = self.state.neighbor(*id);
                    }
                }
                _ => {}
            }
            self.state.apply(update);
        }
    }

    /// Send a command to the driver. Non-blocking: a full command channel drops the
    /// command rather than stalling the UI thread (AGENTS §5). A drop is surfaced in
    /// the [`Self::command_drop`] banner *and* logged — it means the driver is
    /// saturated or gone, and the user's click did nothing; silence here cost a
    /// debugging session once (Stop all, before batching).
    /// Queue a state the driver should hold, such as the selection: unlike a
    /// click, it is sent again on the next frame until it is queued, so the
    /// caller records it as sent only when this returns `true` (LG-6). A
    /// refusal shows the banner but is not logged, since it repeats each
    /// frame until the queue has room.
    pub(super) fn sync(&mut self, command: UiCommand) -> bool {
        let queued = self.bridge.commands.try_send(command).is_ok();
        if !queued {
            self.command_drop = Some((
                "the window could not reach the runtime (it is busy or stopped) — trying again"
                    .to_owned(),
                std::time::Instant::now(),
            ));
        }
        queued
    }

    pub(super) fn send(&mut self, command: UiCommand) {
        let request = match &command {
            UiCommand::Resume(path) => Some(ProfileRequest::Resume(path.clone())),
            UiCommand::LoadProfile(path) => Some(ProfileRequest::Load(path.clone())),
            UiCommand::SaveProfile(_) => Some(ProfileRequest::Save),
            UiCommand::NewProfile => Some(ProfileRequest::New),
            _ => None,
        };
        let resume = matches!(command, UiCommand::Resume(_) | UiCommand::CheckResume(_));
        if request.is_some() && self.profile_request.is_some() {
            self.command_drop = Some((
                "Profile operation still in progress. Retry when it finishes.".into(),
                std::time::Instant::now(),
            ));
            if resume {
                self.state.refuse_resume("Profile operation in progress. Open the profile manually to retry when it finishes.".into());
            }
            return;
        }
        if let Err(e) = self.bridge.commands.try_send(command) {
            if resume {
                self.state.refuse_resume(
                    "Runtime busy or stopped. Open the profile manually to retry.".into(),
                );
            }
            tracing::warn!("UI command dropped ({e}) — the driver is busy or stopped; retry");
            self.command_drop = Some((
                "a command was not delivered (the runtime is busy or stopped) — \
                 the last click did nothing; retry it"
                    .to_owned(),
                std::time::Instant::now(),
            ));
        } else if let Some(request) = request {
            // Explicit workspace replacement cancels startup intent, including
            // a check whose result has not reached the GUI yet.
            if matches!(request, ProfileRequest::Load(_) | ProfileRequest::New)
                && matches!(
                    self.state.resume(),
                    ResumeState::Checking | ResumeState::Counting { .. }
                )
            {
                self.state.clear_resume();
            }
            self.profile_request = Some(request);
        }
    }

    /// The event log banner (§118): a lasting top strip while the persistent
    /// event log cannot be written, or once any of its lines were lost. It is
    /// not dismissable, because the condition it reports is still true.
    fn show_event_log_banner(&mut self, ui: &mut egui::Ui) {
        // Tended in `logic`, which runs while the window is minimized too.
        let problem = self.event_log.problem();
        let lost = self.event_log.lost_entries();
        if problem.is_none() && lost == 0 {
            return;
        }
        let mut message = match &problem {
            Some(problem) => format!("The event log is not being saved: {problem}"),
            None => "The event log could not keep up".to_owned(),
        };
        if lost > 0 {
            message.push_str(&format!(" — {lost} log lines were not saved"));
        }
        egui::Panel::top("event_log_notice")
            .resizable(false)
            .show_inside(ui, |ui| {
                wiredata_ui::diagnostics::attention_label(
                    ui,
                    &message,
                    wiredata_ui::diagnostics::SignalTone::Warning,
                );
            });
    }

    /// Resuming the registered profile on launch (ADR-045): the countdown with
    /// Cancel, why nothing started, or when it resumed. When the countdown
    /// runs out, the resume is sent from here.
    /// What must happen with nobody watching: the resume countdown (ADR-045)
    /// and turning a failed event log back on about once a minute (§118).
    /// eframe skips `ui` while the window is minimized, and both ran there,
    /// so a station started minimized after a reboot never resumed, and a
    /// minimized run's event log stayed off (LG-2). `logic` runs either way.
    fn tend_unattended(&mut self, ctx: &egui::Context) {
        let now = std::time::Instant::now();
        if let Some(path) = self.state.resume_due(now) {
            self.send(UiCommand::Resume(path));
        }
        if matches!(self.state.resume(), ResumeState::Counting { .. }) {
            // Keep the count moving without input.
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        // Tending turns a failed log back on once a minute and writes the
        // line that marks the gap.
        let _ = self.event_log.tend(now);
        if self.event_log.problem().is_some() {
            // An idle window would otherwise not wake, and so not retry.
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
    }

    fn show_resume_banner(&mut self, ui: &mut egui::Ui) {
        // The countdown itself runs in `logic`; this only draws it.
        let (message, button) = match self.state.resume() {
            ResumeState::Idle | ResumeState::Checking => return,
            ResumeState::Counting { name, until, .. } => {
                let left = until.saturating_duration_since(std::time::Instant::now());
                (
                    format!(
                        "Resuming \u{201C}{name}\u{201D} in {} s",
                        left.as_secs() + u64::from(left.subsec_nanos() > 0)
                    ),
                    "Cancel",
                )
            }
            ResumeState::Resuming => ("Resuming…".to_owned(), "Dismiss"),
            ResumeState::Refused(why) => (format!("\u{26A0} Did not resume: {why}"), "Dismiss"),
            ResumeState::Resumed(name, at) => {
                let at = jiff::tz::TimeZone::system()
                    .to_datetime(crate::core::timing::to_timestamp(*at));
                (
                    format!(
                        "Resumed \u{201C}{name}\u{201D} automatically at {:02}:{:02}",
                        at.hour(),
                        at.minute()
                    ),
                    "Dismiss",
                )
            }
        };
        let clicked = egui::Panel::top("resume_notice")
            .resizable(false)
            .show_inside(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(message);
                    ui.button(button).clicked()
                })
                .inner
            })
            .inner;
        if clicked {
            self.state.clear_resume();
        }
    }

    /// The one-line bar across the bottom of the window, as in Talker: every
    /// channel's state, the bytes received, the warning and error totals, and
    /// the profile's path (§3.2).
    fn show_status_bar(&mut self, ui: &mut egui::Ui) {
        use wiredata_ui::hover::{Hover, ShowHover};
        const RECEIVED_HOVER: Hover = Hover::new(
            "The bytes received since each channel last started, across all channels.\n\n\
             These are the byte counts on the channel rows, added up.",
        );
        const ERRORS_HOVER: Hover = Hover::new(
            "Diagnostics entries at the Error level, from every channel since it last started.\n\n\
             These are the error counts on the channel rows, added up. Each channel's \
             Diagnostics lists them.",
        );
        const WARNINGS_HOVER: Hover = Hover::new(
            "Diagnostics entries at the Warning level, from every channel since it last started.\n\n\
             These are the warning counts on the channel rows, added up. Each channel's \
             Diagnostics lists them.",
        );
        let statuses: Vec<ChannelStatus> = self.state.channels().map(|v| v.status).collect();
        let (bytes, warnings, errors) = self
            .state
            .channels()
            .fold((0u64, 0usize, 0usize), |(b, w, e), v| {
                (b + v.bytes_total, w + v.warnings, e + v.errors)
            });
        let profile = self
            .current_profile_path
            .as_ref()
            .map(|path| path.display().to_string());
        egui::Panel::bottom("status_bar").show_inside(ui, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                // The colour is on the glyph only; the words carry the state
                // without it, as in Talker.
                let (glyph, size) = status_glyph(widgets::summary_status(&statuses));
                widgets::paint_glyph(
                    ui,
                    glyph,
                    size,
                    status_color(
                        widgets::summary_status(&statuses),
                        wiredata_ui::palette::active(ui),
                    ),
                );
                ui.label(widgets::run_summary(&statuses));
                ui.separator();
                ui.label(format!("Received: {}", widgets::human_bytes(bytes)))
                    .on_hover(&RECEIVED_HOVER);
                ui.separator();
                ui.label(format!("Errors: {errors}"))
                    .on_hover(&ERRORS_HOVER);
                ui.separator();
                ui.label(format!("Warnings: {warnings}"))
                    .on_hover(&WARNINGS_HOVER);
                if let Some(display) = &profile {
                    ui.separator();
                    ui.label(display).on_hover_text(display);
                }
            });
            ui.add_space(2.0);
        });
    }

    /// Lasting recording faults (§56.1): "recording unstable" stays on screen
    /// until it clears, whichever Channel is selected, rather than scrolling
    /// away in the log. The glyph and the words carry the fault; the colour
    /// only reinforces them.
    fn show_recording_faults_banner(&mut self, ui: &mut egui::Ui) {
        let lines = self.state.lasting_recording_faults();
        if lines.is_empty() {
            return;
        }
        egui::Panel::top("recording_faults_notice")
            .resizable(false)
            .show_inside(ui, |ui| {
                for line in lines {
                    wiredata_ui::diagnostics::attention_label(
                        ui,
                        &line,
                        wiredata_ui::diagnostics::SignalTone::Fault,
                    );
                }
            });
    }

    /// The dropped-command banner (see [`Self::send`]): a top strip in the
    /// warning color, dismissable, auto-expiring after
    /// [`COMMAND_DROP_NOTICE_TTL`]. Drawn before the panels so it pushes the
    /// whole workspace down — impossible to miss, gone when stale.
    fn show_command_drop_banner(&mut self, ui: &mut egui::Ui) {
        let Some((message, at)) = &self.command_drop else {
            return;
        };
        if at.elapsed() > COMMAND_DROP_NOTICE_TTL {
            self.command_drop = None;
            return;
        }
        let message = message.clone();
        let dismissed = egui::Panel::top("command_drop_notice")
            .resizable(false)
            .show_inside(ui, |ui| {
                ui.horizontal(|ui| {
                    wiredata_ui::diagnostics::attention_label(
                        ui,
                        &message,
                        wiredata_ui::diagnostics::SignalTone::Warning,
                    );
                    ui.button("Dismiss").clicked()
                })
                .inner
            })
            .inner;
        if dismissed {
            self.command_drop = None;
        }
    }

    /// Add a fresh channel of `kind` (from the "Add" menu by the list heading). It is
    /// auto-selected, and configured in the Configure section above the view. The default
    /// name is `<base><N>` (e.g. `UDP_Channel3`), where `N` is a per-kind monotonic
    /// counter that is **never reused** — deleting a channel does not free its number
    /// (§6, ADR-014). Each kind counts independently.
    pub(super) fn add_channel(&mut self, kind: AddKind) {
        let mut config = template_for(kind);
        config.name = self.next_channel_name(kind, config.name.as_str());
        self.send(UiCommand::AddChannel(Box::new(config)));
    }

    /// The next default name for `kind`: `<base><seq>` with a per-kind monotonic, never-
    /// reused sequence (§6, ADR-014). If that name somehow already exists (e.g. a loaded
    /// profile used it), keep advancing the counter until it is free — still never
    /// reusing a lower number.
    fn next_channel_name(&mut self, kind: AddKind, base: &str) -> crate::core::ChannelName {
        let taken: std::collections::HashSet<String> = self
            .state
            .channels()
            .map(|v| v.name.to_ascii_lowercase())
            .collect();
        loop {
            let seq = self.channel_seq.entry(kind).or_insert(0);
            *seq += 1;
            let candidate = format!("{base}{seq}");
            if !taken.contains(&candidate.to_ascii_lowercase()) {
                return crate::core::ChannelName::new(candidate);
            }
        }
    }

    /// Re-seed the edit draft from the selected channel's config whenever the
    /// selection changes, so the Configure section edits a fresh working copy.
    pub(super) fn sync_edit_draft(&mut self, id: ChannelId) {
        if self.edit_draft.as_ref().map(|(eid, _)| *eid) != Some(id) {
            if let Some(view) = self.state.channel(id) {
                // Put the old channel's draft aside if it holds unapplied edits.
                if let Some((old, draft)) = self.edit_draft.take() {
                    if let Some(stored) = self.state.channel(old).map(|v| &v.config) {
                        park_draft(&mut self.parked_drafts, old, draft, stored);
                    }
                }
                let draft = draft_for(self.parked_drafts.remove(&id), &view.config);
                // Pop the Configure section open when focus lands on a channel that
                // still needs setup (missing port) or is faulted (e.g. a bind
                // conflict) — so the fix is right there, not hidden behind a header.
                self.force_config_open =
                    config_incomplete(&draft) || view.status == ChannelStatus::Faulted;
                self.edit_draft = Some((id, draft));
                self.name_problem = None; // clear any stale rename warning on switch
            }
        }
    }

    /// Start a channel on the config currently in the editor (the unified "go" action,
    /// also reached as "Apply & Restart" / "Retry"). Commits the edited config and
    /// starts in one server-side step (`CommitAndStart` → `commit_and_start`), so Start
    /// can never run on a stale config and the Faulted/Running→restart sequencing lives
    /// in the runtime. Refuses, with an inline complaint, if the config is incomplete —
    /// e.g. a UDP channel with no port would otherwise bind an ephemeral port and
    /// silently "run" (#3, #6).
    pub(super) fn try_start(&mut self, id: ChannelId) {
        let Some(config) = self.start_config(id) else {
            return;
        };
        // Optimistically clear the prior error on a (re)start click, so a stale fault
        // message doesn't linger until the ChannelStarted echo arrives. A fresh fault
        // re-sets it if the restart fails again.
        if let Some(view) = self.state.channel_mut(id) {
            view.last_error = None;
        }
        if is_serial(&config) {
            self.refresh_serial_ports();
        }
        self.send(UiCommand::CommitAndStart {
            id,
            config: Some(Box::new(config)),
            start: true,
        });
    }

    /// The config to start channel `id` with: the edit draft if one is loaded for this
    /// channel (what the editor shows), else its committed config. Returns `None` —
    /// raising an inline "unconfigured" complaint — if that config is incomplete (e.g.
    /// a UDP channel with no port, which would otherwise bind an ephemeral port and
    /// silently "run", #3/#6). Shared by `try_start` and `start_all` so both honor the
    /// same draft-preference and validation rule.
    fn start_config(&mut self, id: ChannelId) -> Option<ChannelConfig> {
        let stored = &self.state.channel(id)?.config;
        let config = match (&self.edit_draft, self.parked_drafts.get(&id)) {
            (Some((eid, cfg)), _) if *eid == id => with_live_view(cfg.clone(), stored),
            (_, Some(parked)) => with_live_fields(parked.clone(), stored),
            _ => stored.clone(),
        };
        if config_incomplete(&config) {
            self.complain_unconfigured(id);
            return None;
        }
        Some(config)
    }

    /// "Start all": validate every Stopped channel the same way `try_start` does
    /// (inline complaint for an unconfigured one), and send the ready ones as a single
    /// `StartAll` batch. One command, not a 2N `Reconfigure`+`Start` burst — a burst
    /// could overflow the bounded command channel and silently drop starts.
    pub(super) fn start_all(&mut self) {
        let mut batch = Vec::new();
        for id in self.state.startable_channel_ids() {
            if let Some(config) = self.start_config(id) {
                batch.push((id, Box::new(config)));
            }
        }
        if !batch.is_empty() {
            if batch.iter().any(|(_, config)| is_serial(config)) {
                self.refresh_serial_ports();
            }
            self.send(UiCommand::StartAll(batch));
        }
    }

    /// Surface an "unconfigured" complaint for a channel inline (red ⚠ line) and open
    /// its Configure section if it's the one in view.
    fn complain_unconfigured(&mut self, id: ChannelId) {
        self.state.apply(bridge::UiUpdate::ChannelError(
            id,
            "Not configured — set a port before starting.".to_string(),
        ));
        if self.selected == Some(id) {
            self.force_config_open = true;
        }
    }

    /// Ask for a native dialog, unless another workspace is on its way: the
    /// answer would come back about channels that are no longer there.
    pub(super) fn ask(&mut self, ask: dialogs::Ask) {
        if matches!(
            self.profile_request,
            Some(ProfileRequest::Load(_) | ProfileRequest::Resume(_) | ProfileRequest::New)
        ) {
            self.command_drop = Some((
                "Profile operation still in progress. Retry when it finishes.".into(),
                std::time::Instant::now(),
            ));
            return;
        }
        self.dialogs.ask(ask);
    }

    /// Act on what the user chose in a native dialog.
    fn dialog_answered(&mut self, answer: Answer) {
        match answer {
            Answer::Load(path) => self.load_profile_path(path),
            Answer::Save(path) => {
                self.send(UiCommand::SaveProfile(path));
            }
            Answer::New => {
                self.send(UiCommand::NewProfile);
            }
            Answer::Destination { channel, tap, path } => {
                self.set_recording_destination(channel, tap, path);
            }
            Answer::Outdated => {
                self.command_drop = Some((
                    "Another profile replaced the channels while a dialog was open, so \
                     your answer was not used. Try again."
                        .into(),
                    std::time::Instant::now(),
                ));
            }
        }
    }

    /// Ctrl+S (Cmd+S on macOS) saves the profile as Profile → Save does, as
    /// in talker.
    fn handle_save_key(&mut self, ctx: &egui::Context) {
        let save = ctx.input(|i| {
            (i.modifiers.ctrl || i.modifiers.mac_cmd)
                && !i.modifiers.shift
                && i.key_pressed(egui::Key::S)
        });
        if save {
            self.save_profile();
        }
    }

    /// Tab-style keyboard switching between channels (#3): Ctrl+Tab / Ctrl+Shift+Tab
    /// cycle forward / back (wrapping), like editor tabs. No-op with no selection.
    fn handle_tab_keys(&mut self, ctx: &egui::Context) {
        let (tab, shift, ctrl) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::Tab),
                i.modifiers.shift,
                i.modifiers.ctrl,
            )
        });
        if tab && ctrl {
            let next = match self.selected {
                Some(id) => self.state.cycle(id, !shift),
                None => self.state.first(),
            };
            if next.is_some() {
                self.selected = next;
            }
        }
    }

    /// The "are you sure?" dialog for Remove (#1). A modal so it can't be ignored;
    /// confirming sends the removal (focus then falls to the neighbour, #2).
    fn show_remove_confirm(&mut self, ctx: &egui::Context) {
        let Some(id) = self.confirm_remove else {
            return;
        };
        let name = self
            .state
            .channel(id)
            .map(|v| v.name.clone())
            .unwrap_or_default();
        match wiredata_ui::dialog::confirm_remove_channel(ctx, &name) {
            wiredata_ui::dialog::Confirm::Pending => {}
            wiredata_ui::dialog::Confirm::Cancelled => self.confirm_remove = None,
            wiredata_ui::dialog::Confirm::Confirmed => {
                self.send(UiCommand::RemoveChannel(id));
                self.confirm_remove = None;
            }
        }
    }
}

impl eframe::App for ListenerApp {
    /// Persist the recent-profiles list (eframe calls this periodically and on exit),
    /// so the Profile menu's recents survive a restart. Paths are newline-joined.
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let joined = self
            .recent_profiles
            .iter()
            .filter_map(|p| p.to_str())
            .collect::<Vec<_>>()
            .join("\n");
        storage.set_string(RECENT_PROFILES_KEY, joined);
        storage.set_string(DARK_MODE_KEY, self.dark_mode.to_string());
        let resume = self
            .resume_profile
            .as_deref()
            .and_then(std::path::Path::to_str)
            .unwrap_or_default();
        storage.set_string(RESUME_PROFILE_KEY, resume.to_owned());
        placement::save(APP_ID, &self.placement);
    }

    /// On window close (the X button) or any app exit, shut the driver down and wait
    /// for it — so every open recording is finalized before the process dies. Without
    /// this the runtime thread was detached and the last buffered bytes of a `.raw`/
    /// `.disp` could be lost on exit.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.bridge.shutdown_and_join();
    }

    /// What has to happen every frame, whether or not the main window is
    /// visible: eframe calls this before each [`ui`](Self::ui), and also while
    /// the window is minimized or hidden, when `ui` is not called at all.
    ///
    /// Updates are folded here so that they keep arriving while the main window
    /// is minimized. The pop-out windows (spec §50.4) are shown here too:
    /// eframe takes down any window that was not shown in a frame, so showing
    /// them from `ui` would close them whenever the main window is minimized.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Re-arm the coalescer BEFORE draining, so a push arriving mid-drain
        // either lands in this frame's batch or triggers a fresh wake.
        self.repaint.frame_started();
        self.drain_updates();
        if let Some((seen, ports)) = self.port_list.newer_than(self.port_list_seen) {
            self.port_list_seen = seen;
            self.serial_ports = Some(ports);
        }
        self.show_popouts(ctx);
        self.tend_unattended(ctx);
    }

    // This workspace's eframe surfaces a `Ui` directly (App::ui), like talker's GUI.
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.placement.observe(ui.ctx());
        if self.dialogs.busy() {
            // A native dialog is open, and it has the input until answered.
            ui.disable();
        } else {
            self.handle_tab_keys(ui.ctx());
            self.handle_save_key(ui.ctx());
        }
        self.show_command_drop_banner(ui);
        self.show_resume_banner(ui);
        self.show_event_log_banner(ui);
        self.show_recording_faults_banner(ui);
        self.show_status_bar(ui);
        let channels_collapsed = self.channels_collapsed;
        let channel_panel = if channels_collapsed {
            // Collapsed: a thin strip — an expand button plus mini tabs (a status dot
            // per channel, click to select, name on hover) (#1).
            egui::Panel::left("channel_list_collapsed")
                .resizable(false)
                .show_separator_line(false)
                .show_inside(ui, |ui| {
                    if ui
                        .button("\u{25B6}")
                        .on_hover_text("Show channels")
                        .clicked()
                    {
                        self.channels_collapsed = false;
                    }
                    ui.separator();
                    let clip_rect = ui.clip_rect();
                    ui.add_space(selection::TAB_JOIN_MARGIN);
                    let mini: Vec<(ChannelId, ChannelStatus, String)> = self
                        .state
                        .channels()
                        .enumerate()
                        .map(|(index, v)| {
                            (v.id, v.status, selection::channel_title(index + 1, &v.name))
                        })
                        .collect();
                    let base = egui::TextStyle::Body.resolve(ui.style()).size;
                    let mut selected_tab_rect = None;
                    for (cid, status, name) in mini {
                        let selected = self.selected == Some(cid);
                        // The glyph is painted over an empty tab, so a larger
                        // glyph (the running dot) does not make the tab taller.
                        let (glyph, scale) = status_glyph(status);
                        let response = selection::mini_tab(ui, selected, "").on_hover_text(name);
                        ui.painter().text(
                            response.rect.center(),
                            egui::Align2::CENTER_CENTER,
                            glyph,
                            egui::FontId::proportional(base * scale),
                            status_color(status, wiredata_ui::palette::active(ui)),
                        );
                        if selected {
                            selected_tab_rect = Some(response.rect);
                        }
                        if response.clicked() {
                            self.selected = Some(cid);
                        }
                        ui.add_space(selection::TAB_JOIN_MARGIN);
                    }
                    selected_tab_rect.map(|rect| selection::SelectedTab::new(rect, clip_rect))
                })
        } else {
            egui::Panel::left("channel_list")
                .resizable(true)
                .default_size(320.0)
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
        self.show_remove_confirm(ui.ctx());
        // Tell the driver which channel is on screen so it full-snapshots only that
        // one (others get cheap stats). Sent only on change.
        // Recorded as sent only once queued, so a full queue retries next
        // frame instead of leaving the driver on the old channel (LG-6).
        if self.selected != self.last_selected_sent && self.sync(UiCommand::Select(self.selected)) {
            self.last_selected_sent = self.selected;
        }
        if let Some(answer) = self.dialogs.tend(ui.ctx(), frame) {
            self.dialog_answered(answer);
            ui.ctx().request_repaint();
        }
    }
}

/// `draft` with the view settings the channel has now. The view controls
/// apply the display and the scroll buffer live, to the stored config and
/// the runtime, and never touch the edit draft, which is seeded when the
/// channel is selected. Starting from the draft as it was sent the
/// template's Raw view and 64 KB back, so the runtime, the `.disp`
/// renderer and the saved profile lost the user's choice while the screen
/// still showed it (LG-1).
fn with_live_view(mut draft: ChannelConfig, stored: &ChannelConfig) -> ChannelConfig {
    draft.display.clone_from(&stored.display);
    draft.retention.clone_from(&stored.retention);
    draft
}

/// A parked draft brought up to date: every field that applies live (the
/// ones `config_needs_restart` sets aside) is taken from the stored config,
/// which those edits reached while the draft was parked.
fn with_live_fields(mut draft: ChannelConfig, stored: &ChannelConfig) -> ChannelConfig {
    draft.name.clone_from(&stored.name);
    draft.raw_recording.clone_from(&stored.raw_recording);
    draft
        .display_recording
        .clone_from(&stored.display_recording);
    draft.reconnect = stored.reconnect;
    with_live_view(draft, stored)
}

/// Keep `draft` for channel `id` while it holds edits that are not applied;
/// one that matches the stored config needs no keeping.
fn park_draft(
    parked: &mut std::collections::HashMap<ChannelId, ChannelConfig>,
    id: ChannelId,
    draft: ChannelConfig,
    stored: &ChannelConfig,
) {
    if config_needs_restart(&draft, stored) {
        parked.insert(id, draft);
    } else {
        parked.remove(&id);
    }
}

/// What a channel's editor starts from when it is selected: its parked draft,
/// brought up to date, or else its stored config.
fn draft_for(parked: Option<ChannelConfig>, stored: &ChannelConfig) -> ChannelConfig {
    match parked {
        Some(draft) => with_live_fields(draft, stored),
        None => stored.clone(),
    }
}

#[cfg(test)]
mod start_config_tests {
    use super::*;

    fn with_port(port: u16) -> ChannelConfig {
        let mut config = crate::config::templates::udp_template();
        if let crate::config::InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.port = port;
        }
        config
    }

    /// A draft is kept while it holds an edit that is not applied, such as a
    /// typed port, and not when it differs only in fields that apply live.
    #[test]
    fn only_a_draft_with_unapplied_edits_is_kept() {
        let id = ChannelId::new();
        let stored = with_port(0);
        let mut parked = std::collections::HashMap::new();

        let mut live_only = stored.clone();
        live_only.display.view.mode = crate::display::DisplayMode::Hex;
        park_draft(&mut parked, id, live_only, &stored);
        assert!(
            parked.is_empty(),
            "a live edit has already reached the channel"
        );

        park_draft(&mut parked, id, with_port(5005), &stored);
        assert!(parked.contains_key(&id), "a typed port is kept");

        park_draft(&mut parked, id, stored.clone(), &stored);
        assert!(parked.is_empty(), "a draft put back as it was is dropped");
    }

    /// Coming back to a channel brings back its typed port, with the fields
    /// that applied live meanwhile taken from the channel as it is now.
    #[test]
    fn a_parked_draft_comes_back_with_the_live_fields_of_now() {
        let mut stored = with_port(0);
        stored.name = crate::core::ids::ChannelName::new("renamed since");
        stored.display.view.mode = crate::display::DisplayMode::Hex;
        let draft = draft_for(Some(with_port(5005)), &stored);
        assert!(!config_incomplete(&draft), "the typed port is back");
        assert_eq!(draft.name.as_str(), "renamed since");
        assert_eq!(draft.display, stored.display);
        assert_eq!(
            draft_for(None, &stored),
            stored,
            "no draft: the stored config"
        );
    }

    /// LG-1: the view chosen after selecting a channel survives its Start.
    #[test]
    fn a_start_keeps_the_view_chosen_since_the_draft_was_made() {
        let draft = crate::config::templates::udp_template();
        let mut stored = draft.clone();
        stored.display.view.mode = crate::display::DisplayMode::Hex;
        stored.retention.byte_limit = Some(128 * 1024);
        let mut edited = draft;
        edited.name = crate::core::ids::ChannelName::new("edited in the draft");
        let started = with_live_view(edited, &stored);
        assert_eq!(started.display, stored.display);
        assert_eq!(started.retention, stored.retention);
        assert_eq!(
            started.name.as_str(),
            "edited in the draft",
            "the draft's own edits stay"
        );
    }
}

#[cfg(test)]
mod profile_identity_tests {
    use super::*;

    fn wait(app: &mut ListenerApp, prefix: &str) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            app.drain_updates();
            if app.profile_request.is_none()
                && app
                    .state
                    .workspace_status()
                    .or(Some(""))
                    .is_some_and(|s| s.starts_with(prefix))
            {
                return;
            }
            assert!(
                std::time::Instant::now() < until,
                "waiting for {prefix}, got {:?}",
                app.state.workspace_status()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn s6_a_full_lane_refuses_both_resume_steps_without_replaying_them() {
        let ctx = egui::Context::default();
        let mut app = ListenerApp::new(
            bridge::spawn(|| {}).unwrap(),
            wiredata_ui::repaint::RepaintCoalescer::for_ctx(ctx.clone()),
            &ctx,
            None,
            crate::diagnostics::EventLogStatus::absent(),
        );
        let (commands, inbox) = command_lanes::command_lanes(1);
        commands.try_send(UiCommand::ListLocalAddresses).unwrap();
        let original = std::mem::replace(&mut app.bridge.commands, commands);
        let path = std::path::PathBuf::from("logging.toml");
        app.state.start_resume_check();
        app.send(UiCommand::CheckResume(path.clone()));
        assert!(matches!(app.state.resume(), ResumeState::Refused(why) if why.contains("retry")));
        app.state.start_resume_check();
        app.state
            .apply(bridge::UiUpdate::ResumeChecked(path, Ok("logging".into())));
        let ResumeState::Counting { until, .. } = app.state.resume().clone() else {
            panic!()
        };
        let due = app.state.resume_due(until).unwrap();
        app.send(UiCommand::Resume(due));
        assert!(matches!(app.state.resume(), ResumeState::Refused(why) if why.contains("retry")));
        assert!(app.profile_request.is_none());
        drop(inbox);
        app.bridge.commands = original;
        assert!(app.state.resume_due(until).is_none());
        app.state.clear_resume();
        app.state.apply(bridge::UiUpdate::ResumeChecked(
            "old".into(),
            Err("late".into()),
        ));
        assert_eq!(app.state.resume(), &ResumeState::Idle);
        app.bridge.shutdown_and_join();
    }

    /// A Save As answered after another profile replaced the channels must not
    /// write that profile's channels over the file the user picked. The native
    /// picker is stood in for; what is tested is what happens to its answer.
    #[test]
    fn a_save_as_answer_never_writes_another_profiles_channels() {
        let dir =
            std::env::temp_dir().join(format!("wiredata-dialog-{}", crate::core::ChannelId::new()));
        std::fs::create_dir(&dir).unwrap();
        let (a, b) = (dir.join("A.toml"), dir.join("B.toml"));
        for (path, name) in [(&a, "from_a"), (&b, "from_b")] {
            let mut profile = crate::config::Profile::new(name);
            let mut channel = crate::config::templates::udp_template();
            channel.name = crate::core::ids::ChannelName::new(name);
            profile.channels.push(channel);
            profile.save(path).unwrap();
        }
        let a_as_written = std::fs::read(&a).unwrap();
        let ctx = egui::Context::default();
        let mut app = ListenerApp::new(
            bridge::spawn(|| {}).unwrap(),
            wiredata_ui::repaint::RepaintCoalescer::for_ctx(ctx.clone()),
            &ctx,
            None,
            crate::diagnostics::EventLogStatus::absent(),
        );
        app.load_profile_path(a.clone());
        wait(&mut app, "Loaded");

        // Asked for while a load is on its way: no picker opens.
        app.load_profile_path(b.clone());
        app.save_profile_as();
        assert!(!app.dialogs.busy());
        assert!(app.command_drop.take().is_some(), "the user is told");
        wait(&mut app, "Loaded");

        // Opened first, then the workspace is replaced: by another profile,
        // and by the same one read again.
        for resumed in [&b, &a] {
            app.load_profile_path(a.clone());
            wait(&mut app, "Loaded");
            app.dialogs.open_with(Some(Answer::Save(a.clone())));
            app.send(UiCommand::Resume(resumed.clone()));
            wait(&mut app, "Loaded");
            let answer = app.dialogs.answer(&ctx).unwrap();
            app.dialog_answered(answer);
            assert!(app.profile_request.is_none(), "no save is on its way");
            assert!(app.command_drop.take().is_some(), "the user is told");
            assert_eq!(app.current_profile_path.as_ref(), Some(resumed));
            assert_eq!(std::fs::read(&a).unwrap(), a_as_written);
        }

        // A dialog opened afterwards works as usual.
        let copy = dir.join("copy.toml");
        app.dialogs.open_with(Some(Answer::Save(copy.clone())));
        let answer = app.dialogs.answer(&ctx).unwrap();
        app.dialog_answered(answer);
        wait(&mut app, "Saved");
        assert_eq!(app.current_profile_path.as_ref(), Some(&copy));
        assert!(std::fs::read_to_string(&copy).unwrap().contains("from_a"));
        app.bridge.shutdown_and_join();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn p0_failed_load_keeps_the_confirmed_save_target() {
        let dir = std::env::temp_dir().join(format!(
            "wiredata-profile-{}",
            crate::core::ChannelId::new()
        ));
        std::fs::create_dir(&dir).unwrap();
        let a = dir.join("A.toml");
        let b = dir.join("B.toml");
        std::fs::write(&a, "schema_version = 3\nname = \"A\"\nchannels = []\n").unwrap();
        std::fs::write(&b, "bad = [").unwrap();
        let ctx = egui::Context::default();
        let mut app = ListenerApp::new(
            bridge::spawn(|| {}).unwrap(),
            wiredata_ui::repaint::RepaintCoalescer::for_ctx(ctx.clone()),
            &ctx,
            None,
            crate::diagnostics::EventLogStatus::absent(),
        );
        app.load_profile_path(a.clone());
        wait(&mut app, "Loaded");
        app.load_profile_path(b.clone());
        wait(&mut app, "load failed");
        app.save_profile();
        wait(&mut app, "Saved");
        app.send(UiCommand::SaveProfile(dir.clone()));
        app.load_profile_path(b.clone());
        assert!(app.command_drop.is_some());
        wait(&mut app, "save failed");
        let copy = dir.join("copy.toml");
        assert_eq!(app.current_profile_path.as_ref(), Some(&a));
        assert_eq!(app.recent_profiles, vec![a.clone()]);
        app.send(UiCommand::SaveProfile(copy.clone()));
        wait(&mut app, "Saved");
        assert_eq!(app.current_profile_path.as_ref(), Some(&copy));
        app.send(UiCommand::NewProfile);
        wait(&mut app, "");
        assert_eq!(app.current_profile_path, None);
        app.send(UiCommand::Resume(a.clone()));
        wait(&mut app, "Loaded");
        app.bridge.shutdown_and_join();
        std::fs::remove_file(copy.clone()).unwrap();
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "bad = [");
        assert_eq!(app.current_profile_path, Some(a.clone()));
        assert_eq!(app.recent_profiles, vec![a.clone(), copy]);
        std::fs::remove_file(a).unwrap();
        std::fs::remove_file(b).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
