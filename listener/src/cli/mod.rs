//! CLI presentation layer (spec §3).
//!
//! A thin layer over the runtime [`Listener`]: it
//! turns arguments (or a profile) into channel configs, starts what can start,
//! says loudly what is down (§3.1), prints the `RuntimeEvent` stream, and shuts
//! down gracefully on every OS stop request. It contains no business logic —
//! channel construction lives in `runtime`/`config` (§3, §128).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::Parser;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::config::{
    check_channel, describe_channel_errors, templates, ChannelConfig, CheckedChannel,
    DefaultConfig, InterfaceConfig, Profile, SkippedChannel,
};
use crate::core::{ChannelId, ChannelState, RuntimeEvent};
use crate::diagnostics::{print, Console, EventLogChange, EventLogStatus, Stream};
use crate::runtime::{
    Listener, OpenedStart, ReconnectAttempt, ShutdownOutcome, RUNTIME_SHUTDOWN_LIMIT,
};
use crate::transport::STALL_WARNING;
use wiredata_cli::{exit_status, HealthWatch, EXIT_CANNOT_START};
use wiredata_stop::StopRequests;
use wiredata_ui::format::{compact_duration, thousands};

/// The baud rate of a quick-start serial channel when --baud is not given.
const DEFAULT_BAUD: u32 = 9600;

/// Receive and inspect byte-oriented data from serial and network sources.
#[derive(Parser, Debug)]
#[command(name = "listener", version, about)]
pub struct Cli {
    /// Load a workspace profile (TOML) and start all its valid channels.
    ///
    /// One source per run: a second one was silently ignored (LC-8).
    #[arg(long, value_name = "PATH", conflicts_with_all = ["udp", "serial"])]
    profile: Option<PathBuf>,

    /// Quick start: receive UDP datagrams on this port (binds 0.0.0.0).
    #[arg(
        long,
        value_name = "PORT",
        value_parser = clap::value_parser!(u16).range(1..),
        conflicts_with = "serial"
    )]
    udp: Option<u16>,

    /// Quick start: open this serial port (e.g. COM3 or /dev/ttyUSB0).
    #[arg(long, value_name = "PORT")]
    serial: Option<String>,

    /// Serial baud rate for --serial [default: 9600].
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    baud: Option<u32>,

    /// Stop and exit with code 2 unless every channel starts. Without it, a
    /// channel that fails to start is retried under its reconnect policy
    /// while the others run.
    #[arg(long)]
    require_all: bool,

    /// Launch the graphical interface. Also the default for a bare invocation
    /// (no source given) — e.g. double-clicking the executable.
    /// The GUI loads no source from the command line, so one given with it
    /// is refused rather than ignored.
    #[arg(short = 'g', long, conflicts_with_all = ["profile", "udp", "serial"])]
    pub gui: bool,

    /// Force the headless CLI runner, overriding the bare-invocation GUI default.
    /// (A source flag already implies headless; this is for the no-source case.)
    #[arg(long, conflicts_with = "gui")]
    pub cli: bool,
}

impl Cli {
    /// Whether any data source was requested on the command line.
    fn has_source(&self) -> bool {
        self.profile.is_some() || self.udp.is_some() || self.serial.is_some()
    }

    /// Whether to launch the GUI (§3). Explicit `--gui` always wins; explicit
    /// `--cli` or any source flag selects headless; a bare invocation (no source,
    /// no flag) defaults to the GUI so a double-clicked executable opens a window.
    pub fn wants_gui(&self) -> bool {
        if self.gui {
            true
        } else if self.cli {
            false
        } else {
            !self.has_source()
        }
    }

    /// A bare launch — no UI flag and no source. The double-click case, where a GUI
    /// failure (e.g. a headless box with no display) should hint at headless mode
    /// rather than surface a cryptic windowing error.
    pub fn is_bare_launch(&self) -> bool {
        !self.gui && !self.cli && !self.has_source()
    }
}

/// Parse the process arguments into a [`Cli`]. Kept separate from [`run`] so the
/// entry point can branch to the GUI before building the async runtime.
pub fn parse() -> Cli {
    match Cli::try_parse().and_then(Cli::refuse_ignored) {
        Ok(cli) => cli,
        Err(error) => error.exit(),
    }
}

impl Cli {
    /// Refuse `--baud` without `--serial`, which would be ignored (LC-8).
    /// clap's `requires` cannot say this: it is dropped while a flag that
    /// conflicts with `--serial`, such as `--udp`, is present.
    fn refuse_ignored(self) -> Result<Self, clap::Error> {
        if self.baud.is_some() && self.serial.is_none() {
            return Err(<Self as clap::CommandFactory>::command().error(
                clap::error::ErrorKind::MissingRequiredArgument,
                "--baud is used only with --serial",
            ));
        }
        Ok(self)
    }
}

/// How a Channel that is down is being retried, for its WARNING line (§3.1).
/// The schedule is the Channel's own reconnect policy, so no numbers.
const RETRYING: &str = "retrying under its reconnect policy";

/// A listener Channel's health, in listener's words for what happens while
/// it is down (§3.1).
fn health_watch() -> HealthWatch<ChannelId> {
    HealthWatch::new("reconnect is off, so it stays down")
}

/// The exit code for how the run ended (§3.1): a finalization abandoned at
/// the stop is exit code 4 (§113).
fn run_exit_status(outcome: &ShutdownOutcome, degraded: bool) -> u8 {
    exit_status(!outcome.is_complete(), degraded)
}

/// The summary's note on a Channel's recording faults and gaps, and on a
/// recording that was not recording at the stop, Raw then Display; empty
/// when there were none.
fn recording_note(faults: [u64; 2], down: [bool; 2]) -> String {
    let mut note = String::new();
    for ((tap, count), down) in [("Raw", faults[0]), ("Display", faults[1])]
        .into_iter()
        .zip(down)
    {
        let s = if count == 1 { "" } else { "s" };
        let said = match (count, down) {
            (0, false) => continue,
            (0, true) => "it was not recording at the stop".to_owned(),
            (_, false) => format!("{count} fault{s} or gap{s}"),
            (_, true) => {
                format!("{count} fault{s} or gap{s}, and it was not recording at the stop")
            }
        };
        note.push_str(&format!("; {tap} recording: {said} (see the event log)"));
    }
    note
}

/// The summary's note on how often each of a Channel's Match Rules fired,
/// in the order they are listed (ADR-108); empty when it has none.
fn firing_note(firings: &[(String, u64)]) -> String {
    let mut note = String::new();
    for (name, count) in firings {
        let rule = if name.is_empty() {
            "a match rule with no name".to_owned()
        } else {
            format!("match rule '{name}'")
        };
        let times = if *count == 1 { "time" } else { "times" };
        note.push_str(&format!("; {rule} fired {} {times}", thousands(*count)));
    }
    note
}

/// The summary's note on datagrams the operating system dropped before
/// Listener could read them (ADR-111): how many, or that this system cannot
/// count them; empty when none were counted.
fn drop_note(drops: crate::runtime::channel::KernelDrops) -> String {
    if drops.dropped > 0 {
        let noun = if drops.dropped == 1 {
            "datagram"
        } else {
            "datagrams"
        };
        format!(
            "; the operating system dropped at least {} {noun}",
            thousands(drops.dropped)
        )
    } else if drops.uncountable {
        "; datagrams the operating system dropped can't be counted on this system".to_owned()
    } else {
        String::new()
    }
}

/// Headless CLI entry point: build a Tokio runtime and run the event loop over the
/// already-parsed arguments (§3). The GUI path is dispatched in [`crate::run`].
pub fn run(cli: Cli) -> Result<ExitCode> {
    // §114, §118; non-fatal (§117). Both are held until the runtime has
    // stopped every Channel. While Channels run, every line goes through the
    // console's queue, so a console that stops taking output holds nothing up.
    let (event_log, console_guard) = crate::diagnostics::init_logging();
    let console = console_guard.console();
    let status = event_log.status();
    // A log that has already failed is reported here, so note it as seen: the
    // run's first tick then does not report it a second time.
    let _ = status.tend(Instant::now());
    match (status.folder(), status.problem()) {
        (_, Some(problem)) => console.err(format_args!(
            "WARNING: the event log is not being saved: {problem}"
        )),
        (Some(folder), None) => console.out(format_args!("event log: {}", folder.display())),
        (None, None) => {}
    }
    let runtime = tokio::runtime::Runtime::new().context("starting the async runtime")?;
    // Every OS stop request gets the graceful stop (§3.1). Listening starts
    // before any Channel, so a request during the starts is still graceful.
    let mut stop_requests = {
        let _runtime = runtime.enter();
        wiredata_stop::listen()
    };
    for problem in stop_requests.problems() {
        console.err(format_args!("WARNING: {problem}"));
    }
    let result = runtime.block_on(run_cli(cli, status, &console, &mut stop_requests));
    // A file operation stuck in the blocking pool would otherwise keep the
    // process alive after every Channel has been stopped (§113).
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_LIMIT);
    // A stream lost since the last tick is said while the event log can
    // still take it.
    report_lost_output(&console);
    // The wait is limited, so a log on a drive that stopped answering cannot
    // keep the process alive.
    let log_warning = event_log
        .shutdown(EVENT_LOG_STOP_LIMIT)
        .and_then(event_log_stop_warning);
    // Nothing is left for a slow console to hold up. Write out what is queued,
    // then the closing lines directly, so the summary cannot be among the
    // lines a full queue dropped.
    let not_shown = console.lines_not_shown();
    drop(console_guard);
    let end = result?;
    // Written directly, and never with `println!`: a stream nobody reads any
    // more must not turn the run's exit code into a panic's (ADR-106).
    for line in &end.closing {
        match line {
            Closing::Out(line) => print(Stream::Out, line),
            Closing::Err(line) => print(Stream::Err, line),
        }
    }
    if not_shown > 0 {
        print(Stream::Err, lines_not_shown_warning(not_shown));
    }
    if let Some(warning) = log_warning {
        print(Stream::Err, warning);
    }
    // Only now may a Windows console close, logoff or shutdown that is waiting
    // on the stop go ahead: it may end the process straight away.
    stop_requests.finish_until_exit();
    Ok(end.code)
}

/// Say once, in the event log, that a console stream stopped taking lines
/// (ADR-106). A lost standard output is also said on standard error, where
/// it may still be seen.
fn report_lost_output(console: &Console) {
    for (stream, error) in console.newly_lost() {
        let warning = lost_output_warning(stream, &error);
        tracing::warn!("{warning}");
        if stream == Stream::Out {
            console.err(format_args!("WARNING: {warning}"));
        }
    }
}

/// The warning for a console stream whose writes have started failing.
fn lost_output_warning(stream: Stream, error: &str) -> String {
    format!(
        "Writing to {} failed ({error}), so lines sent there may be lost. The channels \
         keep running, and the event log keeps the record.",
        stream.name()
    )
}

/// How long the exit waits for the event log to be written out.
const EVENT_LOG_STOP_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// The closing warning for an event log that was not completely written;
/// `None` when it was.
fn event_log_stop_warning(outcome: wiredata_log::ShutdownOutcome) -> Option<String> {
    use wiredata_log::ShutdownOutcome;
    match outcome {
        ShutdownOutcome::Clean => None,
        ShutdownOutcome::FinalWriteFailed(error) => Some(format!(
            "WARNING: the last lines of the event log could not be written: {error}"
        )),
        ShutdownOutcome::TimedOut => Some(format!(
            "WARNING: the event log was not written out within {} s, so its last lines \
             may be missing: the drive it is on is not answering",
            EVENT_LOG_STOP_LIMIT.as_secs()
        )),
        ShutdownOutcome::WorkerPanicked => Some(
            "WARNING: the event log's writer failed, so its last lines may be missing".to_owned(),
        ),
    }
}

/// The closing warning when the console's queue dropped lines (§114).
fn lines_not_shown_warning(not_shown: u64) -> String {
    format!(
        "WARNING: {} console line{} not shown: the console was not taking output",
        thousands(not_shown),
        if not_shown == 1 { " was" } else { "s were" }
    )
}

/// How a run ended: its exit code, and the lines that close it. They are
/// printed once the Channels have stopped and the console's queue is written
/// out.
struct RunEnd {
    code: ExitCode,
    closing: Vec<Closing>,
}

/// One closing line, for standard output or standard error.
enum Closing {
    Out(String),
    Err(String),
}

impl RunEnd {
    /// The run could not start; what went wrong has been printed.
    fn cannot_start() -> Self {
        Self {
            code: ExitCode::from(EXIT_CANNOT_START),
            closing: Vec::new(),
        }
    }
}

/// Where a run's stop requests come from: the operating system's
/// ([`StopRequests`]), or a test's.
trait StopSource {
    /// The next request, in words; `None` once nothing can send one.
    async fn next_stop(&mut self) -> Option<String>;
}

impl StopSource for StopRequests {
    async fn next_stop(&mut self) -> Option<String> {
        self.recv().await.map(|request| request.to_string())
    }
}

/// The stop reason when every stop listener has ended.
const STOP_LISTENERS_ENDED: &str = "the stop listeners ended";

async fn run_cli(
    cli: Cli,
    event_log: EventLogStatus,
    console: &Console,
    stop_requests: &mut impl StopSource,
) -> Result<RunEnd> {
    let (configs, skipped) = match build_channel_configs(&cli, console) {
        Ok(built) => built,
        Err(err) => {
            console.err(format_args!("ERROR: {}", describe_error(&err)));
            return Ok(RunEnd::cannot_start());
        }
    };
    // A channel that failed its check is part of the run (LC-1): it gets a
    // WARNING, a summary line and makes the run degraded, and --require-all
    // refuses to start without it.
    let mut health = health_watch();
    for gone in &skipped {
        console.err(format_args!(
            "WARNING: [{}] not loaded: {}",
            gone.name, gone.reason
        ));
        let id = ChannelId::new();
        health.add(id, &gone.name, false);
        // The WARNING above says it in this case's words.
        let _ = health.down(id, &gone.reason, RETRYING, Instant::now());
    }
    if configs.is_empty() {
        console.err("ERROR: the profile has no valid channels");
        return Ok(RunEnd::cannot_start());
    }
    if cli.require_all && !skipped.is_empty() {
        console.err("ERROR: --require-all, and a channel of the profile is not valid");
        return Ok(RunEnd::cannot_start());
    }

    let mut listener = Listener::with_default_capacities();
    let events = listener
        .take_events()
        .expect("the event stream is available exactly once");

    let (run, start_end) = start_channels(
        &mut listener,
        configs,
        cli.require_all,
        &mut health,
        console,
        stop_requests,
    )
    .await;
    let StartedRun {
        names,
        ids,
        running,
    } = run;
    let mut serving = Serving {
        listener,
        events,
        health,
        names,
        ids,
    };
    let stop_reason = match start_end {
        StartEnd::CannotStart(why) => {
            console.err(format_args!("ERROR: {why} — stopping"));
            serving.listener.shutdown().await;
            return Ok(RunEnd::cannot_start());
        }
        StartEnd::Stopped(reason) => reason,
        StartEnd::Go => {
            console.out(format_args!(
                "listening on {running} of {} channel(s) — press Ctrl-C to stop",
                serving.ids.len() + skipped.len()
            ));
            serving
                .until_stopped(console, &event_log, stop_requests)
                .await
        }
    };
    let Serving {
        mut listener,
        health,
        ..
    } = serving;

    // Also to the event log: Windows closes the console as a sign-out
    // begins, so the console's line can go with it.
    tracing::info!("Stopping the run: {stop_reason}");
    console.out(format_args!("stopping ({stop_reason})…"));
    // A start still opening when the stop came is left behind: an open cannot
    // be cancelled, and its Channel is still Starting, which the shutdown skips.
    let outcome = listener.shutdown().await;
    let mut closing = Vec::new();
    if !outcome.is_complete() {
        closing.push(Closing::Err(format!(
            "WARNING: finalization incomplete for {}: the end of their recordings may be \
             missing (see the event log)",
            outcome
                .incomplete
                .iter()
                .map(|name| format!("\"{name}\""))
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    closing.push(Closing::Out("stopped".to_owned()));
    closing.push(Closing::Out("summary:".to_owned()));
    // A recording that was not recording at the stop makes the run degraded,
    // as a Channel that was down does (ADR-107).
    let mut recording_down = false;
    for (id, line) in health.summary(Instant::now()) {
        // From the runtime's own tally: counting RecordingFaulted events here
        // lost those the shared queue dropped (LC-2).
        let down = listener.recording_down_at_stop(id);
        recording_down |= down.contains(&true);
        let note = recording_note(listener.recording_faults(id), down);
        let fired = firing_note(&listener.match_firings(id));
        let dropped = drop_note(listener.kernel_drops(id));
        let evidence = if listener.incomplete_recording_evidence(id) {
            "; incomplete_recording_evidence=true"
        } else {
            ""
        };
        closing.push(Closing::Out(format!(
            "  {line}{note}{dropped}{fired}{evidence}"
        )));
    }
    let lost = event_log.lost_entries();
    if lost > 0 {
        closing.push(Closing::Err(format!(
            "WARNING: {lost} event log lines were not saved; the log marks where"
        )));
    }
    Ok(RunEnd {
        code: ExitCode::from(run_exit_status(
            &outcome,
            health.degraded() || recording_down,
        )),
        closing,
    })
}

/// The Channels of a run once their first start has been tried.
struct StartedRun {
    names: HashMap<ChannelId, String>,
    /// In start order, for the health lines and the summary.
    ids: Vec<ChannelId>,
    /// How many started on the first try.
    running: usize,
}

/// How the first starts of a run ended.
#[derive(Debug, PartialEq, Eq)]
enum StartEnd {
    /// Serve the run.
    Go,
    /// The run cannot go on (exit code 2), for this reason.
    CannotStart(&'static str),
    /// A stop request came while a port was still opening, for this reason.
    Stopped(String),
}

/// Start what can start (§3.1): a Channel that fails to start is reported and
/// left to its reconnect policy while the others run. Also says why the run
/// cannot go on, when it cannot: `--require-all` with a Channel down, or
/// nothing running and nothing that will retry (exit code 2).
///
/// A stop request is read while each port opens, since an open can take
/// seconds (ADR-052). The open is then left behind, and the Channels not yet
/// reached are not started.
async fn start_channels(
    listener: &mut Listener,
    configs: Vec<CheckedChannel>,
    require_all: bool,
    health: &mut HealthWatch<ChannelId>,
    console: &Console,
    stop: &mut impl StopSource,
) -> (StartedRun, StartEnd) {
    let mut run = StartedRun {
        names: HashMap::new(),
        ids: Vec::new(),
        running: 0,
    };
    for checked in configs {
        let config = checked.get();
        if let Some(warning) = reconnect_off_warning(config) {
            console.err(warning);
        }
        let name = config.name.as_str().to_string();
        let retries = config.reconnect.enabled;
        let id = listener.add_channel(checked);
        run.names.insert(id, name.clone());
        run.ids.push(id);
        health.add(id, &name, retries);
        let started = match listener.begin_start(id) {
            Ok(ticket) => tokio::select! {
                opened = ticket.open() => listener.finish_start(opened),
                request = stop.next_stop() => {
                    let reason = request.unwrap_or_else(|| STOP_LISTENERS_ENDED.to_owned());
                    let why = "the run was stopped while its port was opening";
                    if let Some(line) = health.down(id, why, RETRYING, Instant::now()) {
                        console.err(line);
                    }
                    return (run, StartEnd::Stopped(reason));
                }
            },
            Err(err) => Err(err),
        };
        match started {
            Ok(()) => {
                console.out(format_args!("started \"{name}\""));
                health.up(id, Instant::now());
                run.running += 1;
            }
            Err(err) => {
                if let Some(line) = health.down(id, &err.to_string(), RETRYING, Instant::now()) {
                    console.err(line);
                }
            }
        }
    }
    let end = if require_all && run.running < run.ids.len() {
        StartEnd::CannotStart("not every channel started, and --require-all is set")
    } else if health.nothing_can_run() {
        StartEnd::CannotStart("no channel started, and none will retry")
    } else {
        StartEnd::Go
    };
    (run, end)
}

/// A run being served, from its first starts until a stop request.
struct Serving {
    listener: Listener,
    events: mpsc::Receiver<RuntimeEvent>,
    health: HealthWatch<ChannelId>,
    names: HashMap<ChannelId, String>,
    /// In start order, for the health lines and the summary.
    ids: Vec<ChannelId>,
}

/// A reconnect attempt's open, run off the loop, and the attempt it belongs to.
type Opening = (ReconnectAttempt, OpenedStart);

impl Serving {
    /// Serve the run until a stop request, or until the event stream closes,
    /// and return the reason in words.
    ///
    /// Auto-reconnect (§162) is driven here, since the runtime has no loop of
    /// its own. Each attempt's stop runs on this loop, bounded by the stop
    /// grace, but its open runs as a task: an open can take seconds
    /// (ADR-052), and a stop request must not wait for it. The same tick
    /// checks the event log, so a failure that starts mid-run is reported.
    async fn until_stopped(
        &mut self,
        console: &Console,
        event_log: &EventLogStatus,
        stop: &mut impl StopSource,
    ) -> String {
        let mut reconnect = tokio::time::interval(crate::retry::RECONNECT_CHECK_EVERY);
        let mut opening: JoinSet<Opening> = JoinSet::new();
        let mut opening_ids: HashSet<ChannelId> = HashSet::new();
        let reason = loop {
            tokio::select! {
                request = stop.next_stop() => {
                    // Opens still in flight are dropped with `opening`, but
                    // the runtime owns them: the shutdown withdraws them.
                    break request.unwrap_or_else(|| STOP_LISTENERS_ENDED.to_owned());
                }
                _ = reconnect.tick() => {
                    self.begin_reconnects(&mut opening, &mut opening_ids).await;
                    observe_health(&self.listener, &mut self.health, &self.ids, &self.names, console)
                        .await;
                    match event_log.tend(Instant::now()) {
                        Some(EventLogChange::StartedFailing(problem)) => {
                            console.err(format_args!(
                                "WARNING: the event log is not being saved: {problem}"
                            ));
                        }
                        Some(EventLogChange::Recovered { after }) => {
                            console.err(format_args!(
                                "the event log is being saved again after {}",
                                wiredata_cli::describe(after)
                            ));
                        }
                        None => {}
                    }
                    report_lost_output(console);
                }
                Some(landed) = opening.join_next(), if !opening.is_empty() => {
                    // An open that panicked would otherwise leave its Channel
                    // Starting for good; it ends the run as a panic here would.
                    let (attempt, opened) = landed.unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()));
                    opening_ids.remove(&attempt.id());
                    let started = self.listener.finish_start(opened).is_ok();
                    self.listener.finish_reconnect(attempt, started, Instant::now());
                }
                maybe = self.events.recv() => match maybe {
                    Some(event) => {
                        if let Some(line) = format_event(&event, &self.names) {
                            console.out(line);
                        }
                    }
                    None => break "the event stream closed".to_owned(),
                },
            }
        };
        // Capture effective states before shutdown turns every Channel into
        // Stopped. Initial startup interruptions have their own path.
        let now = Instant::now();
        for &id in &self.ids {
            if self.listener.state(id) == Some(ChannelState::Running) {
                self.health.up(id, now);
            } else {
                let why = if opening_ids.contains(&id) {
                    "reconnect in progress at stop"
                } else {
                    "channel down at stop"
                };
                self.health.down_at_stop(id, why, now);
            }
        }
        reason
    }

    /// Begin the reconnect attempts now due (§9.1): each reopens straight
    /// from Faulted, its open handed to `opening`. A Channel with an open in
    /// flight is not due again until that open lands.
    async fn begin_reconnects(
        &mut self,
        opening: &mut JoinSet<Opening>,
        opening_ids: &mut HashSet<ChannelId>,
    ) {
        let due = self
            .listener
            .reconnects_due(Instant::now(), |id| opening_ids.contains(&id));
        for attempt in due {
            let id = attempt.id();
            match self.listener.begin_reconnect(id) {
                Ok(ticket) => {
                    opening_ids.insert(id);
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "the run loop joins it; a panic ends the run, as it would here"
                    )]
                    opening.spawn(async move { (attempt, ticket.open().await) });
                }
                Err(_) => self
                    .listener
                    .finish_reconnect(attempt, false, Instant::now()),
            }
        }
    }
}

/// The warning for a recording Channel whose reconnect is off (§3.1): if its
/// device drops, the recording stops for the rest of the run.
fn reconnect_off_warning(config: &ChannelConfig) -> Option<String> {
    let records = config.raw_recording.enabled || config.display_recording.enabled;
    (records && !config.reconnect.enabled).then(|| {
        format!(
            "WARNING: [{}] records with reconnect off: if its device drops, nothing is \
             recorded until the run is restarted",
            config.name.as_str()
        )
    })
}

/// An error with its root cause, each stated once: an I/O error, for one,
/// often repeats its cause in its own message.
fn describe_error(err: &anyhow::Error) -> String {
    let top = err.to_string();
    let root = err.root_cause().to_string();
    if top == root || top.ends_with(&root) {
        top
    } else {
        format!("{top}: {root}")
    }
}

/// Bring the health watch up to date with the runtime (§3.1), printing what
/// changed: a Channel going down or recovering, retries running out, and the
/// five-minute reminder while any is down. Polled rather than driven by
/// events, so a dropped event cannot leave a Channel's health wrong.
async fn observe_health(
    listener: &Listener,
    health: &mut HealthWatch<ChannelId>,
    ids: &[ChannelId],
    names: &HashMap<ChannelId, String>,
    console: &Console,
) {
    let now = Instant::now();
    for &id in ids {
        let line = match listener.state(id) {
            Some(ChannelState::Running) => health.up(id, now),
            Some(ChannelState::Faulted) => {
                let reason = latest_error(listener, id, &names[&id]).await;
                health.down(id, &reason, RETRYING, now)
            }
            // Starting and Stopping are passing through.
            _ => None,
        };
        if let Some(line) = line {
            console.err(line);
        }
    }
    for line in health.reminders(now) {
        console.err(line);
    }
}

/// Why a Channel is down: the newest error in its diagnostics, without the
/// Channel-name prefix a start fault carries.
async fn latest_error(listener: &Listener, id: ChannelId, name: &str) -> String {
    let message = listener
        .snapshot(id)
        .await
        .and_then(|snap| snap.diagnostics.errors.last().map(|d| d.message.clone()));
    match message {
        Some(message) => message
            .strip_prefix(&format!("{name}: "))
            .map_or_else(|| message.clone(), str::to_owned),
        None => "see the event log".to_owned(),
    }
}

/// A profile Channel the run does not load, and why, in words.
#[derive(Debug)]
struct NotLoaded {
    name: String,
    reason: String,
}

impl From<SkippedChannel> for NotLoaded {
    fn from(skipped: SkippedChannel) -> Self {
        Self {
            reason: describe_channel_errors(&skipped.errors),
            name: skipped.name,
        }
    }
}

/// Why a Channel that passed its check can still never start, or `None`
/// (ADR-112). The GUI keeps such a Channel for editing and will not start it;
/// a CLI run cannot be edited, so it does not load it. Mark and Space parity
/// and 1.5 stop bits are the transport build's to refuse, so they are asked
/// of it.
fn never_starts(config: &ChannelConfig) -> Option<String> {
    match &config.interface {
        InterfaceConfig::Udp(udp) if udp.port == 0 => {
            Some("its UDP port is 0, which means no port has been chosen".to_owned())
        }
        InterfaceConfig::Udp(_) => None,
        InterfaceConfig::Serial(serial) if serial.port.trim().is_empty() => {
            Some("no serial port is chosen".to_owned())
        }
        InterfaceConfig::Serial(serial) if serial.baud_rate == 0 => {
            Some("its baud rate is 0".to_owned())
        }
        InterfaceConfig::Serial(serial) => {
            crate::runtime::build::build_serial(ChannelId::new(), serial)
                .err()
                .map(|error| error.to_string())
        }
    }
}

/// Build the channels to run from the profile or the quick-start flags, and
/// the profile's channels the run does not load: those that failed their
/// check, and those that can never start (ADR-112). Per §71 those are
/// skipped, not fatal; the run counts them (LC-1).
fn build_channel_configs(
    cli: &Cli,
    console: &Console,
) -> Result<(Vec<CheckedChannel>, Vec<NotLoaded>)> {
    if let Some(path) = &cli.profile {
        let (profile, warnings) = Profile::load_with_warnings(path)
            .with_context(|| format!("loading profile {}", path.display()))?;
        for warning in warnings {
            console.err(format_args!("warning: {warning}"));
        }
        let mut valid = Vec::new();
        let mut skipped = Vec::new();
        for checked in profile.check_channels() {
            match checked {
                Ok(checked) => match never_starts(checked.get()) {
                    None => valid.push(checked),
                    Some(reason) => skipped.push(NotLoaded {
                        name: checked.get().name.as_str().to_owned(),
                        reason,
                    }),
                },
                Err(skipped_channel) => skipped.push(skipped_channel.into()),
            }
        }
        return Ok((valid, skipped));
    }

    let config = if let Some(port) = cli.udp {
        let mut config = templates::udp_template();
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.port = port;
        }
        config
    } else if let Some(port) = &cli.serial {
        let mut config = templates::serial_template();
        if let InterfaceConfig::Serial(serial) = &mut config.interface {
            serial.port = port.clone();
            serial.baud_rate = cli.baud.unwrap_or(DEFAULT_BAUD);
        }
        config
    } else {
        bail!("specify --profile, --udp, or --serial (see --help)");
    };

    match check_channel(config, &DefaultConfig::default()) {
        Ok(checked) => match never_starts(checked.get()) {
            None => Ok((vec![checked], Vec::new())),
            Some(reason) => bail!("the channel from these flags can never start: {reason}"),
        },
        Err(errors) => bail!(
            "the channel from these flags is not valid: {}",
            describe_channel_errors(&errors)
        ),
    }
}

/// One line for a runtime event, naming the Channel (§3.1). An id with no name
/// is shown as its UUID. Lifecycle events give no line: the health watch
/// reports a Channel going down, its reminders and its recovery, instead of a
/// line for every retry.
fn format_event(event: &RuntimeEvent, names: &HashMap<ChannelId, String>) -> Option<String> {
    let label = |id: &ChannelId| names.get(id).cloned().unwrap_or_else(|| id.to_string());
    Some(match event {
        RuntimeEvent::ChannelStarted(_)
        | RuntimeEvent::ChannelStopped(_)
        | RuntimeEvent::ChannelFaulted(_)
        | RuntimeEvent::ChannelReconnecting(..)
        | RuntimeEvent::ChannelReconnected(_) => return None,
        RuntimeEvent::RecordingFaulted(id, tap) => {
            format!("[{}] {} recording faulted", label(id), tap.label())
        }
        RuntimeEvent::RecordingStarted(id, tap) => {
            format!("[{}] {} recording started", label(id), tap.label())
        }
        RuntimeEvent::WarningRaised(id) => format!("[{}] warning raised", label(id)),
        RuntimeEvent::ReceptionStalled(id, _) => format!(
            "[{}] reception stalled over {}: listener is not keeping up; serial bytes may be lost",
            label(id),
            compact_duration(STALL_WARNING),
        ),
        RuntimeEvent::ReceptionResumed(id, dur) => format!(
            "[{}] reception resumed after a {} stall; serial bytes may have been lost",
            label(id),
            compact_duration(*dur),
        ),
        RuntimeEvent::ControlLinesChanged(id) => format!("[{}] control lines changed", label(id)),
        // A rule can fire many times a second. A Notify rule says it in the
        // log, at most once per five minutes, and the summary gives every
        // rule's total (ADR-108).
        RuntimeEvent::MatchTriggered(..) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test config that passes the channel check, as the runtime requires.
    fn checked(config: ChannelConfig) -> CheckedChannel {
        check_channel(config, &DefaultConfig::default()).expect("test config passes the check")
    }
    use std::time::Duration;

    /// A test's stop requests: each string sent is one request.
    impl StopSource for mpsc::UnboundedReceiver<String> {
        async fn next_stop(&mut self) -> Option<String> {
            self.recv().await
        }
    }

    /// A stop source that never sends, for a start that must run to the end.
    fn no_stops() -> (
        mpsc::UnboundedSender<String>,
        mpsc::UnboundedReceiver<String>,
    ) {
        mpsc::unbounded_channel()
    }

    /// LC-8: a second source, a --baud without --serial, or a source with
    /// --gui used to be ignored without a word, running fewer channels.
    #[test]
    fn flags_that_would_be_ignored_are_refused() {
        for args in [
            &["listener", "--udp", "10110", "--serial", "COM3"][..],
            &["listener", "--profile", "p.toml", "--udp", "9000"],
            &["listener", "--udp", "9000", "--baud", "4800"],
            &["listener", "--gui", "--profile", "p.toml"],
        ] {
            let parsed = Cli::try_parse_from(args).and_then(Cli::refuse_ignored);
            assert!(parsed.is_err(), "{args:?}");
        }
        let cli = Cli::try_parse_from(["listener", "--serial", "COM3"]).unwrap();
        assert_eq!(
            cli.baud, None,
            "the default is applied where the channel is built"
        );
        let serial = Cli::try_parse_from(["listener", "--serial", "COM3", "--baud", "4800"]);
        assert!(serial.and_then(Cli::refuse_ignored).is_ok());
    }

    #[test]
    fn a_quick_start_baud_of_zero_is_refused() {
        assert!(Cli::try_parse_from(["listener", "--serial", "COM3", "--baud", "0"]).is_err());
    }

    /// ADR-112: a channel that passed its check but can never start is not
    /// loaded. Each case says why in its own words; a channel that can start
    /// gives none.
    #[test]
    fn a_channel_that_can_never_start_says_why() {
        use crate::config::{Parity, StopBits};
        let udp = |port| {
            let mut config = templates::udp_template();
            if let InterfaceConfig::Udp(udp) = &mut config.interface {
                udp.port = port;
            }
            config
        };
        let serial = |change: fn(&mut crate::config::SerialConfig)| {
            let mut config = templates::serial_template();
            if let InterfaceConfig::Serial(serial) = &mut config.interface {
                serial.port = "COM3".to_owned();
                change(serial);
            }
            config
        };
        assert_eq!(never_starts(&udp(10110)), None);
        assert_eq!(never_starts(&serial(|_| {})), None);
        let cases = [
            (udp(0), "its UDP port is 0"),
            (
                serial(|s| s.port = " ".to_owned()),
                "no serial port is chosen",
            ),
            (serial(|s| s.baud_rate = 0), "its baud rate is 0"),
            (serial(|s| s.parity = Parity::Mark), "Mark or Space parity"),
            (serial(|s| s.parity = Parity::Space), "Mark or Space parity"),
            (
                serial(|s| s.stop_bits = StopBits::OnePointFive),
                "1.5 stop bits",
            ),
        ];
        for (config, words) in cases {
            let why = never_starts(&config).expect("it can never start");
            assert!(why.contains(words), "{why}");
        }
    }

    /// ADR-112: such a channel in a profile is counted like one that failed
    /// its check, and the channels that can start still load.
    #[test]
    fn a_profile_channel_that_can_never_start_is_not_loaded() {
        let mut path = std::env::temp_dir();
        path.push(format!("listener-cli-{}.toml", uuid::Uuid::new_v4()));
        let mut profile = Profile::new("one port unchosen");
        let mut good = templates::udp_template();
        good.name = crate::core::ChannelName::new("Good");
        if let InterfaceConfig::Udp(udp) = &mut good.interface {
            udp.port = 10110;
        }
        let mut unchosen = templates::udp_template();
        unchosen.name = crate::core::ChannelName::new("Unchosen");
        profile.channels = vec![good, unchosen];
        profile.save(&path).unwrap();

        let cli = Cli {
            profile: Some(path.clone()),
            ..base_cli()
        };
        let (configs, skipped) = build_channel_configs(&cli, &Console::discard()).unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].get().name.as_str(), "Good");
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].name, "Unchosen");
        assert!(
            skipped[0].reason.contains("UDP port is 0"),
            "{}",
            skipped[0].reason
        );
        let _ = std::fs::remove_file(&path);
    }

    /// LC-10: a quick-start port of 0 would bind a port the OS picks, which
    /// nobody could send to.
    #[test]
    fn a_quick_start_port_of_zero_is_refused() {
        assert!(Cli::try_parse_from(["listener", "--cli", "--udp", "0"]).is_err());
        assert!(Cli::try_parse_from(["listener", "--cli", "--udp", "10110"]).is_ok());
    }

    fn base_cli() -> Cli {
        Cli {
            profile: None,
            udp: None,
            serial: None,
            baud: None,
            require_all: false,
            gui: false,
            cli: false,
        }
    }

    /// A UDP channel on a loopback port held by another socket, so its start
    /// fails — the stand-in for an adapter that has not enumerated yet.
    fn blocked_udp_channel(name: &str, retries: bool) -> (ChannelConfig, std::net::UdpSocket) {
        let port = crate::test_ports::reserve_udp_port();
        let blocker = std::net::UdpSocket::bind(("127.0.0.1", port)).unwrap();
        let mut config = templates::udp_template();
        config.name = crate::core::ChannelName::new(name);
        config.reconnect.enabled = retries;
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.bind_address = "127.0.0.1".to_string();
            udp.port = port;
        }
        (config, blocker)
    }

    fn free_udp_channel(name: &str) -> ChannelConfig {
        let mut config = templates::udp_template();
        config.name = crate::core::ChannelName::new(name);
        if let InterfaceConfig::Udp(udp) = &mut config.interface {
            udp.bind_address = "127.0.0.1".to_string();
            udp.port = crate::test_ports::reserve_udp_port();
        }
        config
    }

    #[tokio::test]
    async fn a_channel_that_will_retry_keeps_the_run_going() {
        // §3.1: start what can start. One channel down but retrying is no
        // reason to stop; the health lines say what is down.
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let (late, _blocker) = blocked_udp_channel("GPS", true);
        let mut health = health_watch();
        let (_tx, mut stops) = no_stops();
        let (run, end) = start_channels(
            &mut listener,
            vec![checked(late), checked(free_udp_channel("AIS"))],
            false,
            &mut health,
            &Console::discard(),
            &mut stops,
        )
        .await;
        assert_eq!(end, StartEnd::Go);
        assert_eq!(run.running, 1);
        assert!(health.degraded(), "until GPS starts");
        listener.shutdown().await;
    }

    #[tokio::test]
    async fn nothing_running_and_nothing_retrying_stops_the_run() {
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let (down, _blocker) = blocked_udp_channel("GPS", false);
        let mut health = health_watch();
        let (_tx, mut stops) = no_stops();
        let (_, end) = start_channels(
            &mut listener,
            vec![checked(down)],
            false,
            &mut health,
            &Console::discard(),
            &mut stops,
        )
        .await;
        assert_eq!(
            end,
            StartEnd::CannotStart("no channel started, and none will retry")
        );
        listener.shutdown().await;
    }

    #[tokio::test]
    async fn require_all_stops_the_run_when_any_channel_is_down() {
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        let (late, _blocker) = blocked_udp_channel("GPS", true);
        let mut health = health_watch();
        let (_tx, mut stops) = no_stops();
        let (_, end) = start_channels(
            &mut listener,
            vec![checked(late), checked(free_udp_channel("AIS"))],
            true,
            &mut health,
            &Console::discard(),
            &mut stops,
        )
        .await;
        assert_eq!(
            end,
            StartEnd::CannotStart("not every channel started, and --require-all is set")
        );
        listener.shutdown().await;
    }

    #[tokio::test]
    async fn a_stop_during_a_slow_first_open_ends_the_start() {
        // A port can take 10 s to open (ADR-052). A stop request that arrives
        // meanwhile ends the start at once instead of waiting for the open,
        // and the Channels not yet reached are not started.
        let mut listener = Listener::with_default_capacities();
        let _events = listener.take_events();
        listener.delay_opens_for_test(Duration::from_secs(10));
        let mut health = health_watch();
        let (tx, mut stops) = no_stops();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = tx.send("the test's stop".to_owned());
        });
        let asked = Instant::now();
        let (run, end) = tokio::time::timeout(
            Duration::from_secs(5),
            start_channels(
                &mut listener,
                vec![
                    checked(free_udp_channel("GPS")),
                    checked(free_udp_channel("AIS")),
                ],
                false,
                &mut health,
                &Console::discard(),
                &mut stops,
            ),
        )
        .await
        .expect("the start waited for the open");
        assert!(
            asked.elapsed() < Duration::from_secs(2),
            "{:?}",
            asked.elapsed()
        );
        assert_eq!(end, StartEnd::Stopped("the test's stop".to_owned()));
        assert_eq!(run.ids.len(), 1, "AIS was not reached");
        assert_eq!(listener.state(run.ids[0]), Some(ChannelState::Starting));
        // The shutdown withdraws the open left behind. It is still out at the
        // deadline, so the stop is reported incomplete, not skipped.
        let outcome = listener.shutdown().await;
        assert_eq!(outcome.incomplete.len(), 1);
        assert_eq!(listener.state(run.ids[0]), Some(ChannelState::Stopped));
    }

    #[tokio::test(start_paused = true)]
    async fn p1b_stop_health_includes_between_tick_changes() {
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        let (config, blocker) = blocked_udp_channel("GPS", true);
        let id = listener.add_channel(checked(config));
        let mut health = health_watch();
        health.add(id, "GPS", true);
        health.up(id, Instant::now());
        assert!(listener.start(id).await.is_err());
        let mut serving = Serving {
            listener,
            events,
            health,
            names: HashMap::from([(id, "GPS".to_owned())]),
            ids: vec![id],
        };
        let (tx, mut stops) = no_stops();
        tx.send("stop".to_owned()).unwrap();
        serving
            .until_stopped(&Console::discard(), &EventLogStatus::absent(), &mut stops)
            .await;
        assert!(serving.health.degraded());
        drop(blocker);
        let ticket = serving.listener.begin_reconnect(id).unwrap();
        serving.health.up(id, Instant::now());
        let (tx, mut stops) = no_stops();
        tx.send("stop".to_owned()).unwrap();
        serving
            .until_stopped(&Console::discard(), &EventLogStatus::absent(), &mut stops)
            .await;
        assert!(serving.health.degraded());
        serving.listener.finish_start(ticket.open().await).unwrap();
        let (tx, mut stops) = no_stops();
        tx.send("stop".to_owned()).unwrap();
        serving
            .until_stopped(&Console::discard(), &EventLogStatus::absent(), &mut stops)
            .await;
        assert!(!serving.health.degraded());
        assert!(serving.listener.shutdown().await.is_complete());
    }

    #[tokio::test]
    async fn a_stop_is_read_while_a_reconnect_is_still_opening() {
        // A Channel reconnecting to a port that is slow to open must not hold
        // up a stop request: the other Channels' recordings have to finish
        // within the time the operating system gives a logoff or shutdown.
        let mut listener = Listener::with_default_capacities();
        let events = listener.take_events().unwrap();
        listener.set_reconnect_backoff_for_test(crate::retry::Backoff {
            first: Duration::from_millis(1),
            max: Duration::from_millis(1),
        });
        let (late, _blocker) = blocked_udp_channel("GPS", true);
        let mut health = health_watch();
        let (tx, mut stops) = no_stops();
        let (run, end) = start_channels(
            &mut listener,
            vec![checked(late), checked(free_udp_channel("AIS"))],
            false,
            &mut health,
            &Console::discard(),
            &mut stops,
        )
        .await;
        assert_eq!(end, StartEnd::Go);
        let gps = run.ids[0];
        // From here every open takes 10 s, so GPS's next attempt is slow.
        listener.delay_opens_for_test(Duration::from_secs(10));
        let mut serving = Serving {
            listener,
            events,
            health,
            names: run.names,
            ids: run.ids,
        };
        // The first reconnect check arms GPS's retry, the next one 500 ms later
        // makes the attempt; the stop comes while its open is outstanding.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1_200)).await;
            let _ = tx.send("the test's stop".to_owned());
        });
        let reason = tokio::time::timeout(
            Duration::from_secs(5),
            serving.until_stopped(&Console::discard(), &EventLogStatus::absent(), &mut stops),
        )
        .await
        .expect("the stop waited for the open");
        assert_eq!(reason, "the test's stop");
        assert_eq!(
            serving.listener.state(gps),
            Some(ChannelState::Starting),
            "GPS's open was still outstanding"
        );
        // The shutdown withdraws GPS's open. Still out at the deadline, it is
        // reported incomplete, and the shutdown waits no longer than that.
        let asked = Instant::now();
        let outcome = serving.listener.shutdown().await;
        assert_eq!(outcome.incomplete.len(), 1);
        assert!(
            asked.elapsed() < Listener::STOP_GRACE + Duration::from_secs(1),
            "{:?}",
            asked.elapsed()
        );
        assert_eq!(serving.listener.state(gps), Some(ChannelState::Stopped));
    }

    #[test]
    fn a_recording_channel_with_reconnect_off_is_warned_about_at_start() {
        let mut config = templates::udp_template();
        config.name = crate::core::ChannelName::new("GPS");
        config.reconnect.enabled = false;
        assert_eq!(reconnect_off_warning(&config), None, "it does not record");
        config.raw_recording.enabled = true;
        assert_eq!(
            reconnect_off_warning(&config).as_deref(),
            Some(
                "WARNING: [GPS] records with reconnect off: if its device drops, nothing \
                 is recorded until the run is restarted"
            )
        );
        config.reconnect.enabled = true;
        assert_eq!(reconnect_off_warning(&config), None);
    }

    #[test]
    fn a_lost_stream_warning_names_the_stream_and_its_error_and_says_the_run_goes_on() {
        assert_eq!(
            lost_output_warning(Stream::Out, "The pipe is being closed."),
            "Writing to standard output failed (The pipe is being closed.), so lines sent \
             there may be lost. The channels keep running, and the event log keeps the \
             record."
        );
    }

    #[test]
    fn an_error_and_its_root_cause_are_each_stated_once() {
        let io = std::io::Error::new(std::io::ErrorKind::NotFound, "file missing");
        let err = anyhow::Error::new(io).context("loading profile p.toml");
        assert_eq!(describe_error(&err), "loading profile p.toml: file missing");
        let plain = anyhow::anyhow!("specify a source");
        assert_eq!(describe_error(&plain), "specify a source");
    }

    #[test]
    fn the_exit_code_says_how_the_run_ended() {
        // §3.1: healthy 0, degraded 3, finalization incomplete 4 — and 4 wins,
        // since it is the one that says recorded data may be missing.
        let complete = ShutdownOutcome::default();
        let incomplete = ShutdownOutcome {
            incomplete: vec!["GPS".to_owned()],
        };
        assert_eq!(run_exit_status(&complete, false), 0);
        assert_eq!(run_exit_status(&complete, true), 3);
        assert_eq!(run_exit_status(&incomplete, false), 4);
        assert_eq!(run_exit_status(&incomplete, true), 4);
    }

    #[test]
    fn the_summary_notes_recording_faults_and_gaps() {
        assert_eq!(recording_note([0, 0], [false, false]), "");
        assert_eq!(
            recording_note([2, 1], [false, false]),
            "; Raw recording: 2 faults or gaps (see the event log); Display recording: \
             1 fault or gap (see the event log)"
        );
    }

    #[test]
    fn the_summary_says_which_recording_was_not_recording_at_the_stop() {
        assert_eq!(
            recording_note([2, 0], [true, false]),
            "; Raw recording: 2 faults or gaps, and it was not recording at the stop \
             (see the event log)"
        );
        assert_eq!(
            recording_note([0, 1], [false, true]),
            "; Display recording: 1 fault or gap, and it was not recording at the stop \
             (see the event log)"
        );
        assert_eq!(
            recording_note([0, 0], [true, false]),
            "; Raw recording: it was not recording at the stop (see the event log)"
        );
    }

    /// ADR-111: the summary gives the datagrams the operating system
    /// dropped, or says this system cannot count them.
    #[test]
    fn the_summary_says_what_the_operating_system_dropped() {
        use crate::runtime::channel::KernelDrops;
        assert_eq!(drop_note(KernelDrops::default()), "");
        assert_eq!(
            drop_note(KernelDrops {
                dropped: 98_939,
                uncountable: false
            }),
            "; the operating system dropped at least 98,939 datagrams"
        );
        assert_eq!(
            drop_note(KernelDrops {
                dropped: 1,
                uncountable: false
            }),
            "; the operating system dropped at least 1 datagram"
        );
        assert_eq!(
            drop_note(KernelDrops {
                dropped: 0,
                uncountable: true
            }),
            "; datagrams the operating system dropped can't be counted on this system"
        );
    }

    #[test]
    fn bare_invocation_defaults_to_the_gui() {
        let cli = base_cli(); // no source, no flag
        assert!(cli.wants_gui());
        assert!(cli.is_bare_launch());
    }

    #[test]
    fn a_source_flag_selects_headless() {
        let cli = Cli {
            udp: Some(9000),
            ..base_cli()
        };
        assert!(!cli.wants_gui());
        assert!(!cli.is_bare_launch());
    }

    #[test]
    fn explicit_flags_override_the_default() {
        // --gui with no source → GUI (and not a "bare" launch needing the hint).
        let gui = Cli {
            gui: true,
            ..base_cli()
        };
        assert!(gui.wants_gui());
        assert!(!gui.is_bare_launch());

        // --cli with no source → headless (the user asked for it).
        let headless = Cli {
            cli: true,
            ..base_cli()
        };
        assert!(!headless.wants_gui());
        assert!(!headless.is_bare_launch());

        // --gui still wins even with a source present.
        let gui_with_source = Cli {
            gui: true,
            udp: Some(9000),
            ..base_cli()
        };
        assert!(gui_with_source.wants_gui());
    }

    #[test]
    fn udp_quick_start_sets_the_port() {
        let cli = Cli {
            udp: Some(9000),
            ..base_cli()
        };
        let (configs, _) = build_channel_configs(&cli, &Console::discard()).unwrap();
        assert_eq!(configs.len(), 1);
        match &configs[0].get().interface {
            InterfaceConfig::Udp(udp) => assert_eq!(udp.port, 9000),
            other => panic!("expected UDP, got {other:?}"),
        }
    }

    #[test]
    fn serial_quick_start_sets_port_and_baud() {
        let cli = Cli {
            serial: Some("COM7".to_string()),
            baud: Some(4800),
            ..base_cli()
        };
        let (configs, _) = build_channel_configs(&cli, &Console::discard()).unwrap();
        match &configs[0].get().interface {
            InterfaceConfig::Serial(serial) => {
                assert_eq!(serial.port, "COM7");
                assert_eq!(serial.baud_rate, 4800);
            }
            other => panic!("expected serial, got {other:?}"),
        }
    }

    #[test]
    fn events_name_the_channel_rather_than_its_uuid() {
        // §3.1: output names Channels by name. An id with no name falls
        // back to the UUID.
        let id = crate::core::ChannelId::new();
        let names = std::collections::HashMap::from([(id, "GPS feed".to_owned())]);
        assert_eq!(
            format_event(&RuntimeEvent::ControlLinesChanged(id), &names).as_deref(),
            Some("[GPS feed] control lines changed")
        );
        let unnamed = crate::core::ChannelId::new();
        assert_eq!(
            format_event(&RuntimeEvent::ControlLinesChanged(unnamed), &names),
            Some(format!("[{unnamed}] control lines changed"))
        );
    }

    #[test]
    fn dropped_console_lines_are_counted_in_the_closing_warning() {
        assert_eq!(
            lines_not_shown_warning(1),
            "WARNING: 1 console line was not shown: the console was not taking output"
        );
        assert_eq!(
            lines_not_shown_warning(11_810),
            "WARNING: 11,810 console lines were not shown: the console was not taking output"
        );
    }

    #[test]
    fn stall_events_print_both_lines_with_the_channel_prefix() {
        let id = crate::core::ChannelId::new();
        let names = std::collections::HashMap::from([(id, "GPS".to_owned())]);
        assert_eq!(
            format_event(
                &RuntimeEvent::ReceptionStalled(id, std::time::Duration::from_millis(262)),
                &names
            )
            .as_deref(),
            Some("[GPS] reception stalled over 250 ms: listener is not keeping up; serial bytes may be lost")
        );
        assert_eq!(
            format_event(
                &RuntimeEvent::ReceptionResumed(id, std::time::Duration::from_millis(1840)),
                &names
            )
            .as_deref(),
            Some("[GPS] reception resumed after a 1.84 s stall; serial bytes may have been lost")
        );
    }

    #[test]
    fn lifecycle_events_are_left_to_the_health_lines() {
        // A retry loop would otherwise print reconnecting, stopped and FAULTED
        // for every attempt; the health watch says it once, then reminds.
        let id = crate::core::ChannelId::new();
        let names = std::collections::HashMap::new();
        for event in [
            RuntimeEvent::ChannelStarted(id),
            RuntimeEvent::ChannelStopped(id),
            RuntimeEvent::ChannelFaulted(id),
            RuntimeEvent::ChannelReconnecting(id, 3),
            RuntimeEvent::ChannelReconnected(id),
        ] {
            assert_eq!(format_event(&event, &names), None, "{event:?}");
        }
    }

    #[test]
    fn a_rule_firing_gives_no_line_and_the_summary_gives_each_rules_total() {
        // ADR-108: a rule can fire many times a second.
        let id = crate::core::ChannelId::new();
        let names = std::collections::HashMap::new();
        let rule = crate::core::MatchRuleId::new();
        assert_eq!(
            format_event(&RuntimeEvent::MatchTriggered(id, rule), &names),
            None
        );
        assert_eq!(firing_note(&[]), "");
        assert_eq!(
            firing_note(&[
                ("GGA time".to_owned(), 72_000),
                (String::new(), 1),
                ("never".to_owned(), 0),
            ]),
            "; match rule 'GGA time' fired 72,000 times; a match rule with no name fired \
             1 time; match rule 'never' fired 0 times"
        );
    }

    #[test]
    fn no_source_is_an_error() {
        assert!(build_channel_configs(&base_cli(), &Console::discard()).is_err());
    }

    #[test]
    fn profile_loads_valid_channels_and_skips_invalid() {
        let mut path = std::env::temp_dir();
        path.push(format!("listener-cli-{}.toml", uuid::Uuid::new_v4()));

        let mut profile = Profile::new("test workspace");
        let good = free_udp_channel("Good");
        let mut bad = free_udp_channel("Bad"); // unique names (§6) — isolate the
        bad.retention = crate::config::RetentionConfig::default(); // all-None → invalid (§80)
        profile.channels = vec![good, bad];
        profile.save(&path).unwrap();

        let cli = Cli {
            profile: Some(path.clone()),
            ..base_cli()
        };
        let (configs, skipped) = build_channel_configs(&cli, &Console::discard()).unwrap();
        // The valid channel loads; the unbounded-retention one is skipped, and
        // returned so the run can count it (LC-1).
        assert_eq!(configs.len(), 1);
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].name, "Bad");

        let _ = std::fs::remove_file(&path);
    }

    /// LC-1: a channel skipped at load used to drop out of the run: exit 0, no
    /// summary line, and --require-all ran without it.
    #[tokio::test]
    async fn a_skipped_channel_is_counted_by_the_run() {
        let mut path = std::env::temp_dir();
        path.push(format!("listener-cli-{}.toml", uuid::Uuid::new_v4()));
        let mut profile = Profile::new("one bad channel");
        let good = free_udp_channel("Good");
        let mut bad = free_udp_channel("Bad");
        bad.retention = crate::config::RetentionConfig::default();
        profile.channels = vec![good, bad];
        profile.save(&path).unwrap();

        let run = |require_all| Cli {
            profile: Some(path.clone()),
            require_all,
            ..base_cli()
        };
        let (stop, mut stops) = no_stops();
        stop.send("test stop".to_owned()).unwrap();
        let end = run_cli(
            run(false),
            EventLogStatus::absent(),
            &Console::discard(),
            &mut stops,
        )
        .await
        .unwrap();
        let summary: Vec<String> = end
            .closing
            .iter()
            .filter_map(|line| match line {
                Closing::Out(line) => Some(line.clone()),
                Closing::Err(_) => None,
            })
            .collect();
        assert!(
            summary.iter().any(|l| l.contains("[Bad] never started")),
            "{summary:?}"
        );
        assert_eq!(
            end.code,
            ExitCode::from(exit_status(false, true)),
            "degraded"
        );

        let (_stop, mut stops) = no_stops();
        let end = run_cli(
            run(true),
            EventLogStatus::absent(),
            &Console::discard(),
            &mut stops,
        )
        .await
        .unwrap();
        assert_eq!(end.code, ExitCode::from(EXIT_CANNOT_START));
        let _ = std::fs::remove_file(&path);
    }

    /// ADR-107: a recording that is not recording at the stop makes the run
    /// degraded, as a Channel that was down does. A recording "inside" a
    /// plain file, which can never open, stands in for a drive that has gone.
    #[tokio::test]
    async fn a_recording_that_is_not_recording_at_the_stop_makes_the_run_degraded() {
        let blocker =
            std::env::temp_dir().join(format!("listener-cli-{}.file", uuid::Uuid::new_v4()));
        std::fs::write(&blocker, b"not a folder").unwrap();
        let mut path = std::env::temp_dir();
        path.push(format!("listener-cli-{}.toml", uuid::Uuid::new_v4()));
        let mut profile = Profile::new("recording down");
        let mut channel = free_udp_channel("Rec");
        channel.raw_recording.enabled = true;
        channel.raw_recording.destination = Some(blocker.join("rec.raw"));
        profile.channels = vec![channel];
        profile.save(&path).unwrap();

        let (stop, mut stops) = no_stops();
        // After the start, so the recording has tried to begin.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = stop.send("test stop".to_owned());
        });
        let cli = Cli {
            profile: Some(path.clone()),
            ..base_cli()
        };
        let end = run_cli(
            cli,
            EventLogStatus::absent(),
            &Console::discard(),
            &mut stops,
        )
        .await
        .unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&blocker);

        let summary: Vec<String> = end
            .closing
            .iter()
            .filter_map(|line| match line {
                Closing::Out(line) => Some(line.clone()),
                Closing::Err(_) => None,
            })
            .collect();
        assert!(
            summary.iter().any(|l| l.contains("[Rec] ran throughout")
                && l.contains("Raw recording:")
                && l.contains("it was not recording at the stop")),
            "{summary:?}"
        );
        assert_eq!(
            end.code,
            ExitCode::from(exit_status(false, true)),
            "degraded"
        );
    }

    /// A `tracing` writer into a shared buffer, standing in for the event log.
    #[derive(Clone, Default)]
    struct LogLines(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogLines {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_log_says_which_request_stopped_the_run() {
        // The console says why a run stopped, but Windows closes the console
        // as a sign-out begins, so only the event log can keep the reason. A
        // 2026-12-17 sign-out check could not tell a console close from a
        // logoff for want of it. This checks the line reaches `tracing`, which
        // feeds the event log; it does not check the event log's file.
        let lines = LogLines::default();
        let writer = lines.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _log = tracing::subscriber::set_default(subscriber);

        let mut path = std::env::temp_dir();
        path.push(format!("listener-cli-{}.toml", uuid::Uuid::new_v4()));
        let mut profile = Profile::new("stop reason");
        let channel = free_udp_channel("Quiet");
        profile.channels = vec![channel];
        profile.save(&path).unwrap();

        let (stop, mut stops) = no_stops();
        stop.send("console close".to_owned()).unwrap();
        let cli = Cli {
            profile: Some(path.clone()),
            ..base_cli()
        };
        let _ = run_cli(
            cli,
            EventLogStatus::absent(),
            &Console::discard(),
            &mut stops,
        )
        .await
        .unwrap();
        let _ = std::fs::remove_file(&path);

        let logged = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains("Stopping the run: console close"),
            "{logged}"
        );
    }

    #[test]
    fn a_profile_default_reaches_the_channels_that_leave_it_unset() {
        let mut path = std::env::temp_dir();
        path.push(format!("listener-cli-{}.toml", uuid::Uuid::new_v4()));

        let mut profile = Profile::new("defaults");
        let mut inherits = free_udp_channel("Inherits");
        inherits.retention = crate::config::RetentionConfig::default();
        let mut own = free_udp_channel("Own");
        own.retention = crate::config::RetentionConfig::with_byte_limit(1_000);
        profile.channels = vec![inherits, own];
        profile.defaults.retention = Some(crate::config::RetentionConfig::with_byte_limit(4_096));
        profile.save(&path).unwrap();

        let cli = Cli {
            profile: Some(path.clone()),
            ..base_cli()
        };
        let (configs, _) = build_channel_configs(&cli, &Console::discard()).unwrap();
        assert_eq!(configs[0].get().retention.byte_limit, Some(4_096));
        assert_eq!(configs[1].get().retention.byte_limit, Some(1_000));

        let _ = std::fs::remove_file(&path);
    }
}
