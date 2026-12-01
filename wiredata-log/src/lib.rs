//! One bounded log-file worker, shared by talker and listener (talker ADR-061).
//!
//! Formatting happens on the thread that emits an event; opening, writing,
//! flushing, rotating and closing the file happen only on a dedicated worker
//! behind a bounded, non-blocking handoff. When that handoff is full the event is
//! dropped and counted, and the worker writes a gap line once the records queued
//! ahead of the loss are written, with the time of the first loss it covers. A failed open or write is published as a
//! state the application shows; it never stops the application.
//!
//! The crate owns only that mechanism, plus rotation. It never deletes a log
//! file (talker ADR-069). What is logged, its level and format, the folder and
//! file prefix, and how any of it is presented stay in the applications.
// Tests start and join threads freely; the rule is for shipped code (clippy.toml).
#![cfg_attr(test, allow(clippy::disallowed_methods))]

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
    thread::JoinHandle,
    time::{Duration, SystemTime},
};

use anyhow::Context;
use tracing_subscriber::fmt::MakeWriter;

const FILE_EVENT_QUEUE_CAP: usize = 4_096;

type FileWriter = Box<dyn Write + Send>;
type OpenFileFn = Box<dyn Fn(&LogFileConfig) -> anyhow::Result<FileWriter> + Send>;
type Notify = Arc<dyn Fn() + Send + Sync>;

/// Where a log file goes and how it rotates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogFileConfig {
    pub directory: PathBuf,
    /// File name prefix; rotated files are named `<prefix>.<date>`.
    pub prefix: String,
    pub rotation: Rotation,
}

impl LogFileConfig {
    /// Daily rotation.
    pub fn new(directory: impl Into<PathBuf>, prefix: impl Into<String>) -> Self {
        Self {
            directory: directory.into(),
            prefix: prefix.into(),
            rotation: Rotation::Daily,
        }
    }
}

/// When a log file is closed and the next one opened. Every boundary is local
/// time, and so is every file name, as talker ADR-067 has it: hourly and daily
/// rotation rolled at UTC boundaries and named files by the UTC date, so at
/// UTC-5 a file dated the 29th began at 19:00 on the 28th (SH-4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rotation {
    /// One file, `<prefix>`.
    Never,
    /// At each local hour: `<prefix>.<YYYY-MM-DD-HH>`.
    Hourly,
    /// At each local midnight, so a file holds the operator's calendar day:
    /// `<prefix>.<YYYY-MM-DD>`.
    #[default]
    Daily,
}

/// Open a rotating log file.
pub fn open_rolling_file(config: &LogFileConfig) -> anyhow::Result<RollingLogFile> {
    LocalRollingFile::open(
        &config.directory,
        &config.prefix,
        config.rotation,
        &jiff::ZonedDateTime::now(),
    )
    .map(|file| RollingLogFile { file })
    .with_context(|| {
        format!(
            "opening file log {:?} in {:?}",
            config.prefix, config.directory
        )
    })
}

/// A rotating log file.
pub struct RollingLogFile {
    file: LocalRollingFile,
}

impl Write for RollingLogFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// A log file named for its local period that moves to the next period's
/// file at the local boundary. Appends when the period's file already
/// exists, so a restart continues the same period's log.
struct LocalRollingFile {
    directory: PathBuf,
    prefix: String,
    rotation: Rotation,
    file: std::fs::File,
    /// When the next period's file takes over; `None` for [`Rotation::Never`].
    rollover_at: Option<jiff::Timestamp>,
}

impl LocalRollingFile {
    fn open(
        directory: &Path,
        prefix: &str,
        rotation: Rotation,
        now: &jiff::ZonedDateTime,
    ) -> io::Result<Self> {
        std::fs::create_dir_all(directory)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(directory.join(local_file_name(prefix, rotation, now)))?;
        Ok(Self {
            directory: directory.to_path_buf(),
            prefix: prefix.to_owned(),
            rotation,
            file,
            rollover_at: next_local_boundary(rotation, now).map(|next| next.timestamp()),
        })
    }
}

impl Write for LocalRollingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self
            .rollover_at
            .is_some_and(|at| jiff::Timestamp::now() >= at)
        {
            let next = Self::open(
                &self.directory,
                &self.prefix,
                self.rotation,
                &jiff::ZonedDateTime::now(),
            )?;
            self.file.flush()?;
            *self = next;
        }
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// The file name for the local period holding `now`.
fn local_file_name(prefix: &str, rotation: Rotation, now: &jiff::ZonedDateTime) -> String {
    match rotation {
        Rotation::Never => prefix.to_owned(),
        Rotation::Hourly => format!(
            "{}-{:02}",
            local_day_file_name(prefix, now.date()),
            now.hour()
        ),
        Rotation::Daily => local_day_file_name(prefix, now.date()),
    }
}

fn local_day_file_name(prefix: &str, day: jiff::civil::Date) -> String {
    format!(
        "{prefix}.{:04}-{:02}-{:02}",
        day.year(),
        day.month(),
        day.day()
    )
}

/// The start of the local period after the one holding `now`; `None` when the
/// file never rotates.
fn next_local_boundary(
    rotation: Rotation,
    now: &jiff::ZonedDateTime,
) -> Option<jiff::ZonedDateTime> {
    match rotation {
        Rotation::Never => None,
        Rotation::Hourly => Some(next_local_hour(now)),
        Rotation::Daily => Some(next_local_midnight(now)),
    }
}

/// The first instant of the local hour after `now`. Local hours start where
/// the local minute is 0, so the next one is the rest of this hour away in
/// absolute time, whatever the zone's offset; across a daylight-saving change
/// the hour that is skipped or repeated is still an hour of the clock.
fn next_local_hour(now: &jiff::ZonedDateTime) -> jiff::ZonedDateTime {
    let into_hour =
        jiff::SignedDuration::from_secs(i64::from(now.minute()) * 60 + i64::from(now.second()))
            + jiff::SignedDuration::from_nanos(i64::from(now.subsec_nanosecond()));
    now.checked_add(jiff::SignedDuration::from_hours(1) - into_hour)
        .unwrap_or_else(|_| now.clone())
}

/// The first instant of the local day after `now`, in `now`'s zone. Where a
/// time-zone change skips local midnight, the day starts at the first local
/// time that exists, and where midnight comes twice, at the first. Failing
/// that, an hour from now, so rotation is late rather than never.
fn next_local_midnight(now: &jiff::ZonedDateTime) -> jiff::ZonedDateTime {
    now.date()
        .tomorrow()
        .and_then(|day| day.to_zoned_datetime(now.time_zone().clone()))
        .or_else(|_| now.checked_add(jiff::SignedDuration::from_hours(1)))
        .unwrap_or_else(|_| now.clone())
}

/// Runtime state of an optional file destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileLogState {
    Disabled,
    Enabling,
    Enabled { directory: PathBuf, prefix: String },
    Disabling,
    Failed(String),
}

/// Cloneable, non-blocking control for an optional file destination.
///
/// Requests cross a channel to the file worker. Opening, writing, flushing, and
/// closing the file therefore never happen on a UI or application thread.
#[derive(Clone)]
pub struct FileLogToggle {
    commands: crossbeam_channel::Sender<FileCommand>,
    state: Arc<Mutex<FileLogState>>,
    accepting: Arc<AtomicBool>,
    dropped_events: Arc<AtomicU64>,
    notify: Arc<Mutex<Option<Notify>>>,
}

impl FileLogToggle {
    pub fn state(&self) -> FileLogState {
        lock_state(&self.state).clone()
    }

    pub fn dropped_events(&self) -> u64 {
        self.dropped_events.load(Ordering::Relaxed)
    }

    pub fn set_notify(&self, notify: Notify) {
        *lock_notify(&self.notify) = Some(notify);
    }

    pub fn enable(&self, config: impl Into<LogFileConfig>) -> anyhow::Result<()> {
        let config = config.into();
        // Do not enqueue events until the worker has proved it can open the
        // destination. Events emitted while the file is opening still reach
        // the pane and any other installed sink.
        self.accepting.store(false, Ordering::Release);
        publish_state(&self.state, &self.notify, FileLogState::Enabling);
        if self.commands.send(FileCommand::Enable(config)).is_err() {
            let error = "file-log worker is not running".to_owned();
            publish_state(
                &self.state,
                &self.notify,
                FileLogState::Failed(error.clone()),
            );
            anyhow::bail!(error);
        }
        Ok(())
    }

    pub fn disable(&self) -> anyhow::Result<()> {
        // Stop accepting at the request boundary; the worker owns the actual
        // flush and close.
        self.accepting.store(false, Ordering::Release);
        publish_state(&self.state, &self.notify, FileLogState::Disabling);
        if self.commands.send(FileCommand::Disable).is_err() {
            let error = "file-log worker is not running".to_owned();
            publish_state(
                &self.state,
                &self.notify,
                FileLogState::Failed(error.clone()),
            );
            anyhow::bail!(error);
        }
        Ok(())
    }
}

/// The three handles of a running file-log worker.
pub struct FileSink {
    /// The `tracing` writer: formats on the emitting thread and hands off
    /// without blocking.
    pub writer: FileMakeWriter,
    /// Turns the file on and off, and reports its state and loss count.
    pub toggle: FileLogToggle,
    /// Drains, flushes and stops the worker when dropped.
    pub guard: FileSinkGuard,
}

/// Start a file-log worker, with no file open yet.
///
/// `label` names the application in the worker thread's name and in gap lines,
/// such as "--- Talker file log gap: 3 earlier log entries were not saved; the
/// first was lost at 2026-11-30T17:22:03.512-05:00. ---".
pub fn spawn(label: &'static str) -> anyhow::Result<FileSink> {
    spawn_with(
        label,
        Box::new(|config| Ok(Box::new(open_rolling_file(config)?) as FileWriter)),
    )
}

fn spawn_with(label: &'static str, open: OpenFileFn) -> anyhow::Result<FileSink> {
    spawn_with_capacity(label, open, FILE_EVENT_QUEUE_CAP)
}

fn spawn_with_capacity(
    label: &'static str,
    open: OpenFileFn,
    event_queue_cap: usize,
) -> anyhow::Result<FileSink> {
    let (event_tx, event_rx) = crossbeam_channel::bounded(event_queue_cap);
    let (command_tx, command_rx) = crossbeam_channel::unbounded();
    let state = Arc::new(Mutex::new(FileLogState::Disabled));
    let accepting = Arc::new(AtomicBool::new(false));
    let generation = Arc::new(AtomicU64::new(0));
    let generation_drops = Arc::new(RwLock::new(Arc::new(GenerationDrops::new(0))));
    let dropped_events = Arc::new(AtomicU64::new(0));
    let notify = Arc::new(Mutex::new(None));
    let worker_state = Arc::clone(&state);
    let worker_accepting = Arc::clone(&accepting);
    let worker_generations = WorkerGenerations {
        current: Arc::clone(&generation),
        drops: Arc::clone(&generation_drops),
    };
    let worker_notify = Arc::clone(&notify);
    let (done_tx, done_rx) = crossbeam_channel::bounded(1);
    let thread = std::thread::Builder::new()
        .name(format!("{}-file-log", label.to_ascii_lowercase()))
        .spawn(move || {
            let result = run_worker(
                event_rx,
                command_rx,
                worker_state,
                worker_accepting,
                worker_generations,
                worker_notify,
                Opener { label, open },
            );
            let _ = done_tx.send(result);
        })
        .context("starting file-log worker")?;

    Ok(FileSink {
        writer: FileMakeWriter {
            events: event_tx,
            accepting: Arc::clone(&accepting),
            generation: Arc::clone(&generation),
            generation_drops,
            dropped_events: Arc::clone(&dropped_events),
            commands: command_tx.clone(),
        },
        toggle: FileLogToggle {
            commands: command_tx.clone(),
            state,
            accepting,
            dropped_events,
            notify,
        },
        guard: FileSinkGuard {
            commands: command_tx,
            thread: Some(thread),
            done: done_rx,
        },
    })
}

enum FileCommand {
    Enable(LogFileConfig),
    Disable,
    CheckGap(Arc<GenerationDrops>),
    Shutdown,
}

struct WorkerGenerations {
    current: Arc<AtomicU64>,
    drops: Arc<RwLock<Arc<GenerationDrops>>>,
}

/// How the worker opens a destination, and the application label its gap lines
/// carry.
struct Opener {
    label: &'static str,
    open: OpenFileFn,
}

fn run_worker(
    events: crossbeam_channel::Receiver<FileEvent>,
    commands: crossbeam_channel::Receiver<FileCommand>,
    state: Arc<Mutex<FileLogState>>,
    accepting: Arc<AtomicBool>,
    generations: WorkerGenerations,
    notify: Arc<Mutex<Option<Notify>>>,
    opener: Opener,
) -> Option<String> {
    let mut file: Option<ActiveFile> = None;
    loop {
        crossbeam_channel::select_biased! {
            recv(commands) -> command => match command {
                Ok(FileCommand::Enable(config)) => {
                    accepting.store(false, Ordering::Release);
                    if let Err(error) = finish_file(&events, &mut file) {
                        publish_state(
                            &state,
                            &notify,
                            FileLogState::Failed(format!(
                                "finishing the previous file log: {error}"
                            )),
                        );
                        continue;
                    }
                    match (opener.open)(&config) {
                        Ok(opened) => {
                            // The worker owns generation allocation as well as
                            // file replacement. Concurrent control clones cannot
                            // reorder a caller-side id and its command.
                            let generation =
                                generations.current.fetch_add(1, Ordering::AcqRel) + 1;
                            let drops = Arc::new(GenerationDrops::new(generation));
                            *write_generation_drops(&generations.drops) = Arc::clone(&drops);
                            file = Some(ActiveFile {
                                label: opener.label,
                                generation,
                                writer: opened,
                                marker_baseline: 0,
                                marker_wait: None,
                                drops,
                            });
                            accepting.store(true, Ordering::Release);
                            publish_state(
                                &state,
                                &notify,
                                FileLogState::Enabled {
                                    directory: config.directory,
                                    prefix: config.prefix,
                                },
                            );
                        }
                        Err(error) => {
                            publish_state(
                                &state,
                                &notify,
                                FileLogState::Failed(format!("{error:#}")),
                            );
                        }
                    }
                }
                Ok(FileCommand::Disable) => {
                    accepting.store(false, Ordering::Release);
                    let result = finish_file(&events, &mut file);
                    publish_state(
                        &state,
                        &notify,
                        match result {
                            Ok(()) => FileLogState::Disabled,
                            Err(error) => FileLogState::Failed(format!(
                                "finishing the file log while disabling it: {error}"
                            )),
                        },
                    );
                }
                Ok(FileCommand::CheckGap(drops)) => {
                    let result = file.as_mut().map_or(Ok(()), |active| {
                        if Arc::ptr_eq(&active.drops, &drops) {
                            write_ready_gap_markers(&events, active)
                        } else {
                            Ok(())
                        }
                    });
                    if file
                        .as_ref()
                        .is_none_or(|active| !Arc::ptr_eq(&active.drops, &drops))
                    {
                        // A stale notification can outlive its file generation.
                        // Close it so no late producer can leave bookkeeping
                        // pending on a tracker the worker no longer owns.
                        drops.close();
                    }
                    if let Err(error) = result {
                        accepting.store(false, Ordering::Release);
                        close_active_file(&mut file);
                        file = None;
                        publish_state(
                            &state,
                            &notify,
                            FileLogState::Failed(format!("writing the file log: {error}")),
                        );
                    }
                }
                Ok(FileCommand::Shutdown) | Err(_) => {
                    accepting.store(false, Ordering::Release);
                    return finish_file(&events, &mut file)
                        .err()
                        .map(|error| error.to_string());
                }
            },
            recv(events) -> event => match event {
                Ok(event) => {
                    let Some(active) = file.as_mut() else {
                        continue;
                    };
                    let result: io::Result<()> = (|| {
                        if event.generation == active.generation {
                            active.writer.write_all(&event.bytes)?;
                        }
                        note_record_taken(active);
                        write_ready_gap_markers(&events, active)?;
                        Ok(())
                    })();
                    if let Err(error) = result {
                        accepting.store(false, Ordering::Release);
                        close_active_file(&mut file);
                        file = None;
                        publish_state(
                            &state,
                            &notify,
                            FileLogState::Failed(format!("writing the file log: {error}")),
                        );
                    }
                }
                Err(_) => return None,
            }
        }
    }
}

struct ActiveFile {
    label: &'static str,
    generation: u64,
    writer: FileWriter,
    drops: Arc<GenerationDrops>,
    marker_baseline: u64,
    /// The claimed marker target, and how many queued records are still to
    /// be written before it. They were queued when the loss was claimed, so
    /// they were accepted before it, and the line follows them. Waiting for
    /// an empty queue instead held the line until a flood ended, possibly
    /// hours later (SH-7).
    marker_wait: Option<(u64, usize)>,
}

struct GenerationDrops {
    generation: u64,
    /// Queue-full producers touch this mutex only on the loss path. The worker
    /// holds it for bookkeeping only, never while draining the queue or writing
    /// the file, so a saturated producer cannot wait for disk I/O.
    state: Mutex<GenerationDropState>,
}

struct GenerationDropState {
    total: u64,
    /// Losses coalesce here until the worker claims their cumulative boundary.
    pending_target: Option<u64>,
    /// Fixed cumulative boundary claimed before the worker checks queue
    /// emptiness. Later losses go to `pending_target`, so their marker cannot
    /// move ahead of the records that were queued before them.
    claimed_target: Option<u64>,
    /// When the first loss of the pending batch, and of the claimed one,
    /// happened: the gap line says it, so a reader can place the loss
    /// (talker ADR-067).
    pending_since: Option<SystemTime>,
    claimed_since: Option<SystemTime>,
    closed: bool,
}

impl GenerationDrops {
    fn new(generation: u64) -> Self {
        Self {
            generation,
            state: Mutex::new(GenerationDropState {
                total: 0,
                pending_target: None,
                claimed_target: None,
                pending_since: None,
                claimed_since: None,
                closed: false,
            }),
        }
    }

    #[cfg(test)]
    fn dropped(&self) -> u64 {
        lock_generation_drop_state(&self.state).total
    }

    /// The claimed marker target and when its first loss happened.
    fn claim_marker_target(&self) -> Option<(u64, Option<SystemTime>)> {
        let mut state = lock_generation_drop_state(&self.state);
        if state.claimed_target.is_none() {
            state.claimed_target = state.pending_target.take();
            state.claimed_since = state.pending_since.take();
        }
        state
            .claimed_target
            .map(|target| (target, state.claimed_since))
    }

    /// Close this generation and return the complete, now-stable drop count,
    /// and when the earliest loss not yet marked happened.
    fn close(&self) -> (u64, Option<SystemTime>) {
        let mut state = lock_generation_drop_state(&self.state);
        state.closed = true;
        state.pending_target = None;
        state.claimed_target = None;
        let since = state.claimed_since.take().or(state.pending_since.take());
        (state.total, since)
    }

    /// Release one fixed marker batch and report whether loss arrived while it
    /// was being written.
    fn marker_written(&self, target: u64) -> bool {
        let mut state = lock_generation_drop_state(&self.state);
        debug_assert_eq!(state.claimed_target, Some(target));
        state.claimed_target = None;
        state.claimed_since = None;
        !state.closed && state.pending_target.is_some()
    }
}

struct FileEvent {
    generation: u64,
    bytes: Vec<u8>,
}

/// Write the current session's records already queued at the stop/replacement
/// boundary, then flush and close its destination. Generation tags quarantine
/// any late prior-session record so it cannot enter a later file.
fn finish_file(
    events: &crossbeam_channel::Receiver<FileEvent>,
    file: &mut Option<ActiveFile>,
) -> io::Result<()> {
    let result = match file.as_mut() {
        Some(active) => (|| {
            let (final_drop_target, since) = active.drops.close();
            for event in events.try_iter() {
                if event.generation == active.generation {
                    active.writer.write_all(&event.bytes)?;
                }
            }
            write_gap_marker(active, final_drop_target, since)?;
            active.writer.flush()
        })(),
        None => {
            events.try_iter().for_each(drop);
            Ok(())
        }
    };
    *file = None;
    result
}

/// Write every marker batch whose records ahead have been written.
///
/// When a target is first claimed, the records then queued were accepted
/// before its loss, and its marker waits for them alone, counted down as the
/// worker takes them; a later loss belongs to a later target. The marker
/// therefore never comes before a record accepted ahead of its loss, and is
/// not held up by records accepted after it (SH-7).
fn write_ready_gap_markers(
    events: &crossbeam_channel::Receiver<FileEvent>,
    active: &mut ActiveFile,
) -> io::Result<()> {
    loop {
        let Some((target, since)) = active.drops.claim_marker_target() else {
            return Ok(());
        };
        let ahead = match active.marker_wait {
            Some((waiting, ahead)) if waiting == target => ahead,
            _ => events.len(),
        };
        if ahead > 0 {
            active.marker_wait = Some((target, ahead));
            return Ok(());
        }
        active.marker_wait = None;

        write_gap_marker(active, target, since)?;
        if !active.drops.marker_written(target) {
            return Ok(());
        }
    }
}

/// One queued record was taken off the queue: one fewer ahead of a waiting
/// marker.
fn note_record_taken(active: &mut ActiveFile) {
    if let Some((_, ahead)) = active.marker_wait.as_mut() {
        *ahead = ahead.saturating_sub(1);
    }
}

fn write_gap_marker(
    active: &mut ActiveFile,
    target: u64,
    since: Option<SystemTime>,
) -> io::Result<()> {
    let delta = target.saturating_sub(active.marker_baseline);
    if delta == 0 {
        return Ok(());
    }

    let marker = gap_marker_line(active.label, delta, since);
    active.writer.write_all(marker.as_bytes())?;
    active.marker_baseline = target;
    Ok(())
}

fn close_active_file(file: &mut Option<ActiveFile>) {
    if let Some(active) = file.as_ref() {
        active.drops.close();
    }
}

fn gap_marker_line(label: &str, dropped: u64, since: Option<SystemTime>) -> String {
    let what = if dropped == 1 {
        "1 earlier log entry was not saved".to_owned()
    } else {
        format!("{dropped} earlier log entries were not saved")
    };
    let when = since
        .map(|at| format!("; the first was lost at {}", local_iso(at)))
        .unwrap_or_default();
    format!("--- {label} file log gap: {what}{when}. ---\n")
}

/// `at` as ISO 8601 local time with milliseconds and the zone's offset, as
/// both applications stamp their log lines (talker ADR-067), such as
/// `2026-11-30T17:22:03.512-05:00`.
fn local_iso(at: SystemTime) -> String {
    let Ok(at) = jiff::Timestamp::try_from(at) else {
        return "an unknown time".to_owned();
    };
    let offset = jiff::tz::TimeZone::system().to_offset(at);
    let t = offset.to_datetime(at);
    let minutes = offset.seconds().unsigned_abs() / 60;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}{}{:02}:{:02}",
        t.year(),
        t.month(),
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        t.subsec_nanosecond() / 1_000_000,
        if offset.seconds() < 0 { '-' } else { '+' },
        minutes / 60,
        minutes % 60
    )
}

fn lock_state(state: &Mutex<FileLogState>) -> std::sync::MutexGuard<'_, FileLogState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_notify(notify: &Mutex<Option<Notify>>) -> std::sync::MutexGuard<'_, Option<Notify>> {
    notify
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_generation_drop_state(
    state: &Mutex<GenerationDropState>,
) -> std::sync::MutexGuard<'_, GenerationDropState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn read_generation_drops(
    drops: &RwLock<Arc<GenerationDrops>>,
) -> std::sync::RwLockReadGuard<'_, Arc<GenerationDrops>> {
    drops
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_generation_drops(
    drops: &RwLock<Arc<GenerationDrops>>,
) -> std::sync::RwLockWriteGuard<'_, Arc<GenerationDrops>> {
    drops
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn publish_state(state: &Mutex<FileLogState>, notify: &Mutex<Option<Notify>>, next: FileLogState) {
    *lock_state(state) = next;
    let callback = lock_notify(notify).clone();
    if let Some(callback) = callback {
        callback();
    }
}

#[derive(Clone)]
pub struct FileMakeWriter {
    events: crossbeam_channel::Sender<FileEvent>,
    accepting: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    generation_drops: Arc<RwLock<Arc<GenerationDrops>>>,
    dropped_events: Arc<AtomicU64>,
    commands: crossbeam_channel::Sender<FileCommand>,
}

impl<'a> MakeWriter<'a> for FileMakeWriter {
    type Writer = FileEventWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        let accepting = self.accepting.load(Ordering::Acquire);
        let generation = if accepting {
            self.generation.load(Ordering::Acquire)
        } else {
            0
        };
        FileEventWriter {
            events: &self.events,
            bytes: Vec::new(),
            accepted_at_start: accepting,
            accepting: &self.accepting,
            generation,
            current_generation: &self.generation,
            generation_drops: &self.generation_drops,
            dropped_events: &self.dropped_events,
            commands: &self.commands,
        }
    }
}

pub struct FileEventWriter<'a> {
    events: &'a crossbeam_channel::Sender<FileEvent>,
    bytes: Vec<u8>,
    accepted_at_start: bool,
    accepting: &'a AtomicBool,
    generation: u64,
    current_generation: &'a AtomicU64,
    generation_drops: &'a RwLock<Arc<GenerationDrops>>,
    dropped_events: &'a AtomicU64,
    commands: &'a crossbeam_channel::Sender<FileCommand>,
}

impl Write for FileEventWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.accepted_at_start {
            self.bytes.extend_from_slice(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for FileEventWriter<'_> {
    fn drop(&mut self) {
        if !self.accepted_at_start
            || !self.accepting.load(Ordering::Acquire)
            || self.bytes.is_empty()
            || self.current_generation.load(Ordering::Acquire) != self.generation
        {
            return;
        }
        match self.events.try_send(FileEvent {
            generation: self.generation,
            bytes: std::mem::take(&mut self.bytes),
        }) {
            Ok(()) | Err(crossbeam_channel::TrySendError::Disconnected(_)) => {}
            Err(crossbeam_channel::TrySendError::Full(_)) => {
                record_current_generation_full_queue_drop(
                    self.accepting,
                    self.current_generation,
                    self.generation,
                    self.generation_drops,
                    self.dropped_events,
                    self.commands,
                );
            }
        }
    }
}

fn record_current_generation_full_queue_drop(
    accepting: &AtomicBool,
    current_generation: &AtomicU64,
    writer_generation: u64,
    current_drops: &RwLock<Arc<GenerationDrops>>,
    dropped_events: &AtomicU64,
    commands: &crossbeam_channel::Sender<FileCommand>,
) {
    // Tracker lookup and cloning belong only to the already-Full path. Normal
    // accepted events neither wait for a generation replacement nor retain
    // loss-only command/tracker handles while they are being formatted.
    let generation_drops = Arc::clone(&read_generation_drops(current_drops));
    record_full_queue_drop(
        accepting,
        current_generation,
        writer_generation,
        &generation_drops,
        dropped_events,
        commands,
    );
}

fn record_full_queue_drop(
    accepting: &AtomicBool,
    current_generation: &AtomicU64,
    writer_generation: u64,
    generation_drops: &Arc<GenerationDrops>,
    dropped_events: &AtomicU64,
    commands: &crossbeam_channel::Sender<FileCommand>,
) {
    // The queue is already full before this lock is reached. Serialize this
    // rare loss path with generation close so the worker's final snapshot
    // either includes the loss or definitively rejects it. The worker never
    // holds this mutex during file I/O.
    let should_notify = {
        let mut state = lock_generation_drop_state(&generation_drops.state);
        if state.closed
            || generation_drops.generation != writer_generation
            || !accepting.load(Ordering::Acquire)
            || current_generation.load(Ordering::Acquire) != writer_generation
            || state.total == u64::MAX
        {
            return;
        }

        state.total += 1;
        dropped_events.fetch_add(1, Ordering::Relaxed);
        let should_notify = state.pending_target.is_none() && state.claimed_target.is_none();
        if state.pending_target.is_none() {
            state.pending_since = Some(SystemTime::now());
        }
        state.pending_target = Some(state.total);
        should_notify
    };

    if should_notify {
        let _ = commands.try_send(FileCommand::CheckGap(Arc::clone(generation_drops)));
    }
}

/// How long dropping a [`FileSinkGuard`] that was never shut down explicitly
/// waits for the worker before giving up on it.
pub const DROP_SHUTDOWN_LIMIT: Duration = Duration::from_millis(500);

/// How a bounded [`FileSinkGuard::shutdown`] ended.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use = "an unfinished or failed file-log shutdown should be reported"]
pub enum ShutdownOutcome {
    /// The worker drained its queue, flushed and closed the file.
    Clean,
    /// The worker stopped, but writing the last records or flushing the file
    /// failed. Carries the error text.
    FinalWriteFailed(String),
    /// The worker had not finished when the limit passed, for example because
    /// the drive or share it writes to stopped answering. Its thread is left
    /// running, since an operating-system write cannot be cancelled; records
    /// still queued may not reach the file.
    TimedOut,
    /// The worker thread panicked.
    WorkerPanicked,
}

/// Stops the file-log worker. See [`FileSinkGuard::shutdown`].
///
/// Dropping a guard that was not shut down explicitly stops the worker too, but
/// waits at most [`DROP_SHUTDOWN_LIMIT`] and discards the outcome.
pub struct FileSinkGuard {
    commands: crossbeam_channel::Sender<FileCommand>,
    thread: Option<JoinHandle<()>>,
    /// The worker's final result, sent as the last thing it does.
    done: crossbeam_channel::Receiver<Option<String>>,
}

impl FileSinkGuard {
    /// Ask the worker to drain, flush and close its file, and wait at most
    /// `limit` for it to finish.
    ///
    /// On a timeout the thread is detached rather than joined, so the caller
    /// stops waiting even though the worker may stay blocked in the operating
    /// system.
    pub fn shutdown(mut self, limit: Duration) -> ShutdownOutcome {
        self.stop(limit)
    }

    fn stop(&mut self, limit: Duration) -> ShutdownOutcome {
        let Some(thread) = self.thread.take() else {
            return ShutdownOutcome::Clean;
        };
        // The command queue is unbounded, so this never blocks. It fails only
        // when the worker has already exited, which `done` then reports.
        let _ = self.commands.send(FileCommand::Shutdown);
        match self.done.recv_timeout(limit) {
            Ok(result) => {
                // The result is the worker's last act, so this join is immediate.
                #[expect(
                    clippy::disallowed_methods,
                    reason = "a panic is the WorkerPanicked outcome"
                )]
                let joined = thread.join();
                match joined {
                    Ok(()) => {
                        result.map_or(ShutdownOutcome::Clean, ShutdownOutcome::FinalWriteFailed)
                    }
                    Err(_) => ShutdownOutcome::WorkerPanicked,
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                drop(thread);
                ShutdownOutcome::TimedOut
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "a panic is the WorkerPanicked outcome"
                )]
                let joined = thread.join();
                match joined {
                    Ok(()) => ShutdownOutcome::Clean,
                    Err(_) => ShutdownOutcome::WorkerPanicked,
                }
            }
        }
    }
}

impl Drop for FileSinkGuard {
    fn drop(&mut self) {
        let _ = self.stop(DROP_SHUTDOWN_LIMIT);
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use tracing_subscriber::{filter::LevelFilter, layer::SubscriberExt as _, reload, Layer as _};

    /// The label the tests' gap lines carry.
    const LABEL: &str = "Talker";

    fn spawn_with(open: OpenFileFn) -> anyhow::Result<FileSink> {
        super::spawn_with(LABEL, open)
    }

    fn spawn_with_capacity(open: OpenFileFn, cap: usize) -> anyhow::Result<FileSink> {
        super::spawn_with_capacity(LABEL, open, cap)
    }

    /// A gap line as the tests compare it: without its time, which
    /// [`untimed`] takes out of what was written.
    fn gap_marker_line(dropped: u64) -> String {
        super::gap_marker_line(LABEL, dropped, None)
    }

    /// What `written` holds, with each gap line's time taken out.
    fn untimed(written: &Mutex<Vec<u8>>) -> String {
        let mut text = String::from_utf8_lossy(&written.lock().unwrap()).into_owned();
        while let Some(start) = text.find("; the first was lost at ") {
            let end = text[start..]
                .find(". ---")
                .map_or(text.len(), |end| start + end);
            text.replace_range(start..end, "");
        }
        text
    }

    fn config() -> LogFileConfig {
        LogFileConfig::new("unused-by-the-in-memory-writer", "talker.log")
    }

    // ── old-file deletion ─────────────────────────────────────────────────────

    /// A fresh, empty folder under the system temp directory.
    fn temp_folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wiredata_log_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_local_day_file_is_named_for_the_local_date_and_rolls_at_local_midnight() {
        let day = jiff::civil::date(2026, 9, 30);
        assert_eq!(
            local_day_file_name("listener.log", day),
            "listener.log.2026-09-30"
        );
        assert_eq!(
            local_day_file_name("app.log", jiff::civil::date(2026, 1, 2)),
            "app.log.2026-01-02"
        );

        let zone = jiff::tz::TimeZone::get("America/New_York").unwrap();
        let late = day.at(23, 59, 0, 0).to_zoned_datetime(zone).unwrap();
        let next = next_local_midnight(&late);
        assert_eq!(
            next.to_string(),
            "2026-10-01T00:00:00-04:00[America/New_York]"
        );
    }

    /// Where a daylight-saving change skips local midnight, the next day
    /// starts at the first local time that exists. Sao Paulo moved its clocks
    /// from 00:00 to 01:00 on 2018-11-04.
    #[test]
    fn a_skipped_midnight_starts_the_day_at_the_first_local_time() {
        let zone = jiff::tz::TimeZone::get("America/Sao_Paulo").unwrap();
        let late = jiff::civil::date(2018, 11, 3)
            .at(23, 59, 0, 0)
            .to_zoned_datetime(zone)
            .unwrap();
        let next = next_local_midnight(&late);
        assert_eq!(
            next.to_string(),
            "2018-11-04T01:00:00-02:00[America/Sao_Paulo]"
        );
    }

    /// SH-4: hourly files are named for the local hour and roll at the next
    /// local hour; a file that never rotates is the prefix alone.
    #[test]
    fn an_hourly_file_is_named_for_the_local_hour_and_rolls_at_the_next() {
        let zone = jiff::tz::TimeZone::get("America/New_York").unwrap();
        let now = jiff::civil::date(2026, 11, 30)
            .at(17, 22, 3, 512_000_000)
            .to_zoned_datetime(zone)
            .unwrap();
        assert_eq!(
            local_file_name("talker.log", Rotation::Hourly, &now),
            "talker.log.2026-11-30-17"
        );
        assert_eq!(
            local_file_name("talker.log", Rotation::Daily, &now),
            "talker.log.2026-11-30"
        );
        assert_eq!(
            local_file_name("talker.log", Rotation::Never, &now),
            "talker.log"
        );
        assert_eq!(
            next_local_boundary(Rotation::Hourly, &now)
                .unwrap()
                .to_string(),
            "2026-11-30T18:00:00-05:00[America/New_York]"
        );
        assert_eq!(next_local_boundary(Rotation::Never, &now), None);

        // A zone half an hour off UTC still rolls on its own hour.
        let india = jiff::tz::TimeZone::get("Asia/Kolkata").unwrap();
        let there = jiff::civil::date(2026, 11, 30)
            .at(9, 45, 0, 0)
            .to_zoned_datetime(india)
            .unwrap();
        assert_eq!(
            next_local_hour(&there).to_string(),
            "2026-11-30T10:00:00+05:30[Asia/Kolkata]"
        );
    }

    #[test]
    fn a_restart_on_the_same_local_day_appends_to_that_day_s_file() {
        let dir = temp_folder("local_daily");
        let config = LogFileConfig {
            rotation: Rotation::Daily,
            ..LogFileConfig::new(&dir, "app.log")
        };
        for line in [b"first run\n".as_slice(), b"second run\n"] {
            let mut file = open_rolling_file(&config).unwrap();
            file.write_all(line).unwrap();
            file.flush().unwrap();
        }
        let today = local_day_file_name("app.log", jiff::ZonedDateTime::now().date());
        let text = std::fs::read_to_string(dir.join(today)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(text, "first run\nsecond run\n");
    }

    fn wait_for_state(
        toggle: &FileLogToggle,
        wanted: impl Fn(&FileLogState) -> bool,
    ) -> FileLogState {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let state = toggle.state();
            if wanted(&state) {
                return state;
            }
            assert!(
                Instant::now() < deadline,
                "file-log state stayed at {state:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn emit(writer: &FileMakeWriter, bytes: &[u8]) {
        let mut event = writer.make_writer();
        event.write_all(bytes).unwrap();
    }

    fn wait_for_text(written: &Mutex<Vec<u8>>, wanted: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let text = untimed(written);
            if text.contains(wanted) {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "file worker did not write {wanted:?}: {text}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn toggle_opens_writes_and_closes_only_on_the_worker() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let opened_on = Arc::new(Mutex::new(None));
        let writes_on = Arc::new(Mutex::new(Vec::new()));
        let flushes_on = Arc::new(Mutex::new(Vec::new()));
        let dropped_on = Arc::new(Mutex::new(None));
        let worker_written = Arc::clone(&written);
        let worker_opened_on = Arc::clone(&opened_on);
        let worker_writes_on = Arc::clone(&writes_on);
        let worker_flushes_on = Arc::clone(&flushes_on);
        let worker_dropped_on = Arc::clone(&dropped_on);
        let sink = spawn_with(Box::new(move |_| {
            *worker_opened_on.lock().unwrap() = Some(std::thread::current().id());
            Ok(Box::new(ObservedWriter {
                bytes: Arc::clone(&worker_written),
                writes_on: Arc::clone(&worker_writes_on),
                flushes_on: Arc::clone(&worker_flushes_on),
                dropped_on: Arc::clone(&worker_dropped_on),
            }))
        }))
        .unwrap();

        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });
        assert_ne!(
            *opened_on.lock().unwrap(),
            Some(std::thread::current().id()),
            "opening must not run on the caller/UI thread"
        );

        {
            let mut event = sink.writer.make_writer();
            event.write_all(b"one complete event\n").unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while written.lock().unwrap().is_empty() {
            assert!(
                Instant::now() < deadline,
                "file worker did not write the event"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        sink.toggle.disable().unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Disabled)
        });
        let caller = std::thread::current().id();
        let write_threads = writes_on.lock().unwrap();
        assert!(!write_threads.is_empty(), "the worker must write the event");
        assert!(write_threads.iter().all(|thread| *thread != caller));
        let flush_threads = flushes_on.lock().unwrap();
        assert!(!flush_threads.is_empty(), "disable must flush the writer");
        assert!(flush_threads.iter().all(|thread| *thread != caller));
        assert!(
            dropped_on
                .lock()
                .unwrap()
                .is_some_and(|thread| thread != caller),
            "the worker must close the writer"
        );
        let before = written.lock().unwrap().clone();
        {
            let mut event = sink.writer.make_writer();
            event.write_all(b"hidden while disabled\n").unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(*written.lock().unwrap(), before);
    }

    #[test]
    fn failed_open_is_reported_and_keeps_the_sink_disabled() {
        let sink = spawn_with(Box::new(|_| anyhow::bail!("permission denied"))).unwrap();
        sink.toggle.enable(config()).unwrap();
        let state = wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Failed(_))
        });
        assert!(
            matches!(state, FileLogState::Failed(message) if message.contains("permission denied"))
        );
        assert!(!sink.writer.accepting.load(Ordering::Acquire));
    }

    #[test]
    fn a_failed_open_can_be_retried_without_rebuilding_the_subscriber() {
        let attempts = Arc::new(AtomicU64::new(0));
        let written = Arc::new(Mutex::new(Vec::new()));
        let worker_attempts = Arc::clone(&attempts);
        let worker_written = Arc::clone(&written);
        let sink = spawn_with(Box::new(move |_| {
            if worker_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                anyhow::bail!("device is not ready");
            }
            Ok(Box::new(SharedWriter(Arc::clone(&worker_written))))
        }))
        .unwrap();

        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Failed(_))
        });
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });
        {
            let mut event = sink.writer.make_writer();
            event.write_all(b"written after retry\n").unwrap();
        }
        sink.toggle.disable().unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Disabled)
        });

        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        let text = untimed(&written);
        assert!(text.contains("written after retry"), "{text}");
    }

    #[test]
    fn concurrent_enable_requests_leave_the_final_destination_accepting() {
        let opens = Arc::new(AtomicU64::new(0));
        let written = Arc::new(Mutex::new(Vec::new()));
        let worker_opens = Arc::clone(&opens);
        let worker_written = Arc::clone(&written);
        let sink = spawn_with(Box::new(move |_| {
            worker_opens.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(SharedWriter(Arc::clone(&worker_written))))
        }))
        .unwrap();
        let first = sink.toggle.clone();
        let second = sink.toggle.clone();
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let first_barrier = Arc::clone(&barrier);
        let first_request = std::thread::spawn(move || {
            first_barrier.wait();
            first.enable(config()).unwrap();
        });
        let second_barrier = Arc::clone(&barrier);
        let second_request = std::thread::spawn(move || {
            second_barrier.wait();
            second.enable(config()).unwrap();
        });
        barrier.wait();
        first_request.join().unwrap();
        second_request.join().unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
                && opens.load(Ordering::SeqCst) == 2
                && sink.writer.generation.load(Ordering::Acquire) == 2
                && sink.writer.accepting.load(Ordering::Acquire)
        });

        {
            let mut event = sink.writer.make_writer();
            event
                .write_all(b"accepted by the final destination\n")
                .unwrap();
        }
        sink.toggle.disable().unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Disabled)
        });

        let text = untimed(&written);
        assert!(text.contains("accepted by the final destination"), "{text}");
    }

    #[test]
    fn write_failure_disables_the_sink_and_notifies_the_gui() {
        let notifications = Arc::new(AtomicU64::new(0));
        let notified = Arc::clone(&notifications);
        let sink = spawn_with(Box::new(|_| Ok(Box::new(FailingWriter)))).unwrap();
        sink.toggle.set_notify(Arc::new(move || {
            notified.fetch_add(1, Ordering::SeqCst);
        }));
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });
        let before_failure = notifications.load(Ordering::SeqCst);

        {
            let mut event = sink.writer.make_writer();
            event.write_all(b"write will fail\n").unwrap();
        }
        let state = wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Failed(_))
        });
        assert!(matches!(state, FileLogState::Failed(message) if message.contains("disk full")));
        assert!(notifications.load(Ordering::SeqCst) > before_failure);
        assert!(!sink.writer.accepting.load(Ordering::Acquire));
    }

    #[test]
    fn enabling_again_after_a_write_failure_reopens_the_file() {
        let opens = Arc::new(AtomicU64::new(0));
        let written = Arc::new(Mutex::new(Vec::new()));
        let (worker_opens, worker_written) = (Arc::clone(&opens), Arc::clone(&written));
        let sink = spawn_with(Box::new(move |_| {
            if worker_opens.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(Box::new(FailingWriter))
            } else {
                Ok(Box::new(SharedWriter(Arc::clone(&worker_written))))
            }
        }))
        .unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });
        emit(&sink.writer, b"write will fail\n");
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Failed(_))
        });

        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });
        emit(&sink.writer, b"after the failure\n");

        wait_for_text(&written, "after the failure");
        assert_eq!(opens.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn flush_failure_is_reported_when_file_logging_stops() {
        let sink = spawn_with(Box::new(|_| Ok(Box::new(FlushFailingWriter)))).unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });

        sink.toggle.disable().unwrap();
        let state = wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Failed(_))
        });
        assert!(matches!(state, FileLogState::Failed(message) if message.contains("flush denied")));
        assert!(!sink.writer.accepting.load(Ordering::Acquire));
    }

    #[test]
    fn shared_recording_threshold_gates_the_runtime_file_sink() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let worker_written = Arc::clone(&written);
        let sink = spawn_with(Box::new(move |_| {
            Ok(Box::new(SharedWriter(Arc::clone(&worker_written))))
        }))
        .unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });

        let layers: Vec<
            Box<dyn tracing_subscriber::Layer<tracing_subscriber::Registry> + Send + Sync>,
        > = vec![tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(sink.writer.clone())
            .boxed()];
        let sinks = tracing_subscriber::registry().with(layers);
        let (filter, handle) = reload::Layer::new(LevelFilter::INFO);
        let subscriber = sinks.with(filter);
        tracing::subscriber::with_default(subscriber, || {
            tracing::trace!("trace before trace threshold");
            tracing::debug!("debug before debug threshold");
            tracing::info!("info at info threshold");

            handle.modify(|level| *level = LevelFilter::DEBUG).unwrap();
            tracing::debug!("debug at debug threshold");
            tracing::trace!("trace before trace threshold again");

            handle.modify(|level| *level = LevelFilter::TRACE).unwrap();
            tracing::trace!("trace at trace threshold");
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let text = untimed(&written);
            if text.contains("trace at trace threshold") {
                assert!(text.contains("info at info threshold"));
                assert!(text.contains("debug at debug threshold"));
                assert!(!text.contains("debug before debug threshold"));
                assert!(!text.contains("trace before trace threshold"));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "file worker did not drain: {text}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn an_ordinary_accepted_event_does_not_read_the_loss_tracker() {
        let (events, receiver) = crossbeam_channel::bounded(1);
        let generation = Arc::new(AtomicU64::new(1));
        let drops = Arc::new(GenerationDrops::new(1));
        let generation_drops = Arc::new(RwLock::new(Arc::clone(&drops)));
        let (commands, _command_receiver) = crossbeam_channel::unbounded();
        let writer = FileMakeWriter {
            events,
            accepting: Arc::new(AtomicBool::new(true)),
            generation,
            generation_drops: Arc::clone(&generation_drops),
            dropped_events: Arc::new(AtomicU64::new(0)),
            commands,
        };

        // A normal accepted event has no loss bookkeeping to perform. Holding
        // the tracker exclusively must therefore not delay formatting or queue
        // admission; only the already-Full branch may consult this tracker.
        let tracker_guard = write_generation_drops(&generation_drops);
        let (completed_tx, completed_rx) = crossbeam_channel::bounded(1);
        let producer = std::thread::spawn(move || {
            emit(&writer, b"ordinary event");
            completed_tx.send(()).unwrap();
        });
        let completed_without_tracker = completed_rx.recv_timeout(Duration::from_secs(30)).is_ok();
        drop(tracker_guard);
        producer.join().unwrap();

        assert!(
            completed_without_tracker,
            "an accepted event waited for the loss tracker"
        );
        assert_eq!(receiver.recv().unwrap().bytes, b"ordinary event");
    }

    #[test]
    fn a_full_file_queue_increments_the_exposed_drop_count() {
        let (events, _receiver) = crossbeam_channel::bounded(0);
        let dropped_events = Arc::new(AtomicU64::new(0));
        let generation = Arc::new(AtomicU64::new(1));
        let drops = Arc::new(GenerationDrops::new(1));
        let generation_drops = Arc::new(RwLock::new(Arc::clone(&drops)));
        let (commands, command_receiver) = crossbeam_channel::unbounded();
        let writer = FileMakeWriter {
            events,
            accepting: Arc::new(AtomicBool::new(true)),
            generation,
            generation_drops,
            dropped_events: Arc::clone(&dropped_events),
            commands,
        };
        {
            let mut event = writer.make_writer();
            event.write_all(b"cannot be queued").unwrap();
        }
        assert_eq!(dropped_events.load(Ordering::Relaxed), 1);
        assert_eq!(drops.dropped(), 1);
        assert!(matches!(
            command_receiver.try_recv(),
            Ok(FileCommand::CheckGap(notified)) if Arc::ptr_eq(&notified, &drops)
        ));
    }

    #[test]
    fn a_disconnected_file_queue_is_not_counted_as_overload_loss() {
        let (events, receiver) = crossbeam_channel::bounded(1);
        drop(receiver);
        let dropped_events = Arc::new(AtomicU64::new(0));
        let generation = Arc::new(AtomicU64::new(1));
        let drops = Arc::new(GenerationDrops::new(1));
        let generation_drops = Arc::new(RwLock::new(Arc::clone(&drops)));
        let (commands, command_receiver) = crossbeam_channel::unbounded();
        let writer = FileMakeWriter {
            events,
            accepting: Arc::new(AtomicBool::new(true)),
            generation,
            generation_drops,
            dropped_events: Arc::clone(&dropped_events),
            commands,
        };

        emit(&writer, b"receiver has stopped");

        assert_eq!(dropped_events.load(Ordering::Relaxed), 0);
        assert_eq!(drops.dropped(), 0);
        assert!(command_receiver.try_recv().is_err());
    }

    #[test]
    fn a_stale_writer_cannot_charge_the_current_generation() {
        let (events, receiver) = crossbeam_channel::bounded(1);
        events
            .send(FileEvent {
                generation: 2,
                bytes: b"fills the queue".to_vec(),
            })
            .unwrap();
        let dropped_events = Arc::new(AtomicU64::new(0));
        let generation = Arc::new(AtomicU64::new(1));
        let old_drops = Arc::new(GenerationDrops::new(1));
        let generation_drops = Arc::new(RwLock::new(Arc::clone(&old_drops)));
        let (commands, command_receiver) = crossbeam_channel::unbounded();
        let writer = FileMakeWriter {
            events,
            accepting: Arc::new(AtomicBool::new(true)),
            generation: Arc::clone(&generation),
            generation_drops: Arc::clone(&generation_drops),
            dropped_events: Arc::clone(&dropped_events),
            commands,
        };
        let mut stale = writer.make_writer();
        stale.write_all(b"formatted for generation one").unwrap();

        let current_drops = Arc::new(GenerationDrops::new(2));
        *write_generation_drops(&generation_drops) = Arc::clone(&current_drops);
        generation.store(2, Ordering::Release);
        drop(stale);

        assert_eq!(dropped_events.load(Ordering::Relaxed), 0);
        assert_eq!(old_drops.dropped(), 0);
        assert_eq!(current_drops.dropped(), 0);
        assert!(command_receiver.try_recv().is_err());
        drop(receiver);
    }

    #[test]
    fn a_full_result_crossing_disable_or_reenable_is_not_counted() {
        let accepting = AtomicBool::new(true);
        let current_generation = AtomicU64::new(2);
        let old_drops = Arc::new(GenerationDrops::new(1));
        let dropped_events = AtomicU64::new(0);
        let (commands, command_receiver) = crossbeam_channel::unbounded();

        // Model the seam after try_send returned Full: the writer had already
        // passed Drop's first check, but a new generation is active now.
        record_full_queue_drop(
            &accepting,
            &current_generation,
            1,
            &old_drops,
            &dropped_events,
            &commands,
        );
        assert_eq!(dropped_events.load(Ordering::Relaxed), 0);
        assert_eq!(old_drops.dropped(), 0);
        assert!(command_receiver.try_recv().is_err());

        // The disable boundary is likewise normal shutdown, not overload.
        accepting.store(false, Ordering::Release);
        current_generation.store(1, Ordering::Release);
        record_full_queue_drop(
            &accepting,
            &current_generation,
            1,
            &old_drops,
            &dropped_events,
            &commands,
        );
        assert_eq!(dropped_events.load(Ordering::Relaxed), 0);
        assert_eq!(old_drops.dropped(), 0);
        assert!(command_receiver.try_recv().is_err());
    }

    #[test]
    fn closing_a_generation_linearizes_with_queue_full_accounting() {
        let accepting = AtomicBool::new(true);
        let current_generation = AtomicU64::new(1);
        let dropped_events = AtomicU64::new(0);
        let (commands, command_receiver) = crossbeam_channel::unbounded();

        let before_close = Arc::new(GenerationDrops::new(1));
        record_full_queue_drop(
            &accepting,
            &current_generation,
            1,
            &before_close,
            &dropped_events,
            &commands,
        );
        assert_eq!(before_close.close().0, 1);
        assert_eq!(dropped_events.load(Ordering::Relaxed), 1);
        assert!(matches!(
            command_receiver.try_recv(),
            Ok(FileCommand::CheckGap(notified)) if Arc::ptr_eq(&notified, &before_close)
        ));

        let after_close = Arc::new(GenerationDrops::new(1));
        assert_eq!(after_close.close().0, 0);
        record_full_queue_drop(
            &accepting,
            &current_generation,
            1,
            &after_close,
            &dropped_events,
            &commands,
        );
        assert_eq!(after_close.dropped(), 0);
        assert_eq!(dropped_events.load(Ordering::Relaxed), 1);
        assert!(command_receiver.try_recv().is_err());
    }

    #[test]
    fn a_fixed_marker_target_keeps_later_loss_for_a_followup_batch() {
        let accepting = AtomicBool::new(true);
        let current_generation = AtomicU64::new(1);
        let drops = Arc::new(GenerationDrops::new(1));
        let dropped_events = AtomicU64::new(0);
        let (commands, command_receiver) = crossbeam_channel::unbounded();

        record_full_queue_drop(
            &accepting,
            &current_generation,
            1,
            &drops,
            &dropped_events,
            &commands,
        );
        let (first_target, _) = drops.claim_marker_target().unwrap();
        assert_eq!(first_target, 1);
        assert!(matches!(
            command_receiver.try_recv(),
            Ok(FileCommand::CheckGap(notified)) if Arc::ptr_eq(&notified, &drops)
        ));

        // Model another loss while the worker is writing the first marker. It
        // must not move that marker's boundary or require a later normal event
        // to make its own follow-up batch visible.
        record_full_queue_drop(
            &accepting,
            &current_generation,
            1,
            &drops,
            &dropped_events,
            &commands,
        );
        assert_eq!(drops.dropped(), 2);
        assert_eq!(
            drops.claim_marker_target().map(|(t, _)| t),
            Some(first_target)
        );
        assert_eq!(
            lock_generation_drop_state(&drops.state).pending_target,
            Some(2)
        );
        assert!(command_receiver.try_recv().is_err());

        assert!(drops.marker_written(first_target));
        assert_eq!(drops.claim_marker_target().map(|(t, _)| t), Some(2));
        assert!(!drops.marker_written(2));
        assert_eq!(drops.claim_marker_target(), None);
    }

    #[test]
    fn a_file_gap_marker_follows_the_accepted_records_that_preceded_it() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = crossbeam_channel::unbounded();
        let (release_tx, release_rx) = crossbeam_channel::unbounded();
        let worker_written = Arc::clone(&written);
        let sink = spawn_with_capacity(
            Box::new(move |_| {
                Ok(Box::new(GatedWriter {
                    bytes: Arc::clone(&worker_written),
                    started: started_tx.clone(),
                    releases: release_rx.clone(),
                }))
            }),
            1,
        )
        .unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });

        emit(&sink.writer, b"block first record\n");
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("file worker did not enter the gated write");
        emit(&sink.writer, b"accepted queued record\n");
        emit(&sink.writer, b"lost record\n");
        assert_eq!(sink.toggle.dropped_events(), 1);
        release_tx.send(()).unwrap();

        let marker = gap_marker_line(1);
        let text = wait_for_text(&written, &marker);
        assert_eq!(
            text,
            format!("block first record\naccepted queued record\n{marker}")
        );
    }

    /// SH-7: under a flood the queue never empties, and the gap line waited
    /// for it to, coming after records accepted later than the loss. It now
    /// follows the records that were ahead of the loss, and says when the
    /// loss happened.
    #[test]
    fn a_gap_line_follows_the_records_ahead_of_the_loss_even_in_a_flood() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = crossbeam_channel::unbounded();
        let (release_tx, release_rx) = crossbeam_channel::unbounded();
        let worker_written = Arc::clone(&written);
        let sink = spawn_with_capacity(
            Box::new(move |_| {
                Ok(Box::new(GatedWriter {
                    bytes: Arc::clone(&worker_written),
                    started: started_tx.clone(),
                    releases: release_rx.clone(),
                }))
            }),
            2,
        )
        .unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });

        emit(
            &sink.writer,
            b"block first
",
        );
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("file worker did not enter the gated write");
        emit(
            &sink.writer,
            b"block ahead one
",
        );
        emit(
            &sink.writer,
            b"ahead two
",
        );
        emit(
            &sink.writer,
            b"lost
",
        );
        assert_eq!(sink.toggle.dropped_events(), 1);
        release_tx.send(()).unwrap();
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("file worker did not take the next record");
        // Keep the queue from emptying: a record accepted after the loss.
        emit(
            &sink.writer,
            b"after the loss
",
        );
        release_tx.send(()).unwrap();

        let text = wait_for_text(
            &written,
            "after the loss
",
        );
        let marker = gap_marker_line(1);
        assert_eq!(
            text,
            format!(
                "block first
block ahead one
ahead two
{marker}after the loss
"
            )
        );
        let raw = String::from_utf8_lossy(&written.lock().unwrap()).into_owned();
        assert!(
            raw.contains("1 earlier log entry was not saved; the first was lost at 20"),
            "{raw}"
        );
    }

    /// The time on a gap line is local, to the millisecond, with its offset.
    #[test]
    fn a_gap_line_time_is_iso_8601_with_its_offset() {
        let text = super::local_iso(SystemTime::now());
        assert_eq!(text.len(), "2026-11-30T17:22:03.512-05:00".len(), "{text}");
        assert_eq!(&text[10..11], "T", "{text}");
        assert!(matches!(&text[23..24], "+" | "-"), "{text}");
    }

    #[test]
    fn loss_during_a_marker_waits_behind_its_record_and_writes_without_another_event() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let (record_started_tx, record_started_rx) = crossbeam_channel::bounded(1);
        let (record_release_tx, record_release_rx) = crossbeam_channel::bounded(1);
        let (marker_started_tx, marker_started_rx) = crossbeam_channel::bounded(1);
        let (marker_release_tx, marker_release_rx) = crossbeam_channel::bounded(1);
        let worker_written = Arc::clone(&written);
        let sink = spawn_with_capacity(
            Box::new(move |_| {
                Ok(Box::new(MarkerRaceWriter {
                    bytes: Arc::clone(&worker_written),
                    record_started: record_started_tx.clone(),
                    record_release: record_release_rx.clone(),
                    marker_started: marker_started_tx.clone(),
                    marker_release: marker_release_rx.clone(),
                    first_marker: true,
                }))
            }),
            1,
        )
        .unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });

        emit(&sink.writer, b"block initial record\n");
        record_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("file worker did not enter the gated record write");
        emit(&sink.writer, b"accepted before first loss\n");
        emit(&sink.writer, b"lost before first marker\n");
        record_release_tx.send(()).unwrap();
        marker_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("file worker did not enter the gated marker write");

        // The first marker is in progress. Fill the queue with a record, then
        // lose the next one. No later event is emitted to rescue the wakeup.
        emit(&sink.writer, b"accepted between markers\n");
        emit(&sink.writer, b"lost during first marker\n");
        assert_eq!(sink.toggle.dropped_events(), 2);
        marker_release_tx.send(()).unwrap();

        let marker = gap_marker_line(1);
        let expected = format!(
            "block initial record\naccepted before first loss\n{marker}accepted between markers\n{marker}"
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let text = untimed(&written);
            if text == expected {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "file worker did not preserve marker ordering: {text:?}"
            );
            std::thread::yield_now();
        }

        sink.toggle.disable().unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Disabled)
        });
    }

    #[test]
    fn disabling_writes_a_gap_marker_for_loss_at_the_queued_tail() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = crossbeam_channel::unbounded();
        let (release_tx, release_rx) = crossbeam_channel::unbounded();
        let worker_written = Arc::clone(&written);
        let sink = spawn_with_capacity(
            Box::new(move |_| {
                Ok(Box::new(GatedWriter {
                    bytes: Arc::clone(&worker_written),
                    started: started_tx.clone(),
                    releases: release_rx.clone(),
                }))
            }),
            1,
        )
        .unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });

        emit(&sink.writer, b"block before disable\n");
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("file worker did not enter the gated write");
        emit(&sink.writer, b"accepted tail\n");
        emit(&sink.writer, b"lost at tail\n");
        sink.toggle.disable().unwrap();
        release_tx.send(()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Disabled)
        });

        let marker = gap_marker_line(1);
        let text = untimed(&written);
        assert_eq!(
            text,
            format!("block before disable\naccepted tail\n{marker}")
        );
    }

    #[test]
    fn shutdown_writes_a_gap_marker_for_loss_at_the_queued_tail() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = crossbeam_channel::unbounded();
        let (release_tx, release_rx) = crossbeam_channel::unbounded();
        let worker_written = Arc::clone(&written);
        let sink = spawn_with_capacity(
            Box::new(move |_| {
                Ok(Box::new(GatedWriter {
                    bytes: Arc::clone(&worker_written),
                    started: started_tx.clone(),
                    releases: release_rx.clone(),
                }))
            }),
            1,
        )
        .unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });

        emit(&sink.writer, b"block before shutdown\n");
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("file worker did not enter the gated write");
        emit(&sink.writer, b"accepted shutdown tail\n");
        emit(&sink.writer, b"lost at shutdown\n");
        let shutdown = std::thread::spawn(move || drop(sink.guard));
        release_tx.send(()).unwrap();
        shutdown.join().unwrap();

        let marker = gap_marker_line(1);
        let text = untimed(&written);
        assert_eq!(
            text,
            format!("block before shutdown\naccepted shutdown tail\n{marker}")
        );
    }

    #[test]
    fn a_gap_marker_write_failure_disables_the_file_sink() {
        let (started_tx, started_rx) = crossbeam_channel::unbounded();
        let (release_tx, release_rx) = crossbeam_channel::unbounded();
        let sink = spawn_with_capacity(
            Box::new(move |_| {
                Ok(Box::new(MarkerFailingGatedWriter {
                    started: started_tx.clone(),
                    releases: release_rx.clone(),
                }))
            }),
            1,
        )
        .unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });

        emit(&sink.writer, b"block before marker failure\n");
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("file worker did not enter the gated write");
        emit(&sink.writer, b"accepted before marker failure\n");
        emit(&sink.writer, b"lost before marker failure\n");
        release_tx.send(()).unwrap();

        let state = wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Failed(_))
        });
        assert!(
            matches!(state, FileLogState::Failed(message) if message.contains("marker denied"))
        );
        assert!(!sink.writer.accepting.load(Ordering::Acquire));
    }

    #[test]
    fn separate_loss_batches_write_delta_markers_without_recounting() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = crossbeam_channel::unbounded();
        let (release_tx, release_rx) = crossbeam_channel::unbounded();
        let worker_written = Arc::clone(&written);
        let sink = spawn_with_capacity(
            Box::new(move |_| {
                Ok(Box::new(GatedWriter {
                    bytes: Arc::clone(&worker_written),
                    started: started_tx.clone(),
                    releases: release_rx.clone(),
                }))
            }),
            1,
        )
        .unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });

        emit(&sink.writer, b"block batch one\n");
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        emit(&sink.writer, b"accepted batch one\n");
        emit(&sink.writer, b"lost batch one\n");
        release_tx.send(()).unwrap();
        wait_for_text(&written, &gap_marker_line(1));

        emit(&sink.writer, b"block batch two\n");
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        emit(&sink.writer, b"accepted batch two\n");
        emit(&sink.writer, b"lost batch two a\n");
        emit(&sink.writer, b"lost batch two b\n");
        release_tx.send(()).unwrap();
        wait_for_text(&written, &gap_marker_line(2));
        sink.toggle.disable().unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Disabled)
        });

        assert_eq!(sink.toggle.dropped_events(), 3);
        let text = untimed(&written);
        assert_eq!(text.matches(&gap_marker_line(1)).count(), 1, "{text}");
        assert_eq!(text.matches(&gap_marker_line(2)).count(), 1, "{text}");
    }

    #[test]
    fn reenable_starts_a_fresh_gap_baseline() {
        let first_file = Arc::new(Mutex::new(Vec::new()));
        let second_file = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(AtomicU64::new(0));
        let (started_tx, started_rx) = crossbeam_channel::unbounded();
        let (release_tx, release_rx) = crossbeam_channel::unbounded();
        let worker_first = Arc::clone(&first_file);
        let worker_second = Arc::clone(&second_file);
        let worker_opens = Arc::clone(&opens);
        let sink = spawn_with_capacity(
            Box::new(move |_| {
                if worker_opens.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(Box::new(GatedWriter {
                        bytes: Arc::clone(&worker_first),
                        started: started_tx.clone(),
                        releases: release_rx.clone(),
                    }))
                } else {
                    Ok(Box::new(SharedWriter(Arc::clone(&worker_second))))
                }
            }),
            1,
        )
        .unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });

        emit(&sink.writer, b"block old file\n");
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        emit(&sink.writer, b"accepted old tail\n");
        emit(&sink.writer, b"lost from old file\n");
        sink.toggle.disable().unwrap();
        sink.toggle.enable(config()).unwrap();
        release_tx.send(()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. }) && opens.load(Ordering::SeqCst) == 2
        });
        emit(&sink.writer, b"fresh file record\n");
        sink.toggle.disable().unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Disabled)
        });

        let first = untimed(&first_file);
        let second = untimed(&second_file);
        assert!(first.contains(&gap_marker_line(1)), "{first}");
        assert_eq!(second, "fresh file record\n");
        assert_eq!(sink.toggle.dropped_events(), 1);
    }

    #[test]
    fn disable_writes_every_record_accepted_before_the_request() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let worker_written = Arc::clone(&written);
        let sink = spawn_with(Box::new(move |_| {
            Ok(Box::new(SharedWriter(Arc::clone(&worker_written))))
        }))
        .unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });

        for line in [b"first accepted record\n".as_slice(), b"tail record\n"] {
            let mut event = sink.writer.make_writer();
            event.write_all(line).unwrap();
        }
        sink.toggle.disable().unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Disabled)
        });

        let text = untimed(&written);
        assert!(text.contains("first accepted record"), "{text}");
        assert!(text.contains("tail record"), "{text}");
    }

    #[test]
    fn an_event_still_being_formatted_at_disable_is_not_queued_after_close() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let worker_written = Arc::clone(&written);
        let sink = spawn_with(Box::new(move |_| {
            Ok(Box::new(SharedWriter(Arc::clone(&worker_written))))
        }))
        .unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });

        let mut unfinished = sink.writer.make_writer();
        unfinished
            .write_all(b"still formatting at disable\n")
            .unwrap();
        sink.toggle.disable().unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Disabled)
        });
        drop(unfinished);

        assert!(written.lock().unwrap().is_empty());
    }

    #[test]
    fn shutdown_writes_the_accepted_tail_before_closing() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let worker_written = Arc::clone(&written);
        let sink = spawn_with(Box::new(move |_| {
            Ok(Box::new(SharedWriter(Arc::clone(&worker_written))))
        }))
        .unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });

        {
            let mut event = sink.writer.make_writer();
            event.write_all(b"last event before shutdown\n").unwrap();
        }
        drop(sink.guard);

        let text = untimed(&written);
        assert!(text.contains("last event before shutdown"), "{text}");
    }

    #[test]
    fn an_event_writer_from_an_old_session_cannot_enter_the_new_file() {
        let first_file = Arc::new(Mutex::new(Vec::new()));
        let second_file = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(AtomicU64::new(0));
        let worker_opens = Arc::clone(&opens);
        let worker_first = Arc::clone(&first_file);
        let worker_second = Arc::clone(&second_file);
        let sink = spawn_with(Box::new(move |_| {
            let destination = if worker_opens.fetch_add(1, Ordering::SeqCst) == 0 {
                Arc::clone(&worker_first)
            } else {
                Arc::clone(&worker_second)
            };
            Ok(Box::new(SharedWriter(destination)))
        }))
        .unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });

        let mut old_event = sink.writer.make_writer();
        old_event.write_all(b"belongs to old session\n").unwrap();
        let old_generation = old_event.generation;
        sink.toggle.disable().unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Disabled)
        });
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. }) && opens.load(Ordering::SeqCst) == 2
        });
        // Model the narrow pre-check/send interleaving: even if an old event
        // reaches the queue after the new file opens, the worker rejects its
        // generation rather than writing it to the new destination.
        sink.writer
            .events
            .send(FileEvent {
                generation: old_generation,
                bytes: b"late old-generation record\n".to_vec(),
            })
            .unwrap();
        drop(old_event);
        {
            let mut event = sink.writer.make_writer();
            event.write_all(b"belongs to new session\n").unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let text = untimed(&second_file);
            if text.contains("belongs to new session") {
                assert!(!text.contains("belongs to old session"), "{text}");
                assert!(!text.contains("late old-generation record"), "{text}");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "new file did not receive its event"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn reenable_does_not_replay_records_queued_for_the_old_file() {
        let (write_started_tx, write_started_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let release_rx = Arc::new(Mutex::new(Some(release_rx)));
        let second_file = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(AtomicU64::new(0));
        let worker_opens = Arc::clone(&opens);
        let worker_release = Arc::clone(&release_rx);
        let worker_second_file = Arc::clone(&second_file);
        let sink = spawn_with(Box::new(move |_| {
            if worker_opens.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(Box::new(BlockingWriter {
                    started: write_started_tx.clone(),
                    release: worker_release.lock().unwrap().take(),
                }))
            } else {
                Ok(Box::new(SharedWriter(Arc::clone(&worker_second_file))))
            }
        }))
        .unwrap();

        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });
        {
            let mut event = sink.writer.make_writer();
            event.write_all(b"write already in progress\n").unwrap();
        }
        write_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first writer never blocked");
        {
            let mut event = sink.writer.make_writer();
            event.write_all(b"stale queued record\n").unwrap();
        }

        sink.toggle.disable().unwrap();
        sink.toggle.enable(config()).unwrap();
        release_tx.send(()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. }) && opens.load(Ordering::SeqCst) == 2
        });
        {
            let mut event = sink.writer.make_writer();
            event.write_all(b"fresh record\n").unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let text = untimed(&second_file);
            if text.contains("fresh record") {
                assert!(!text.contains("stale queued record"));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "new file did not receive fresh record"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct ObservedWriter {
        bytes: Arc<Mutex<Vec<u8>>>,
        writes_on: Arc<Mutex<Vec<std::thread::ThreadId>>>,
        flushes_on: Arc<Mutex<Vec<std::thread::ThreadId>>>,
        dropped_on: Arc<Mutex<Option<std::thread::ThreadId>>>,
    }

    impl Write for ObservedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.writes_on
                .lock()
                .unwrap()
                .push(std::thread::current().id());
            self.bytes.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes_on
                .lock()
                .unwrap()
                .push(std::thread::current().id());
            Ok(())
        }
    }

    impl Drop for ObservedWriter {
        fn drop(&mut self) {
            *self.dropped_on.lock().unwrap() = Some(std::thread::current().id());
        }
    }

    struct BlockingWriter {
        started: crossbeam_channel::Sender<()>,
        release: Option<crossbeam_channel::Receiver<()>>,
    }

    impl Write for BlockingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let _ = self.started.send(());
            if let Some(release) = self.release.take() {
                let _ = release.recv();
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct GatedWriter {
        bytes: Arc<Mutex<Vec<u8>>>,
        started: crossbeam_channel::Sender<()>,
        releases: crossbeam_channel::Receiver<()>,
    }

    impl Write for GatedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.starts_with(b"block ") {
                let _ = self.started.send(());
                let _ = self.releases.recv();
            }
            self.bytes.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct MarkerRaceWriter {
        bytes: Arc<Mutex<Vec<u8>>>,
        record_started: crossbeam_channel::Sender<()>,
        record_release: crossbeam_channel::Receiver<()>,
        marker_started: crossbeam_channel::Sender<()>,
        marker_release: crossbeam_channel::Receiver<()>,
        first_marker: bool,
    }

    impl Write for MarkerRaceWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.starts_with(b"block ") {
                let _ = self.record_started.send(());
                let _ = self.record_release.recv();
            }
            if self.first_marker && buf.starts_with(b"--- Talker file log gap") {
                self.first_marker = false;
                let _ = self.marker_started.send(());
                let _ = self.marker_release.recv();
            }
            self.bytes.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct MarkerFailingGatedWriter {
        started: crossbeam_channel::Sender<()>,
        releases: crossbeam_channel::Receiver<()>,
    }

    impl Write for MarkerFailingGatedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.starts_with(b"block ") {
                let _ = self.started.send(());
                let _ = self.releases.recv();
            }
            if buf.starts_with(b"--- Talker file log gap") {
                return Err(io::Error::other("marker denied"));
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("disk full"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct FlushFailingWriter;

    impl Write for FlushFailingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("flush denied"))
        }
    }

    /// A writer whose flush waits until the test releases it, as a write to a
    /// removed drive or a dead share would.
    struct StuckFlushWriter {
        entered: crossbeam_channel::Sender<()>,
        release: crossbeam_channel::Receiver<()>,
    }

    impl Write for StuckFlushWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            let _ = self.entered.send(());
            let _ = self.release.recv();
            Ok(())
        }
    }

    /// A sink whose worker is blocked inside its final flush once shutdown starts.
    /// Dropping the returned sender lets the worker finish.
    fn stuck_sink() -> (FileSink, crossbeam_channel::Sender<()>) {
        let (entered, _entered_rx) = crossbeam_channel::unbounded();
        let (release_tx, release) = crossbeam_channel::bounded::<()>(0);
        let sink = spawn_with(Box::new(move |_| {
            Ok(Box::new(StuckFlushWriter {
                entered: entered.clone(),
                release: release.clone(),
            }))
        }))
        .unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });
        (sink, release_tx)
    }

    #[test]
    fn shutdown_of_a_healthy_worker_is_clean_and_its_lines_are_on_disk() {
        let dir = temp_folder("shutdown_clean");
        let sink = super::spawn(LABEL).unwrap();
        sink.toggle
            .enable(LogFileConfig::new(dir.clone(), "talker.log"))
            .unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });
        emit(&sink.writer, b"kept line\n");

        let outcome = sink.guard.shutdown(Duration::from_secs(5));

        assert_eq!(outcome, ShutdownOutcome::Clean);
        let text: String = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
            .collect();
        assert!(text.contains("kept line"), "{text:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_reports_the_final_flush_error() {
        let sink = spawn_with(Box::new(|_| Ok(Box::new(FlushFailingWriter)))).unwrap();
        sink.toggle.enable(config()).unwrap();
        wait_for_state(&sink.toggle, |state| {
            matches!(state, FileLogState::Enabled { .. })
        });

        let outcome = sink.guard.shutdown(Duration::from_secs(5));

        assert!(
            matches!(&outcome, ShutdownOutcome::FinalWriteFailed(message) if message.contains("flush denied")),
            "{outcome:?}"
        );
    }

    #[test]
    fn shutdown_of_a_stuck_worker_gives_up_at_the_limit() {
        let (sink, release) = stuck_sink();
        let limit = Duration::from_millis(100);

        let started = Instant::now();
        let outcome = sink.guard.shutdown(limit);
        let waited = started.elapsed();

        assert_eq!(outcome, ShutdownOutcome::TimedOut);
        assert!(waited >= limit, "gave up early after {waited:?}");
        assert!(waited < Duration::from_secs(2), "waited {waited:?}");
        drop(release);
    }

    #[test]
    fn dropping_a_guard_with_a_stuck_worker_returns_within_the_drop_limit() {
        let (sink, release) = stuck_sink();
        let FileSink { guard, .. } = sink;

        let started = Instant::now();
        drop(guard);
        let waited = started.elapsed();

        assert!(
            waited >= DROP_SHUTDOWN_LIMIT,
            "gave up early after {waited:?}"
        );
        assert!(
            waited < DROP_SHUTDOWN_LIMIT + Duration::from_secs(2),
            "waited {waited:?}"
        );
        drop(release);
    }
}
