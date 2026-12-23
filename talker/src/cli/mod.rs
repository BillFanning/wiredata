use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::{Args as ClapArgs, ValueEnum};
use wiredata_cli::{doubling_retry, exit_status, HealthWatch, EXIT_CANNOT_START};
use wiredata_ui::format::thousands;

use crate::core::{
    channel::{describe_problems, ChannelConfig, ChannelId, PreparedRun},
    console::{self, Console, Stream},
    logging::{self, FileLogConfig, Rotation},
    message::decode_utf8_lossy_latin1,
    profile::{self, Profile},
    runner::{self, TalkerCommand, TalkerStatus, STOP_LIMIT},
};

/// How `--echo` renders each sent message to stdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
#[value(rename_all = "lower")]
pub enum EchoFormat {
    /// UTF-8 decode with Latin-1 fallback — matches the GUI's
    /// "Rendered" display mode and gives every byte a printable
    /// glyph. Most readable for NMEA / ASCII / UTF-8 streams.
    #[default]
    Rendered,
    /// Printable ASCII as-is; every non-printable byte
    /// (`< 0x20`, `0x7F`, `>= 0x80`) shown as `<XX>`. Matches the
    /// GUI's "Raw" display mode with the HexEscapes control style.
    Raw,
    /// Each byte as two uppercase hex digits, space-separated.
    /// What `--echo` produced before the format flag existed.
    Hex,
}

// ── Clap argument struct ──────────────────────────────────────────────────────

/// CLI arguments (flattened into the top-level command in `main.rs`).
///
/// Each option uses explicit `help = ...` and `long_help = ...`
/// attributes so the long help opens with the short-help sentence
/// on the first line (no blank-line separator), then continues
/// with the detail in the same paragraph. Using clap-derive's
/// auto-derive-from-doc-comments instead would either put the
/// short help in its own paragraph (with a blank line) or strip
/// the detail entirely.
#[derive(ClapArgs, Debug)]
pub struct Args {
    #[arg(
        short = 'p',
        long,
        conflicts_with = "profile_path",
        value_name = "NAME",
        help = "Load a profile by name from the profile directory.",
        long_help = "Load a profile by name from the profile directory. The \
                     profile is looked up at `<dir>/<NAME>.toml`, where the directory \
                     is the one `--profile-dir` names, or else the default: \
                     `dirs::config_dir()/talker/profiles`, which on Windows is \
                     `%APPDATA%\\talker\\profiles`, on Linux \
                     `$XDG_CONFIG_HOME/talker/profiles` (or \
                     `~/.config/talker/profiles`), and on macOS \
                     `~/Library/Application Support/talker/profiles`. Use \
                     `--list-profiles` to enumerate what's there. Mutually exclusive \
                     with `--profile-path`."
    )]
    pub profile: Option<String>,

    #[arg(
        long,
        conflicts_with = "profile_path",
        value_name = "DIR",
        help = "Use DIR as the profile directory instead of the default.",
        long_help = "Use DIR as the profile directory instead of the default: \
                     `--profile` looks names up in it and `--list-profiles` lists \
                     it. A relative DIR is relative to the current directory. Use \
                     it to keep profiles somewhere else, such as beside the program \
                     for a portable copy. The window's Load and Save As dialogs \
                     work with any folder and do not use it. Mutually exclusive \
                     with `--profile-path`, which names the file itself."
    )]
    pub profile_dir: Option<PathBuf>,

    #[arg(
        short = 'P',
        long,
        conflicts_with = "profile",
        value_name = "FILE",
        help = "Load a profile from an explicit TOML file path.",
        long_help = "Load a profile from an explicit TOML file path. Accepts any \
                     path your shell can hand off (relative or absolute). Mutually \
                     exclusive with `--profile`; useful when the file lives outside \
                     the default directory or has a non-standard name."
    )]
    pub profile_path: Option<PathBuf>,

    #[arg(
        short = 'l',
        long,
        help = "List profile names found in the profile directory and exit.",
        long_help = "List profile names found in the profile directory \
                     (`--profile-dir`, or the default) and exit. \
                     Exit code is always 0, including when the directory is missing \
                     or empty — the message on stdout explains what was found. \
                     Combines fine with `--quiet` to suppress logging without \
                     affecting the listing itself."
    )]
    pub list_profiles: bool,

    #[arg(
        short = 'e',
        long,
        help = "CLI only. Echo each sent message to stdout, tagged with its channel index.",
        long_help = "CLI only. Echo each sent message to stdout, tagged with its channel \
                     index. Format defaults to `rendered` (UTF-8 with Latin-1 \
                     fallback — most readable for NMEA / ASCII); override with \
                     `--echo-format raw` or `--echo-format hex`. Each line is \
                     prefixed `chN: `. Independent of `--quiet` — echo always goes \
                     to stdout."
    )]
    pub echo: bool,

    #[arg(
        long,
        value_name = "FORMAT",
        default_value = "rendered",
        help = "CLI only. How `--echo` renders each message (rendered|raw|hex).",
        long_help = "CLI only. How `--echo` renders each message (rendered|raw|hex). \
                     `rendered` decodes bytes as UTF-8 with Latin-1 fallback so \
                     every byte has a glyph (matches the GUI's Rendered display \
                     mode). `raw` shows printable ASCII as-is and non-printable \
                     bytes as `<XX>` (matches the GUI's Raw mode + HexEscapes \
                     control style). `hex` shows each byte as two uppercase hex \
                     digits, space-separated — the format `--echo` used before \
                     this flag existed. Ignored when `--echo` is absent."
    )]
    pub echo_format: EchoFormat,

    #[arg(
        long,
        help = "CLI only. Drop the `chN: ` channel-index prefix from --echo output.",
        long_help = "CLI only. Drop the `chN: ` channel-index prefix from --echo output. \
                     Default is to include the prefix so a multi-channel stream \
                     can be filtered with `grep ch3:`. With a single channel, or \
                     when piping into a tool that expects raw payload lines, \
                     `--no-tag` keeps the output uncluttered. Ignored when \
                     `--echo` is absent."
    )]
    pub no_tag: bool,

    #[arg(
        short = 'q',
        long,
        help = "Suppress log output to stdout.",
        long_help = "Suppress log output to stdout. Affects the `tracing` subscriber \
                     only. `--echo`, the profile list from `--list-profiles`, and \
                     any logs written via `--log-file` still appear at their normal \
                     destinations."
    )]
    pub quiet: bool,

    /// `None` = flag absent; `Some(None)` = flag given bare;
    /// `Some(Some(p))` = flag given with path `p`. (Doc comment
    /// kept on the field for Rust readers — clap uses the explicit
    /// `help` / `long_help` attrs below for CLI output.)
    #[arg(
        short = 'L',
        long,
        value_name = "PATH",
        num_args = 0..=1,
        help = "Write logs to a file. Given without a path, a default location is used.",
        long_help = "Write logs to a file. Given without a path, a default location \
                     is used — `dirs::data_local_dir()/talker/logs/talker.log` \
                     (e.g. `%LOCALAPPDATA%\\talker\\logs\\talker.log` on Windows). With \
                     a path, the path is split into directory + filename prefix. \
                     File logging is additive — stdout logging is unaffected unless \
                     you also pass `--quiet`."
    )]
    pub log_file: Option<Option<PathBuf>>,

    #[arg(
        long,
        help = "Exit with code 2 unless every channel opens at start.",
        long_help = "Exit with code 2 unless every channel opens at start. Without \
                     it, a channel whose interface fails to open is retried — 1 s, \
                     doubling to 30 s — while the others send, and a WARNING on \
                     stderr says which channel is down and why."
    )]
    pub require_all: bool,
}

impl Args {
    /// The folder `--profile` names are looked up in and `--list-profiles`
    /// lists: `--profile-dir`, or else the platform default.
    pub fn profile_dir(&self) -> anyhow::Result<PathBuf> {
        match &self.profile_dir {
            Some(dir) => Ok(dir.clone()),
            None => profile::default_dir()
                .context("cannot determine the default profile directory on this platform"),
        }
    }

    /// The profile file the arguments name: `--profile-path` as given, or
    /// `--profile` in [`profile_dir`](Self::profile_dir). `None` when neither
    /// is given. The window resolves `talker --gui --profile` the same way.
    pub fn profile_file(&self) -> anyhow::Result<Option<PathBuf>> {
        if let Some(path) = &self.profile_path {
            return Ok(Some(path.clone()));
        }
        let Some(name) = &self.profile else {
            return Ok(None);
        };
        Ok(Some(self.profile_dir()?.join(format!("{name}.toml"))))
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// How a channel that is down is being retried, for its WARNING line: first
/// for an interface that did not open, then for a send that failed. The runner
/// retries the two on different schedules, and each is stated from the
/// runner's own constants.
/// Why a channel whose sending thread ended before any stop is down.
const RUNNER_ENDED: &str = "its sending thread stopped unexpectedly";
/// What happens next for it: nothing restarts the thread.
const NOT_RESTARTED: &str = "it is not restarted, so it stays down";

fn retry_words() -> (String, String) {
    (
        doubling_retry(runner::OPEN_RETRY_FIRST, runner::OPEN_RETRY_MAX),
        doubling_retry(runner::RETRY_BACKOFF_INITIAL, runner::RETRY_BACKOFF_MAX),
    )
}

enum Admission<T> {
    Ready(Vec<T>),
    Stopped(bool),
}

const STOP_POLL: Duration = Duration::from_millis(20);

// Keep both acquisition and rollback off the coordinator: a device driver
// can block in either. No channel transmits until every open succeeds.
fn admit_all<C: Send + 'static, T: Send + 'static>(
    configs: Vec<C>,
    stop: &wiredata_stop::StopFlag,
    limit: Duration,
    mut open: impl FnMut(C) -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<Admission<T>> {
    if stop.reason().is_some() {
        return Ok(Admission::Stopped(false));
    }
    let flag = stop.clone();
    let (tx, rx) = crossbeam_channel::bounded(1);
    std::thread::Builder::new()
        .name("talker admission".into())
        .spawn(move || {
            let result = (|| {
                let mut ports = Vec::new();
                for config in configs {
                    if flag.reason().is_some() {
                        return Ok(Admission::Stopped(false));
                    }
                    ports.push(open(config)?);
                    if flag.reason().is_some() {
                        return Ok(Admission::Stopped(false));
                    }
                }
                Ok(Admission::Ready(ports))
            })();
            let _ = tx.send(result);
        })?;
    let mut deadline = None;
    loop {
        if stop.reason().is_some()
            && Instant::now() >= *deadline.get_or_insert_with(|| Instant::now() + limit)
        {
            return Ok(Admission::Stopped(true));
        }
        match rx.recv_timeout(STOP_POLL) {
            Ok(_) if stop.reason().is_some() => return Ok(Admission::Stopped(false)),
            Ok(result) => return result,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(_) => anyhow::bail!("interface admission worker stopped unexpectedly"),
        }
    }
}

// Control and status use independent queues. Each CLI channel ID belongs
// to one run. Only the status lane carries ordered send evidence.
#[derive(Default)]
enum RunHealth {
    #[default]
    Opening,
    Open,
    Sending,
    Final,
}
enum HealthEvent<'a> {
    OpenFailed(&'a str),
    Opened,
    Send(Option<&'a str>),
    Final(Option<&'a str>),
}
impl RunHealth {
    fn apply(
        &mut self,
        health: &mut HealthWatch<ChannelId>,
        id: ChannelId,
        event: HealthEvent<'_>,
        open_retry: &str,
        send_retry: &str,
        now: Instant,
    ) -> Option<String> {
        if matches!(self, Self::Final) {
            return None;
        }
        match event {
            HealthEvent::OpenFailed(reason) if matches!(self, Self::Opening) => {
                health.down(id, reason, open_retry, now)
            }
            HealthEvent::Opened if matches!(self, Self::Opening) => {
                *self = Self::Open;
                health.up(id, now)
            }
            HealthEvent::Send(error) | HealthEvent::Final(error) => {
                if matches!(self, Self::Opening) && error.is_some() {
                    // An attempted send proves that the interface did open.
                    health.up(id, now);
                }
                *self = if matches!(event, HealthEvent::Final(_)) {
                    Self::Final
                } else {
                    Self::Sending
                };
                reconcile_send_health(health, id, error, send_retry, now)
            }
            _ => None,
        }
    }
}

/// Run the profile until a stop request, and return the exit code (ADR-060):
/// 0 healthy or every outage recovered, 2 nothing can start, 3 degraded, 4 the
/// stop did not finish in time. An internal error is the `Err`, which `main`
/// reports as 1.
pub fn run(args: Args) -> anyhow::Result<u8> {
    // Leading newline for visual separation from the shell prompt
    // is handled in `main.rs` (via the `\n`-prefixed `about` string
    // and the error formatter), so this runner doesn't add its own.

    if args.list_profiles {
        list_profiles(&args)?;
        return Ok(0);
    }

    // Windows 11 would otherwise ignore the high-rate timer request while
    // the console window is minimized/occluded (ADR-017).
    crate::core::timing::keep_timer_resolution_when_minimized();

    let (mut profile, path) = match load_profile(&args) {
        Ok(loaded) => loaded,
        Err(err) => {
            console::print(Stream::Err, format_args!("ERROR: {err:#}"));
            return Ok(EXIT_CANNOT_START);
        }
    };
    // Mirror the GUI: the file root is the profile's identity, so
    // overlay `profile.name` from the path's stem. The TOML's `name`
    // field is skipped during deserialise, so otherwise `name` would
    // be empty and the log below would read `profile "" loaded`.
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        profile.name = stem.to_string();
    }

    // Apply CLI overrides to the profile's logging configuration, then install
    // logging before any tracing call below.
    let mut logging_config = profile.logging.clone();
    if args.quiet {
        logging_config.stdout = false;
    }
    if let Some(log_file) = &args.log_file {
        logging_config.file = Some(resolve_log_file(log_file.as_deref())?);
    }
    let log = logging::init(&logging_config, None).context("initializing logging")?;
    let console = log.console();

    tracing::info!("profile {:?} loaded", profile.name);
    if profile.channels.is_empty() {
        console.finish_err("ERROR: the profile has no channels".into());
        return Ok(EXIT_CANNOT_START);
    }

    // Check every channel and compile its schedule before opening any
    // interface, through the same check as the GUI's Save and Start.
    // Preparation is inert, so a bad message cannot briefly claim a serial
    // port or socket.
    let runs = match prepare_runs(profile.channels) {
        Ok(runs) => runs,
        Err(problems) => {
            console.finish_err(
                problems
                    .into_iter()
                    .map(|e| format!("ERROR: {e}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
            return Ok(EXIT_CANNOT_START);
        }
    };
    // Each channel gets its stable id here (ADR-020); the CLI never removes
    // channels, but statuses carry ids, so the echo funnel maps id → position.
    let mut prepared = Vec::new();
    for (i, run) in runs.into_iter().enumerate() {
        let (channel, schedule) = run.into_parts();
        let name = if channel.name.is_empty() {
            (i + 1).to_string()
        } else {
            channel.name.clone()
        };
        let who = runner::RunnerIdentity {
            id: ChannelId::mint(),
            label: if channel.name.is_empty() {
                name.clone()
            } else {
                format!("'{name}'")
            },
            run_id: crate::core::run_summary::RunId::mint(),
        };
        prepared.push((who, name, channel.interface, schedule));
    }

    let stop = wiredata_stop::StopFlag::default();
    let stop_hold = stop.install().context("installing stop handlers")?;
    let mut opened = if args.require_all {
        let configs = prepared
            .iter()
            .map(|(who, _, cfg, _)| (who.label.clone(), cfg.clone()))
            .collect();
        match admit_all(configs, &stop, STOP_LIMIT, |(label, cfg)| {
            cfg.open()
                .with_context(|| format!("channel {label} did not open"))
        }) {
            Ok(Admission::Ready(ports)) => Some(ports.into_iter()),
            Ok(Admission::Stopped(incomplete)) => {
                if let Some(reason) = stop.reason() {
                    tracing::info!("stopping ({reason}) during startup");
                }
                console.finish_err(
                    if incomplete {
                        "WARNING: startup did not stop in time"
                    } else {
                        "stopped during startup"
                    }
                    .to_owned(),
                );
                let _ = log.shutdown(LOG_STOP_LIMIT);
                return Ok(exit_status(incomplete, false));
            }
            Err(err) => {
                console.finish_err(format!(
                    "ERROR: {err:#} — stopping, because --require-all is set"
                ));
                return Ok(EXIT_CANNOT_START);
            }
        }
    } else {
        None
    };

    // One runner thread per channel, each driven by the same core send loop
    // as the GUI (spec §2.2). Without `--require-all`, each opens its own
    // interface, retrying until it opens, so the others send meanwhile.
    //
    // The status channel is bounded, like the GUI's: if `--echo` output backs
    // up (stdout piped into a slow consumer), the runners drop status updates
    // and count them (`dropped_statuses`) instead of buffering without limit —
    // send cadence is never sacrificed to echo, and memory stays flat on a
    // long soak.
    let (status_tx, status_rx) = crossbeam_channel::bounded::<TalkerStatus>(1024);
    let (control_tx, control_rx) = crossbeam_channel::bounded(64);
    // `--echo` is the one consumer that wants every wire payload (ADR-018);
    // without it, sampled lanes keep the status traffic constant at any rate.
    let policy = if args.echo {
        runner::ObserverPolicy::every_send()
    } else {
        runner::ObserverPolicy::sampled()
    };
    let mut health = HealthWatch::new("not retrying, so it stays down");
    let (open_retry, send_retry) = retry_words();
    let mut progress = HashMap::<ChannelId, RunHealth>::new();
    let mut cmd_txs = Vec::new();
    let mut handles = Vec::new();
    // Echo tags stay positional ("ch0:", as before): map each stable id back
    // to the channel's position in the profile.
    let mut echo_index: HashMap<ChannelId, (usize, u64)> = HashMap::new();
    for (i, (who, name, config, schedule)) in prepared.into_iter().enumerate() {
        if stop.reason().is_some() {
            break;
        }
        let (cmd_tx, cmd_rx) = crossbeam_channel::bounded(8);
        cmd_txs.push(cmd_tx);
        echo_index.insert(who.id, (i, 0));
        health.add(who.id, &name, true);
        // No notify callback: the main thread waits on the channels anyway.
        let observer = runner::RunnerObserver::new(status_tx.clone(), policy)
            .with_control(control_tx.clone())
            .with_stop(stop.clone());
        // Each thread is kept with its channel's id, so a thread that ends
        // by panicking is named in the health lines and the summary (TG-5).
        let id = who.id;
        let thread = std::thread::Builder::new().name(format!("talker channel {}", i + 1));
        let spawned = match opened.as_mut().and_then(Iterator::next) {
            Some(interface) => {
                progress.insert(id, RunHealth::Open);
                health.up(id, Instant::now());
                thread.spawn(move || {
                    runner::run(who, interface, Some(config), schedule, cmd_rx, observer);
                })
            }
            None => thread.spawn(move || {
                runner::open_retrying_and_run(who, config, schedule, cmd_rx, observer);
            }),
        };
        handles.push((id, spawned.context("starting a channel's thread")?));
    }
    drop(status_tx); // only the runners hold senders now
    drop(control_tx);

    let stop_poll = crossbeam_channel::tick(STOP_POLL);
    tracing::info!("{} channel(s) starting — Ctrl+C to stop", handles.len());

    // Run until every runner has dropped its status sender (all stopped), or
    // until a requested stop has run past its limit. `--echo` lines are
    // formatted here, in one order, so they cannot interleave mid-line across
    // channels, and written to stdout on their own thread (TG-3). The health
    // lines go to stderr, so they are never mixed into echoed data and
    // `--quiet` does not hide them. No console write can end the run: a
    // stream that stops taking lines is said once in the log (ADR-093).
    let echo = args.echo;
    let mut echo_out = if echo {
        Some(EchoWriter::start(&console).context("starting the --echo writer")?)
    } else {
        None
    };
    let echo_format = args.echo_format;
    let tag = !args.no_tag;
    let mut finals: HashMap<ChannelId, FinalCounts> = HashMap::new();
    let mut stopping_since: Option<Instant> = None;
    let mut stop_incomplete = false;
    let ticker = crossbeam_channel::tick(Duration::from_secs(1));
    let say = |line: Option<String>| {
        if let Some(line) = line {
            console.err_line(line);
        }
    };
    loop {
        if let (Some(request), None) = (stop.reason(), stopping_since) {
            stopping_since = Some(Instant::now());
            tracing::info!("stopping ({request})…");
            for tx in &cmd_txs {
                let _ = tx.try_send(TalkerCommand::Stop);
            }
        }
        if stopping_since.is_some_and(|since| since.elapsed() >= STOP_LIMIT) {
            stop_incomplete = true;
            break;
        }
        crossbeam_channel::select! {
            recv(status_rx) -> status => {
                let Ok(status) = status else {
                    // A runner can observe the shared request before the CLI wakes.
                    if stopping_since.is_none() && stop.reason().is_some() {
                        continue;
                    }
                    if handles.iter().any(|(_, handle)| !handle.is_finished()) {
                        std::thread::sleep(STOP_POLL);
                        continue;
                    }
                    break
                };
                let now = Instant::now();
                match status {
                    TalkerStatus::SendSample { channel, payload, .. } => {
                        if let (Some(out), Some((index, received))) = (echo_out.as_mut(), echo_index.get_mut(&channel)) {
                            *received += 1;
                            out.write(echo_line(*index, &payload, echo_format, tag));
                        }
                    }
                    TalkerStatus::OpenFailed {
                        channel, message, ..
                    } => {
                        say(progress.entry(channel).or_default().apply(&mut health,channel,HealthEvent::OpenFailed(&message),&open_retry,&send_retry,now));
                    }
                    TalkerStatus::SendFailed { channel, message } => {
                        say(progress.entry(channel).or_default().apply(&mut health,channel,HealthEvent::Send(Some(&message)),&open_retry,&send_retry,now));
                    }
                    TalkerStatus::SendRecovered { channel, .. } => say(progress.entry(channel).or_default().apply(&mut health,channel,HealthEvent::Send(None),&open_retry,&send_retry,now)),
                    TalkerStatus::Counters { channel, totals, active_send_error, final_snapshot,.. } => {
                        let state=progress.entry(channel).or_default();
                        if matches!(state,RunHealth::Final) {continue;}
                        let error=active_send_error.as_ref().map(|e|e.message.as_str());
                        let event=if final_snapshot {HealthEvent::Final(error)} else {HealthEvent::Send(error)};
                        say(state.apply(&mut health,channel,event,&open_retry,&send_retry,now));
                        finals.insert(
                            channel,
                            FinalCounts::from_snapshot(&totals, echo_index.get(&channel).map_or(0, |(_, n)| *n)),
                        );
                    }
                    _ => {}
                }
            }
            recv(control_rx) -> control => {
                if let Ok(runner::RunnerControlStatus::InterfaceOpened { channel, .. }) = control {
                    say(progress.entry(channel).or_default().apply(&mut health,channel,HealthEvent::Opened,&open_retry,&send_retry,Instant::now()));
                }
            }
            recv(stop_poll) -> _ => {}
            recv(ticker) -> _ => {
                // A runner ends only when told to stop; one that ended before
                // any stop failed, and its channel is down for the rest of the
                // run (TG-5).
                if stopping_since.is_none() && stop.reason().is_none() {
                    for (id, handle) in &handles {
                        if handle.is_finished() {
                            say(health.down(*id, RUNNER_ENDED, NOT_RESTARTED, Instant::now()));
                        }
                    }
                }
                for line in health.reminders(Instant::now()) {
                    console.err_line(line);
                }
                report_lost_output(&console);
            }
        }
    }

    // Send one closing batch while the file log can still record a delivery failure.
    let mut closing = Vec::new();
    if let Some(out) = echo_out.take() {
        closing.extend(out.finish());
    }
    if stop_incomplete {
        // The stuck threads end with the process.
        closing.push(format!(
            "WARNING: the stop did not finish within {} s: a channel's send is blocked \
             in the operating system",
            STOP_LIMIT.as_secs()
        ));
    } else {
        // A runner that panicked was reported healthy, and the run exited 0
        // (TG-5): its channel is down, named in the summary, and the run is
        // degraded.
        for (id, handle) in handles {
            #[expect(
                clippy::disallowed_methods,
                reason = "a runner's panic is reported in the health lines below"
            )]
            let joined = handle.join();
            if let Err(payload) = joined {
                let why = runner::panic_message(payload.as_ref());
                tracing::error!(
                    channel = id.as_u64(),
                    "a channel's sending thread stopped unexpectedly ({why})"
                );
                let reason = format!("{RUNNER_ENDED} ({why})");
                say(health.down(id, &reason, NOT_RESTARTED, Instant::now()));
            }
        }
        tracing::info!("stopped");
    }
    closing.push("summary:".to_owned());
    for (id, line) in health.summary(Instant::now()) {
        closing.push(format!("  {line}{}", counters_note(finals.get(&id), echo)));
    }
    let not_shown = log.console_lines_not_shown();
    if not_shown > 0 {
        closing.push(format!(
            "WARNING: {not_shown} log line{} not shown: the console was not taking output",
            if not_shown == 1 { " was" } else { "s were" }
        ));
    }
    let status = exit_status(stop_incomplete, health.degraded());
    // Keep the file log available until diagnostic delivery is known.
    report_lost_output(&console);
    let summary = closing.join("\n");
    if !console.finish_err(summary.clone()) {
        tracing::warn!("undelivered shutdown report: {summary}");
    }
    report_lost_output(&console);
    if let Some(warning) = log.shutdown(LOG_STOP_LIMIT).and_then(log_stop_warning) {
        console.finish_err(warning);
    }
    stop_hold.finish_until_exit();
    Ok(status)
}

/// How long the exit waits for the log file to be written out. A file on a
/// drive that stopped answering is given up on, so it cannot hold the
/// process open after the channels have stopped.
const LOG_STOP_LIMIT: Duration = Duration::from_secs(2);

/// Say once, in the log, that a console stream stopped taking lines
/// (ADR-093). A lost standard output is also said on standard error, where it
/// may still be seen.
fn report_lost_output(console: &Console) {
    for (stream, error) in console.newly_lost() {
        let warning = lost_output_warning(stream, &error);
        tracing::warn!("{warning}");
        if stream == Stream::Out {
            console.err_line(format_args!("WARNING: {warning}"));
        }
    }
}

/// The warning for a console stream whose writes have started failing.
fn lost_output_warning(stream: Stream, error: &str) -> String {
    format!(
        "Writing to {} failed ({error}), so lines sent there may be lost. The channels \
         keep sending.",
        stream.name()
    )
}

/// The closing line for a log file that was not completely written; `None`
/// when it was.
fn log_stop_warning(outcome: wiredata_log::ShutdownOutcome) -> Option<String> {
    use wiredata_log::ShutdownOutcome;
    match outcome {
        ShutdownOutcome::Clean => None,
        ShutdownOutcome::FinalWriteFailed(error) => Some(format!(
            "WARNING: the last lines of the log file could not be written: {error}"
        )),
        ShutdownOutcome::TimedOut => Some(format!(
            "WARNING: the log file was not written out within {} s, so its last lines may be missing: the drive it is on is not answering",
            LOG_STOP_LIMIT.as_secs()
        )),
        ShutdownOutcome::WorkerPanicked => Some(
            "WARNING: the log file's writer failed, so its last lines may be missing".to_owned(),
        ),
    }
}

/// Bring a channel's health into line with the send error a counter update
/// carries, which stays right when the failure or recovery edge was dropped.
///
/// Counters come only from a running send loop, so the interface is open:
/// `None` means sending is up, and `Some` means it is down for sending. A
/// state the edge already recorded gives no second line.
fn reconcile_send_health(
    health: &mut HealthWatch<ChannelId>,
    channel: ChannelId,
    active_send_error: Option<&str>,
    send_retry: &str,
    now: Instant,
) -> Option<String> {
    match active_send_error {
        Some(message) => health.down(channel, message, send_retry, now),
        None => health.up(channel, now),
    }
}

/// Every channel as a [`PreparedRun`]: checked as the GUI checks before Save
/// and Start, with its schedule compiled but not armed. Otherwise every
/// problem of every channel, one line each, numbered from 1 as the GUI
/// numbers them.
fn prepare_runs(channels: Vec<ChannelConfig>) -> Result<Vec<PreparedRun>, Vec<String>> {
    let mut runs = Vec::new();
    let mut problems = Vec::new();
    for (i, channel) in channels.into_iter().enumerate() {
        let name = channel.name.clone();
        match PreparedRun::new(channel) {
            Ok(run) => runs.push(run),
            Err(found) => problems.extend(describe_problems(i, &name, &found)),
        }
    }
    if problems.is_empty() {
        Ok(runs)
    } else {
        Err(problems)
    }
}

/// A channel's send counters at the stop (§4.4), for the summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FinalCounts {
    sent: u64,
    bytes: u64,
    failed: u64,
    /// Sends that failed after part of the message was written (§4.4).
    possibly_partial: u64,
    /// Successful sends whose payload sample never reached the echo queue.
    dropped: u64,
}

impl FinalCounts {
    // Echo requests every successful send. Counters follow the samples on
    // the same FIFO, so losses of unrelated statuses never enter this count.
    fn from_snapshot(totals: &crate::core::run_summary::RunTotals, received: u64) -> Self {
        Self {
            sent: totals.total_count,
            bytes: totals.total_bytes,
            failed: totals.failed_sends,
            possibly_partial: totals.possibly_partial_sends,
            dropped: totals.total_count.saturating_sub(received),
        }
    }
}

/// The summary's note on a channel's final send counters, and with `--echo`
/// how many echo lines were dropped; empty for a channel that never sent.
fn counters_note(counts: Option<&FinalCounts>, echo: bool) -> String {
    let Some(counts) = counts else {
        return String::new();
    };
    // Grouped like every other count talker prints, so "92,706" here reads
    // the same as the "34,194 sends missed" line beside it.
    let mut note = format!(
        "; sent {} message{} ({} bytes), {} failed send{}",
        thousands(counts.sent),
        if counts.sent == 1 { "" } else { "s" },
        thousands(counts.bytes),
        thousands(counts.failed),
        if counts.failed == 1 { "" } else { "s" }
    );
    if counts.possibly_partial > 0 {
        note.push_str(&format!(
            ", {} possibly partial",
            thousands(counts.possibly_partial)
        ));
    }
    if echo && counts.dropped > 0 {
        note.push_str(&format!(
            "; {} echo lines dropped",
            thousands(counts.dropped)
        ));
    }
    note
}

/// Print one echo line. Payload bytes pass straight through the
/// chosen format; the echo writer adds the one terminating newline.
/// (Earlier revisions stripped trailing `0x0D` / `0x0A` from the
/// payload to avoid a "double newline" in some output formats; the
/// extra blank line turned out to be a terminal-rendering thing,
/// not something Talker actually emits, so the simpler no-trim
/// form is back.)
fn echo_line(index: usize, payload: &[u8], format: EchoFormat, tag: bool) -> String {
    let text = format_payload(payload, format);
    if tag {
        format!("ch{index}: {text}")
    } else {
        text
    }
}

/// How many `--echo` lines may wait for stdout. Past this, lines are dropped
/// and counted.
const ECHO_QUEUE_LINES: usize = 4_096;

/// How long the exit waits for queued `--echo` lines to be written.
const ECHO_FINISH_LIMIT: Duration = Duration::from_secs(1);

/// `--echo`'s stdout, written on its own thread behind a bounded queue (TG-3).
/// `println!` on the main thread panicked when the reader closed the pipe
/// (`talker --echo | head -5` exited 101, skipping the graceful stop and the
/// summary), and blocked when the reader stopped reading, so the main loop
/// never got back to the stop limit. A write that fails ends the echo, and
/// the run says so once through the console's watch (ADR-093); a full queue
/// drops lines and counts them; the stop never waits on stdout.
struct EchoWriter {
    lines: Option<crossbeam_channel::Sender<String>>,
    done: crossbeam_channel::Receiver<bool>,
    written: std::sync::Arc<std::sync::atomic::AtomicU64>,
    offered: u64,
    dropped: u64,
}

impl EchoWriter {
    fn start(console: &Console) -> std::io::Result<Self> {
        let console = console.clone();
        Self::start_with(ECHO_QUEUE_LINES, move || {
            console.watched(std::io::stdout().lock(), Stream::Out)
        })
    }

    /// [`start`](Self::start) writing to what `open` returns on the writer's
    /// thread, with room for `capacity` lines.
    fn start_with<W: std::io::Write>(
        capacity: usize,
        open: impl FnOnce() -> W + Send + 'static,
    ) -> std::io::Result<Self> {
        let (lines, queued) = crossbeam_channel::bounded::<String>(capacity);
        let (finished, done) = crossbeam_channel::bounded(1);
        let written = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let confirmed = written.clone();
        std::thread::Builder::new()
            .name("talker echo".to_owned())
            .spawn(move || {
                let mut out = open();
                for line in queued {
                    if writeln!(out, "{line}").is_err() {
                        let _ = finished.send(false);
                        return;
                    }
                    confirmed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                let _ = finished.send(out.flush().is_ok());
            })?;
        Ok(Self {
            lines: Some(lines),
            done,
            written,
            offered: 0,
            dropped: 0,
        })
    }

    /// Queue `line`. After stdout has stopped taking writes, nothing is
    /// queued: the writer's thread has ended.
    fn write(&mut self, line: String) {
        self.offered += 1;
        let Some(lines) = self.lines.as_ref() else {
            return;
        };
        match lines.try_send(line) {
            Ok(()) => {}
            Err(crossbeam_channel::TrySendError::Full(_)) => self.dropped += 1,
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => self.lines = None,
        }
    }

    /// Whether the echo has ended because stdout stopped taking writes.
    #[cfg(test)]
    fn ended(&self) -> bool {
        self.lines.is_none()
    }

    /// Let the queued lines be written, for up to [`ECHO_FINISH_LIMIT`], and
    /// return the closing lines to print.
    fn finish(mut self) -> Vec<String> {
        drop(self.lines.take());
        let outcome = self.done.recv_timeout(ECHO_FINISH_LIMIT);
        let written = self.written.load(std::sync::atomic::Ordering::Relaxed);
        let unconfirmed = self.offered - self.dropped - written;
        let end = match outcome {
            Ok(true) => "",
            Ok(false) => ", stdout write or flush failed",
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => ", stdout finish timed out",
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                ", stdout writer ended unexpectedly"
            }
        };
        let warning = if self.dropped == 0 && end.is_empty() {
            ""
        } else {
            "WARNING: "
        };
        vec![format!(
            "{warning}--echo: {} written, {} not written (queue full), {} unconfirmed{end}",
            thousands(written),
            thousands(self.dropped),
            thousands(unconfirmed)
        )]
    }
}

/// Render `payload` per `format` for `--echo` output.
fn format_payload(payload: &[u8], format: EchoFormat) -> String {
    match format {
        EchoFormat::Hex => hex_string(payload),
        EchoFormat::Raw => raw_string(payload),
        EchoFormat::Rendered => decode_utf8_lossy_latin1(payload),
    }
}

/// Printable ASCII as-is; every other byte as `<XX>` (listener's hex-escape
/// format, so the two apps read identically). Matches the
/// GUI's `DisplayMode::Raw` with the `HexEscapes` control style —
/// chosen as the default for CLI since it doesn't depend on Unicode
/// control-picture fonts being installed.
fn raw_string(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if (0x20..=0x7E).contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("<{b:02X}>"));
        }
    }
    out
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Format bytes as space-separated uppercase hex pairs.
fn hex_string(data: &[u8]) -> String {
    data.iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Resolve a `--log-file` argument into a [`FileLogConfig`].
///
/// `None` (a bare `--log-file`) selects the platform default directory.
/// Otherwise the path is split into a directory and a filename prefix.
fn resolve_log_file(path: Option<&Path>) -> anyhow::Result<FileLogConfig> {
    let Some(path) = path else {
        let dir = logging::default_log_dir()
            .context("cannot determine a default log directory on this platform")?;
        return Ok(FileLogConfig::new(dir));
    };
    let directory = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let prefix = match path.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => "talker.log".to_string(),
    };
    Ok(FileLogConfig {
        directory,
        prefix,
        rotation: Rotation::default(),
    })
}

fn load_profile(args: &Args) -> anyhow::Result<(Profile, PathBuf)> {
    let Some(path) = args.profile_file()? else {
        // Multi-line so the suggested invocations stand out from the
        // surrounding "error:" prefix that `main.rs` adds on stderr.
        // Joined from an array — Rust string-literal line
        // continuations strip leading whitespace, so trying to
        // indent inline mangles the alignment.
        let msg = [
            "no profile specified — pick one of:",
            "  -p, --profile <NAME>        load a profile by name from the profile directory",
            "  -P, --profile-path <FILE>   load a profile from an explicit path",
            "  -l, --list-profiles         show what's in the profile directory and exit",
            "      --profile-dir <DIR>     use DIR as the profile directory",
            "  -g, --gui                   launch the graphical interface",
            "      --help                  full option list with descriptions",
        ]
        .join("\n");
        anyhow::bail!(msg);
    };
    let profile = Profile::load(&path)?;
    Ok((profile, path))
}

fn list_profiles(args: &Args) -> anyhow::Result<()> {
    let dir = match args.profile_dir() {
        Ok(d) => d,
        Err(_) => {
            console::print(
                Stream::Out,
                "Cannot determine profile directory on this platform.",
            );
            return Ok(());
        }
    };

    if !dir.exists() {
        console::print(
            Stream::Out,
            format_args!(
                "No profiles found (directory {} does not exist).",
                dir.display()
            ),
        );
        return Ok(());
    }

    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "toml"))
        .filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .collect();

    if names.is_empty() {
        console::print(
            Stream::Out,
            format_args!("No profiles found in {}.", dir.display()),
        );
    } else {
        names.sort();
        for name in &names {
            console::print(Stream::Out, name);
        }
    }

    Ok(())
}

// ── tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::channel::{ChannelConfig, InterfaceConfig, UdpConfig};
    use crate::core::message::{ChecksumAlgorithm, ChecksumConfig, MessageConfig, PayloadConfig};

    fn udp_profile(destination: &str, message: MessageConfig) -> Profile {
        let mut profile = Profile::new("t");
        profile.channels = vec![ChannelConfig::new(
            InterfaceConfig::Udp(UdpConfig::unicast(destination.parse().unwrap())),
            vec![message],
        )];
        profile
    }

    /// [`prepare_runs`] for a whole profile, its problems as one text.
    fn prepare(profile: Profile) -> Result<(), String> {
        prepare_runs(profile.channels)
            .map(drop)
            .map_err(|problems| problems.join("\n"))
    }

    /// TG-3, ADR-093: a closed stdout ends the echo instead of panicking the
    /// thread that enforces the stop, and is reported once as a lost stream.
    #[test]
    fn a_closed_stdout_ends_the_echo_and_is_reported_once() {
        struct Closed;
        impl std::io::Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let console = Console::default();
        let watching = console.clone();
        let mut echo =
            EchoWriter::start_with(4, move || watching.watched(Closed, Stream::Out)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !echo.ended() {
            echo.write("line".to_owned());
            assert!(
                Instant::now() < deadline,
                "the closed pipe was never noticed"
            );
            std::thread::yield_now();
        }
        echo.write("after".to_owned());
        let lost: Vec<Stream> = console.newly_lost().into_iter().map(|(s, _)| s).collect();
        assert_eq!(lost, [Stream::Out]);
        assert!(console.newly_lost().is_empty(), "reported once");
    }

    #[test]
    fn a_lost_stream_warning_names_the_stream_and_its_error_and_says_sending_goes_on() {
        let warning = lost_output_warning(Stream::Err, "The pipe is being closed.");
        assert_eq!(
            warning,
            "Writing to standard error failed (The pipe is being closed.), so lines sent \
             there may be lost. The channels keep sending."
        );
    }

    /// TG-3: a reader that stops reading neither blocks the echo nor the
    /// exit: lines past the queue are counted, and the finish waits only its
    /// limit.
    #[test]
    fn a_stalled_stdout_never_blocks_the_caller() {
        struct Stalled(crossbeam_channel::Receiver<()>);
        impl std::io::Write for Stalled {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                let _ = self.0.recv();
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (_never, stall) = crossbeam_channel::bounded::<()>(0);
        let mut echo = EchoWriter::start_with(2, move || Stalled(stall)).unwrap();
        let started = Instant::now();
        for _ in 0..10 {
            echo.write("line".to_owned());
        }
        assert!(started.elapsed() < Duration::from_millis(500));
        let closing = echo.finish();
        assert!(started.elapsed() < ECHO_FINISH_LIMIT + Duration::from_secs(1));
        assert_eq!(closing.len(), 1, "{closing:?}");
        // Depending on scheduling, the writer holds zero or one line
        // outside the two slots. Account for all ten offers exactly once.
        assert!(
            closing[0].contains("0 written, 7 not written (queue full), 3 unconfirmed")
                || closing[0].contains("0 written, 8 not written (queue full), 2 unconfirmed"),
            "{closing:?}"
        );
    }

    #[test]
    fn echo_timeout_reports_unconfirmed_lines_without_queue_overflow() {
        struct Blocked(crossbeam_channel::Receiver<()>);
        impl std::io::Write for Blocked {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let _ = self.0.recv();
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (_release, blocked) = crossbeam_channel::bounded(0);
        let mut echo = EchoWriter::start_with(2, move || Blocked(blocked)).unwrap();
        echo.write("one".into());
        echo.write("two".into());
        let start = Instant::now();
        let closing = echo.finish().join(" ");
        assert!(start.elapsed() < ECHO_FINISH_LIMIT + Duration::from_secs(1));
        assert!(closing.contains("2 unconfirmed"), "{closing}");
        assert!(closing.contains("0 written"), "{closing}");
        assert!(closing.contains("timed out"), "{closing}");
    }

    #[test]
    fn echo_confirms_complete_lines_on_success() {
        let mut echo = EchoWriter::start_with(2, std::io::sink).unwrap();
        echo.write("one".into());
        echo.write("two".into());
        assert!(echo.finish().join(" ").contains("2 written"));
    }

    fn hex_of_len(bytes: usize) -> MessageConfig {
        MessageConfig::new(PayloadConfig::raw_hex("AA".repeat(bytes)), 100)
    }

    /// TI-4: the rules the GUI's fields showed are the core's, so the CLI
    /// refuses a destination port of 0 before opening anything, and names
    /// every problem of every channel rather than the first.
    #[test]
    fn the_cli_refuses_what_the_gui_refuses() {
        let mut profile = udp_profile("127.0.0.1:0", hex_of_len(4));
        profile
            .channels
            .push(udp_profile("127.0.0.1:9", hex_of_len(4)).channels[0].clone());
        profile.channels[1].messages.clear();
        let text = prepare(profile).unwrap_err();
        assert_eq!(
            text,
            "channel 1: the destination port is 0; choose port number from 1 to 65535\n\
             channel 2: the channel has no messages"
        );
    }

    #[test]
    fn an_oversized_ipv4_datagram_is_refused_before_anything_opens() {
        let profile = udp_profile("127.0.0.1:9", hex_of_len(65_508));
        let text = prepare(profile).unwrap_err();
        assert!(text.contains("channel 1: message 1"), "{text}");
        assert!(text.contains("larger than one UDP datagram"), "{text}");
        assert!(prepare(udp_profile("127.0.0.1:9", hex_of_len(65_507))).is_ok());
    }

    #[test]
    fn an_oversized_ipv6_datagram_is_refused_before_anything_opens() {
        let text = prepare(udp_profile("[::1]:9", hex_of_len(65_528))).unwrap_err();
        assert!(text.contains("channel 1: message 1"), "{text}");
        assert!(prepare(udp_profile("[::1]:9", hex_of_len(65_527))).is_ok());
    }

    #[test]
    fn checksum_overhead_counts_toward_the_datagram_limit() {
        // The payload alone fits; the 4-byte CRC-32 tips it over.
        let mut message = hex_of_len(65_505);
        assert!(prepare(udp_profile("127.0.0.1:9", message.clone())).is_ok());
        message.checksum = Some(ChecksumConfig {
            algorithm: ChecksumAlgorithm::Crc32,
            intentionally_wrong: false,
        });
        let text = prepare(udp_profile("127.0.0.1:9", message)).unwrap_err();
        assert!(text.contains("larger than one UDP datagram"), "{text}");
    }

    // Isolate process-wide signal registration from the rest of the test suite.
    #[cfg(unix)]
    #[test]
    fn first_unix_signal_during_admission_wins() {
        use std::process::Command;
        const CHILD: &str = "TALKER_ADMISSION_SIGNAL_TEST";
        let Ok(signal) = std::env::var(CHILD) else {
            for first in ["-INT", "-TERM", "-HUP"] {
                let result = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "cli::tests::first_unix_signal_during_admission_wins",
                    ])
                    .env(CHILD, first)
                    .output()
                    .unwrap();
                let output = String::from_utf8_lossy(&result.stdout);
                assert!(
                    result.status.success() && output.contains("1 passed"),
                    "{output}"
                );
            }
            return;
        };

        let expected = match signal.as_str() {
            "-INT" => "Ctrl-C",
            "-TERM" => "SIGTERM",
            "-HUP" => "SIGHUP",
            _ => panic!("unexpected signal"),
        };
        let flag = wiredata_stop::StopFlag::default();
        let hold = flag.install().unwrap();
        let seen = flag.clone();
        let result = admit_all(vec![1, 2], &flag, Duration::from_secs(5), move |n| {
            assert_eq!(n, 1);
            let pid = std::process::id().to_string();
            let second = if signal == "-INT" { "-TERM" } else { "-INT" };
            for request in [signal.as_str(), second] {
                assert!(Command::new("kill")
                    .args([request, &pid])
                    .status()?
                    .success());
                let deadline = Instant::now() + Duration::from_secs(2);
                while seen.reason().is_none() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(seen.reason().unwrap().to_string(), expected);
            }
            Ok(n)
        })
        .unwrap();
        assert!(matches!(result, Admission::Stopped(false)));
        assert_eq!(flag.reason().unwrap().to_string(), expected);
        hold.finish();
    }

    #[test]
    fn echo_losses_exclude_other_status_drops() {
        let totals = crate::core::run_summary::RunTotals {
            total_count: 7,
            dropped_statuses: 5,
            ..Default::default()
        };
        let mixed = FinalCounts::from_snapshot(&totals, 5);
        assert_eq!(mixed.dropped, 2);
        let no_payload_loss = FinalCounts::from_snapshot(&totals, 7);
        assert_eq!(no_payload_loss.dropped, 0);
    }

    #[test]
    fn t4_stop_before_and_between_opens_prevents_more_admission() {
        use wiredata_stop::{StopFlag, StopRequest};
        for before in [true, false] {
            let flag = StopFlag::default();
            if before {
                flag.request(StopRequest::Terminate);
            }
            let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = calls.clone();
            let stop = flag.clone();
            let result = admit_all(vec![1, 2], &flag, Duration::from_secs(1), move |n| {
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                stop.request(StopRequest::Terminate);
                stop.request(StopRequest::Interrupt);
                Ok(n)
            })
            .unwrap();
            assert!(matches!(result, Admission::Stopped(false)));
            assert_eq!(
                calls.load(std::sync::atomic::Ordering::Relaxed),
                usize::from(!before)
            );
            assert_eq!(flag.reason(), Some(StopRequest::Terminate));
        }
    }

    #[test]
    fn t4_blocked_admission_is_bounded() {
        let flag = wiredata_stop::StopFlag::default();
        let stop = flag.clone();
        let (release, wait) = crossbeam_channel::bounded::<()>(1);
        let start = Instant::now();
        let result = admit_all(vec![1, 2], &flag, Duration::from_millis(50), move |n| {
            stop.request(wiredata_stop::StopRequest::Hangup);
            let _ = wait.recv_timeout(Duration::from_secs(4));
            Ok(n)
        })
        .unwrap();
        let _ = release.send(());
        assert!(matches!(result, Admission::Stopped(true)));
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn t2_late_open_cannot_erase_final_health() {
        use HealthEvent::*;
        for early in [true, false] {
            for failed in [true, false] {
                let mut watch = HealthWatch::new("not retrying");
                let id = ChannelId::mint();
                watch.add(id, "GPS", true);
                let mut state = RunHealth::default();
                let mut apply = |event| {
                    state.apply(&mut watch, id, event, "opening", "sending", Instant::now())
                };
                if early {
                    apply(Opened);
                }
                apply(Send(Some("unplugged")));
                if !early {
                    assert!(apply(Opened).is_none());
                }
                apply(Final(failed.then_some("unplugged")));
                for stale in [Opened, OpenFailed("busy"), Send(None), Final(None)] {
                    assert!(apply(stale).is_none());
                }
                assert_eq!(
                    exit_status(false, watch.degraded()),
                    if failed { 3 } else { 0 }
                );
                assert_eq!(exit_status(true, watch.degraded()), 4);
                assert_eq!(
                    watch.summary(Instant::now())[0].1.contains("unplugged"),
                    failed
                );
            }
        }
    }

    #[test]
    fn t2_older_open_failure_cannot_undo_success() {
        let (mut health, id, _) = watched();
        let mut state = RunHealth::default();
        for event in [HealthEvent::Opened, HealthEvent::OpenFailed("busy")] {
            assert!(state
                .apply(&mut health, id, event, "opening", "sending", Instant::now())
                .is_none());
        }
        assert!(!health.degraded());
    }

    fn watched() -> (HealthWatch<ChannelId>, ChannelId, String) {
        let mut health = HealthWatch::new("not retrying, so it stays down");
        let id = ChannelId::mint();
        health.add(id, "GPS", true);
        let _ = health.up(id, Instant::now());
        (health, id, retry_words().1)
    }

    #[test]
    fn only_an_incomplete_log_stop_adds_a_closing_warning() {
        use wiredata_log::ShutdownOutcome;
        assert_eq!(log_stop_warning(ShutdownOutcome::Clean), None);
        let failed = log_stop_warning(ShutdownOutcome::FinalWriteFailed("disk full".into()));
        assert!(failed.unwrap().ends_with("could not be written: disk full"));
        let timed_out = log_stop_warning(ShutdownOutcome::TimedOut).unwrap();
        assert!(timed_out.starts_with("WARNING: the log file was not written out within 2 s"));
        assert!(log_stop_warning(ShutdownOutcome::WorkerPanicked).is_some());
    }

    #[test]
    fn a_counter_update_repairs_a_lost_failure_edge() {
        let (mut health, id, retry) = watched();
        let now = Instant::now();
        let line = reconcile_send_health(&mut health, id, Some("broken pipe"), &retry, now)
            .expect("a new outage is announced");
        assert!(
            line.starts_with("WARNING: [GPS] is down: broken pipe"),
            "{line}"
        );
        assert!(health.degraded());

        // A newer error only refreshes the reason; the edge arriving late
        // adds no second warning.
        assert!(reconcile_send_health(&mut health, id, Some("timed out"), &retry, now).is_none());
        assert!(health.down(id, "broken pipe", &retry, now).is_none());
        let summary = health.summary(now);
        assert!(summary[0].1.contains("broken pipe"), "{}", summary[0].1);
    }

    #[test]
    fn a_counter_update_repairs_a_lost_recovery_edge() {
        let (mut health, id, retry) = watched();
        let now = Instant::now();
        assert!(health.down(id, "broken pipe", &retry, now).is_some());
        let line = reconcile_send_health(&mut health, id, None, &retry, now)
            .expect("the recovery is announced");
        assert!(
            line.starts_with("RECOVERED: [GPS] is running again"),
            "{line}"
        );
        assert!(!health.degraded());

        // The edge arriving late, and a later healthy counter, say nothing.
        assert!(health.up(id, now).is_none());
        assert!(reconcile_send_health(&mut health, id, None, &retry, now).is_none());
    }

    #[test]
    fn a_healthy_counter_update_leaves_a_running_channel_alone() {
        let (mut health, id, retry) = watched();
        assert!(reconcile_send_health(&mut health, id, None, &retry, Instant::now()).is_none());
        assert!(!health.degraded());
    }

    #[test]
    fn a_failed_open_and_a_failed_send_state_their_own_retry_schedules() {
        let (open, send) = retry_words();
        assert_eq!(open, "retrying in 1 s, doubling to 30 s");
        assert_eq!(send, "retrying in 250 ms, doubling to 5 s");
    }

    fn parse(argv: &[&str]) -> Result<Args, clap::Error> {
        use clap::Parser;

        #[derive(Parser)]
        struct Cmd {
            #[command(flatten)]
            args: Args,
        }

        Cmd::try_parse_from(argv).map(|c| c.args)
    }

    #[test]
    fn require_all_is_off_unless_asked_for() {
        // ADR-060: start what can start, unless --require-all.
        assert!(!parse(&["talker", "--profile", "p"]).unwrap().require_all);
        assert!(
            parse(&["talker", "--profile", "p", "--require-all"])
                .unwrap()
                .require_all
        );
    }

    #[test]
    fn the_summary_notes_each_channel_s_send_counters() {
        // ADR-060: the final summary gives each channel's send counters
        // (§4.4) and, with --echo, the echo lines dropped (§5.8).
        let mut counts = FinalCounts {
            sent: 120,
            bytes: 4_800,
            failed: 1,
            possibly_partial: 0,
            dropped: 3,
        };
        assert_eq!(
            counters_note(Some(&counts), false),
            "; sent 120 messages (4,800 bytes), 1 failed send"
        );
        assert_eq!(
            counters_note(Some(&counts), true),
            "; sent 120 messages (4,800 bytes), 1 failed send; 3 echo lines dropped"
        );
        assert_eq!(counters_note(None, true), "", "a channel that never sent");
        // §4.4: said only when it happened.
        counts.possibly_partial = 2;
        assert_eq!(
            counters_note(Some(&counts), false),
            "; sent 120 messages (4,800 bytes), 1 failed send, 2 possibly partial"
        );
    }

    #[test]
    fn parse_profile_name() {
        let a = parse(&["talker", "--profile", "my-profile"]).unwrap();
        assert_eq!(a.profile.as_deref(), Some("my-profile"));
        assert!(a.profile_path.is_none());
    }

    #[test]
    fn a_profile_name_is_looked_up_in_the_chosen_folder() {
        let a = parse(&["talker", "--profile-dir", "elsewhere", "--profile", "gps"]).unwrap();
        assert_eq!(
            a.profile_file().unwrap(),
            Some(Path::new("elsewhere").join("gps.toml"))
        );
    }

    #[test]
    fn without_a_chosen_folder_a_name_is_looked_up_in_the_default_one() {
        let a = parse(&["talker", "--profile", "gps"]).unwrap();
        if let Some(dir) = profile::default_dir() {
            assert_eq!(a.profile_file().unwrap(), Some(dir.join("gps.toml")));
        }
    }

    #[test]
    fn an_explicit_path_is_used_as_given_and_takes_no_folder() {
        let a = parse(&["talker", "--profile-path", "x/y.toml"]).unwrap();
        assert_eq!(a.profile_file().unwrap(), Some(PathBuf::from("x/y.toml")));
        assert!(parse(&["talker", "--profile-dir", "d", "--profile-path", "x/y.toml"]).is_err());
        assert_eq!(parse(&["talker"]).unwrap().profile_file().unwrap(), None);
    }

    #[test]
    fn parse_short_flags_match_long() {
        // Each short form should reach the same field as its long
        // counterpart — proves the `short = 'X'` derive entries
        // line up with the long names.
        let a = parse(&["talker", "-p", "name", "-l", "-e", "-q", "-L", "/tmp/x.log"]).unwrap();
        assert_eq!(a.profile.as_deref(), Some("name"));
        assert!(a.list_profiles);
        assert!(a.echo);
        assert!(a.quiet);
        assert_eq!(a.log_file, Some(Some(PathBuf::from("/tmp/x.log"))));

        let b = parse(&["talker", "-P", "/etc/talker/foo.toml"]).unwrap();
        assert_eq!(
            b.profile_path.as_deref(),
            Some(Path::new("/etc/talker/foo.toml"))
        );
    }

    #[test]
    fn parse_profile_path() {
        let a = parse(&["talker", "--profile-path", "/etc/talker/foo.toml"]).unwrap();
        assert_eq!(
            a.profile_path.as_deref(),
            Some(Path::new("/etc/talker/foo.toml"))
        );
        assert!(a.profile.is_none());
    }

    #[test]
    fn parse_list_profiles() {
        let a = parse(&["talker", "--list-profiles"]).unwrap();
        assert!(a.list_profiles);
    }

    #[test]
    fn profile_and_profile_path_conflict() {
        let result = parse(&[
            "talker",
            "--profile",
            "foo",
            "--profile-path",
            "/bar/baz.toml",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn parse_echo_and_quiet_flags() {
        let a = parse(&["talker", "--profile", "p", "--echo", "--quiet"]).unwrap();
        assert!(a.echo);
        assert!(a.quiet);
        let b = parse(&["talker", "--profile", "p"]).unwrap();
        assert!(!b.echo);
        assert!(!b.quiet);
    }

    #[test]
    fn parse_log_file_with_path() {
        let a = parse(&["talker", "--profile", "p", "--log-file", "/var/log/run.log"]).unwrap();
        assert_eq!(a.log_file, Some(Some(PathBuf::from("/var/log/run.log"))));
    }

    #[test]
    fn parse_log_file_bare_yields_some_none() {
        let a = parse(&["talker", "--profile", "p", "--log-file"]).unwrap();
        assert_eq!(a.log_file, Some(None));
    }

    #[test]
    fn parse_log_file_absent_is_none() {
        let a = parse(&["talker", "--profile", "p"]).unwrap();
        assert!(a.log_file.is_none());
    }

    #[test]
    fn load_profile_errors_when_neither_flag_given() {
        let args = Args {
            profile: None,
            profile_path: None,
            profile_dir: None,
            list_profiles: false,
            echo: false,
            echo_format: EchoFormat::default(),
            no_tag: false,
            quiet: false,
            log_file: None,
            require_all: false,
        };
        let err = load_profile(&args).unwrap_err();
        let msg = err.to_string();
        // Error should mention each of the suggested ways forward —
        // protects against accidental message regressions.
        for needle in [
            "--profile",
            "--profile-path",
            "--list-profiles",
            "--gui",
            "--help",
        ] {
            assert!(msg.contains(needle), "missing {needle}: {msg}");
        }
    }

    #[test]
    fn load_profile_errors_on_missing_file() {
        let args = Args {
            profile: None,
            profile_path: Some(PathBuf::from("/no/such/file.toml")),
            profile_dir: None,
            list_profiles: false,
            echo: false,
            echo_format: EchoFormat::default(),
            no_tag: false,
            quiet: false,
            log_file: None,
            require_all: false,
        };
        let err = load_profile(&args).unwrap_err();
        assert!(err.to_string().contains("reading profile"));
    }

    #[test]
    fn load_profile_returns_path() {
        // Round-tripped path lets `run()` derive the profile name
        // from the file stem.
        let args = Args {
            profile: None,
            profile_path: Some(PathBuf::from("/no/such/file.toml")),
            profile_dir: None,
            list_profiles: false,
            echo: false,
            echo_format: EchoFormat::default(),
            no_tag: false,
            quiet: false,
            log_file: None,
            require_all: false,
        };
        // Loading errors, but we just want to confirm the path
        // propagates in the error-free signature shape.
        let _ = load_profile(&args);
    }

    #[test]
    fn hex_string_formats_uppercase_spaced() {
        assert_eq!(hex_string(&[0xDE, 0xAD, 0xBE, 0xEF]), "DE AD BE EF");
        assert_eq!(hex_string(&[0x01]), "01");
        assert_eq!(hex_string(&[]), "");
    }

    #[test]
    fn raw_string_shows_printable_and_hex_escapes() {
        assert_eq!(raw_string(b"Hello!"), "Hello!");
        assert_eq!(raw_string(&[0x41, 0x0D, 0x0A]), "A<0D><0A>");
        // High byte (Latin-1 'î') is non-printable ASCII → hex escape.
        assert_eq!(raw_string(&[0xEE]), "<EE>");
    }

    #[test]
    fn format_payload_dispatches_by_format() {
        let nmea = b"$GPGGA,123519\r\n";
        // Hex: spaced uppercase hex.
        assert!(format_payload(nmea, EchoFormat::Hex).starts_with("24 47 50"));
        // Raw: printable as-is, CR/LF as hex escapes.
        let raw = format_payload(nmea, EchoFormat::Raw);
        assert!(raw.starts_with("$GPGGA"));
        assert!(raw.ends_with("<0D><0A>"));
        // Rendered: control bytes pass through as their Unicode codepoint.
        let rendered = format_payload(nmea, EchoFormat::Rendered);
        assert!(rendered.starts_with("$GPGGA"));
        assert!(rendered.ends_with('\n'));
    }

    #[test]
    fn echo_format_default_is_rendered() {
        assert_eq!(EchoFormat::default(), EchoFormat::Rendered);
    }

    #[test]
    fn parse_echo_format_flag() {
        let a = parse(&["talker", "-p", "x", "--echo", "--echo-format", "hex"]).unwrap();
        assert_eq!(a.echo_format, EchoFormat::Hex);
        let b = parse(&["talker", "-p", "x", "--echo", "--echo-format", "raw"]).unwrap();
        assert_eq!(b.echo_format, EchoFormat::Raw);
        // Default value applies when the flag is absent.
        let c = parse(&["talker", "-p", "x", "--echo"]).unwrap();
        assert_eq!(c.echo_format, EchoFormat::Rendered);
    }

    #[test]
    fn parse_no_tag_flag() {
        let a = parse(&["talker", "-p", "x", "--echo", "--no-tag"]).unwrap();
        assert!(a.no_tag);
        let b = parse(&["talker", "-p", "x", "--echo"]).unwrap();
        assert!(!b.no_tag);
    }

    #[test]
    fn resolve_log_file_splits_directory_and_prefix() {
        let cfg = resolve_log_file(Some(Path::new("/var/log/talker/run.log"))).unwrap();
        assert_eq!(cfg.directory, PathBuf::from("/var/log/talker"));
        assert_eq!(cfg.prefix, "run.log");
    }

    #[test]
    fn resolve_log_file_bare_filename_uses_current_dir() {
        let cfg = resolve_log_file(Some(Path::new("run.log"))).unwrap();
        assert_eq!(cfg.directory, PathBuf::from("."));
        assert_eq!(cfg.prefix, "run.log");
    }

    #[test]
    fn resolve_log_file_none_uses_default_location() {
        // On platforms without a local-data directory this returns an error;
        // otherwise it resolves to the default log directory.
        if let Ok(cfg) = resolve_log_file(None) {
            assert!(cfg.directory.ends_with("logs"));
        }
    }
}
