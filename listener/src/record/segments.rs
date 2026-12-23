//! Where a recording's files go and what they are called (listener ADR-043,
//! spec §59): the file-backed [`SegmentSource`]s.
//!
//! A recording is a series of **segments**. The first open per run follows
//! the overwrite policy (§55). Every later file — a new rotation period, the
//! size cap, recovery after a gap — is a new numbered segment, always created
//! new: `GPS_2026-06-03_h08.raw`, then `GPS_2026-06-03_h08_2.raw`, `_3`; a
//! single-file destination `run.raw` continues as `run_2.raw`. Numbering restarts
//! each period, and numbers are allocated under one lock the recording holds for
//! its whole life (§121), by scanning what exists.
//!
//! The first successful open writes a `.wiredata-destination` marker in the
//! recording folder. Recovery never creates that folder and resumes only when
//! it exists and holds the marker: on Linux an unplugged drive can leave its
//! empty mount point on the system disk, and recording must not resume there.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use super::controller::{OpenError, OpenKind, OpenRequest, SegmentSource};
use super::file::{lock_file, lock_path, sidecar_path, DisplayFileRecorder, RawFileRecorder};
use super::file_rotation::{ensure_rotation_dir, period_key, rotation_filename};
use super::physical::{self, Keep};
use super::{FileRotationPolicy, OverwritePolicy, RecorderWriter};
use crate::core::{GapReason, RecordError};
use crate::display::RenderedOutput;
use crate::runtime::lifecycle::{Lane, Run};
use crate::transport::ReceivedData;

/// The marker a recording folder carries once a recording has started in it.
pub const DESTINATION_MARKER: &str = ".wiredata-destination";

const MARKER_TEXT: &str = "This folder holds wiredata recordings. Listener resumes a \
recording here after a fault only while this file is present, so it never writes \
to a different disk that happens to appear at the same path.\n";

/// A legacy marker can be upgraded only by an attended first open.
/// Serialize creation and upgrades across channels sharing a directory.
pub(crate) fn marker_id(folder: &Path, initialize: bool) -> std::io::Result<uuid::Uuid> {
    use std::io::{Read, Write};
    let path = folder.join(DESTINATION_MARKER);
    physical::check_leaf(&path)?;
    let mut file = std::fs::File::options()
        .read(true)
        .write(initialize)
        .create(initialize)
        .truncate(false)
        .open(&path)?;
    if initialize {
        file.lock()?;
    } else {
        file.lock_shared()?;
    }
    if file.metadata()?.len() > 1024 {
        return Err(std::io::Error::other("oversized recording marker"));
    }
    let mut contents = String::new();
    (&mut file).take(1024).read_to_string(&mut contents)?;
    if initialize && (contents == MARKER_TEXT || contents.is_empty()) {
        let id = uuid::Uuid::new_v4();
        if contents.is_empty() {
            file.write_all(MARKER_TEXT.as_bytes())?;
        }
        writeln!(file, "destination={id}")?;
        return Ok(id);
    }
    contents
        .strip_prefix(MARKER_TEXT)
        .and_then(|s| s.strip_prefix("destination="))
        .and_then(|s| uuid::Uuid::parse_str(s.trim()).ok())
        .ok_or_else(|| std::io::Error::other(
            "invalid or legacy recording marker. Start recording manually to initialize a legacy marker"
        ))
}

pub(crate) fn read_marker(folder: &Path) -> std::io::Result<uuid::Uuid> {
    marker_id(folder, false)
}

/// Where a recording's segments go and how they are named (§59).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentPlan {
    /// A file when `rotation` is `None`; otherwise the folder of period files.
    pub destination: PathBuf,
    /// The Channel name, which names rotated files.
    pub channel: String,
    /// The extension of rotated files: `.raw` or `.disp`.
    pub ext: String,
    pub rotation: FileRotationPolicy,
    pub overwrite: OverwritePolicy,
    /// The soft size cap per segment, in bytes (§59).
    pub size_cap: Option<u64>,
}

/// The folder a recording writes its files in: the destination's folder for a
/// single file, the destination itself when it rotates (§59). The destination
/// marker lives here.
pub fn recording_folder(destination: &Path, rotation: FileRotationPolicy) -> PathBuf {
    match rotation {
        FileRotationPolicy::None => destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf),
        FileRotationPolicy::Hourly | FileRotationPolicy::Daily => destination.to_path_buf(),
    }
}

impl SegmentPlan {
    /// The folder the segments are written in.
    pub fn folder(&self) -> PathBuf {
        recording_folder(&self.destination, self.rotation)
    }

    /// The allocation lock the recording holds for its whole life (§121).
    pub(crate) fn lock_path(&self) -> PathBuf {
        match self.rotation {
            FileRotationPolicy::None => {
                let mut name = self.destination.as_os_str().to_owned();
                name.push(".lock");
                PathBuf::from(name)
            }
            FileRotationPolicy::Hourly | FileRotationPolicy::Daily => self
                .destination
                .join(format!("{}{}.lock", self.channel, self.ext)),
        }
    }

    /// The period an item arriving at `at` belongs to.
    fn period_of(&self, at: SystemTime) -> Option<String> {
        period_key(self.rotation, at)
    }

    /// The total size of this recording's files — its segments and their
    /// indexes — for status (§56.2). Other channels' and other taps' files in the
    /// same folder are not counted. Blocking — run it off the async runtime.
    pub fn files_size(&self) -> std::io::Result<u64> {
        self.scan_size(None)
    }

    /// [`files_size`](Self::files_size) without the segment at `current` and
    /// its index — the files that have stopped growing once `current` is the
    /// segment being written. Add [`segment_size`](Self::segment_size) for the
    /// rest.
    pub fn files_size_except(&self, current: &Path) -> std::io::Result<u64> {
        self.scan_size(Some(current))
    }

    /// The size of the segment at `path` and its index, by two stats — not a
    /// scan of the folder. A missing file counts as nothing.
    pub fn segment_size(&self, path: &Path) -> u64 {
        let len = |p: &Path| std::fs::metadata(p).map_or(0, |meta| meta.len());
        len(path) + len(&sidecar_path(path))
    }

    fn scan_size(&self, except: Option<&Path>) -> std::io::Result<u64> {
        let except = except.and_then(|path| path.file_name().map(|n| n.to_owned()));
        let mut total = 0;
        for entry in std::fs::read_dir(self.folder())?.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if let Some((base, _)) = classify(&name_str, |literal| self.segment(literal)) {
                if except.as_ref().is_some_and(|n| n.to_string_lossy() == base) {
                    continue;
                }
                total += entry.metadata().map_or(0, |meta| meta.len());
            }
        }
        Ok(total)
    }

    fn segment(&self, name: &str) -> Option<()> {
        match self.rotation {
            FileRotationPolicy::None => segment_number(&self.destination, name).map(|_| ()),
            FileRotationPolicy::Hourly | FileRotationPolicy::Daily => name
                .strip_suffix(self.ext.as_str())
                .and_then(|rest| rest.strip_prefix(&format!("{}_", self.channel)))
                .filter(|rest| is_period_and_segment(rest, self.rotation))
                .map(|_| ()),
        }
    }

    /// Segment 1's path: the destination itself, or the period's base file.
    fn base(&self, period: Option<&str>) -> PathBuf {
        match (self.rotation, period) {
            (FileRotationPolicy::None, _) | (_, None) => self.destination.clone(),
            (_, Some(period)) => {
                self.destination
                    .join(rotation_filename(&self.channel, period, &self.ext))
            }
        }
    }
}

/// `error`, with the Controlled folder access hint when `folder` is inside a
/// folder that Windows protects by default. Elsewhere, and on other systems,
/// `error` as it is.
fn maybe_blocked(folder: &Path, error: RecordError) -> RecordError {
    let protected = [
        dirs::document_dir(),
        dirs::desktop_dir(),
        dirs::picture_dir(),
        dirs::audio_dir(),
        dirs::video_dir(),
    ];
    if cfg!(windows) && protected.iter().flatten().any(|root| within(folder, root)) {
        RecordError::MaybeBlocked(Box::new(error))
    } else {
        error
    }
}

/// Whether `path` is `root` or inside it, comparing names as Windows does,
/// without regard to case or to which slash separates them.
fn within(path: &Path, root: &Path) -> bool {
    let names = |p: &Path| -> Vec<String> {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect()
    };
    let (path, root) = (names(path), names(root));
    path.len() >= root.len() && path[..root.len()] == root[..]
}

/// Match a date and only the suffixes belonging to this rotation policy.
/// A two-digit legacy hour cannot be counted as a daily segment.
fn is_period_and_segment(rest: &str, rotation: FileRotationPolicy) -> bool {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let mut parts = rest.split('_');
    let date: Vec<&str> = parts.next().unwrap_or_default().split('-').collect();
    let date_ok = date.len() == 3
        && date
            .iter()
            .zip([4, 2, 2])
            .all(|(part, len)| part.len() == len && digits(part));
    let tail: Vec<&str> = parts.collect();
    let hour = |s: &str| s.len() == 2 && s.parse::<u8>().is_ok_and(|n| n < 24);
    date_ok
        && match (rotation, tail.as_slice()) {
            (FileRotationPolicy::Daily, []) => true,
            (FileRotationPolicy::Daily, [n]) => {
                n.strip_prefix("part").is_some_and(digits) || (digits(n) && !hour(n))
            }
            (FileRotationPolicy::Hourly, [h]) | (FileRotationPolicy::Hourly, [h, _]) => {
                hour(h.strip_prefix('h').unwrap_or(h)) && tail.get(1).is_none_or(|n| digits(n))
            }
            _ => false,
        }
}

/// Segment `n`'s path: `n == 1` is the base itself; later segments add `_n`
/// before the extension.
fn numbered(base: &Path, n: u32) -> PathBuf {
    if n <= 1 {
        return base.to_path_buf();
    }
    let (stem, ext) = split_name(base);
    base.with_file_name(format!("{stem}_{n}{ext}"))
}

/// A base file's name as (stem, extension-with-dot).
fn split_name(base: &Path) -> (String, String) {
    let stem = base
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = base
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    (stem, ext)
}

/// A literal data segment wins over interpreting its suffix as an index.
fn classify<T>(name: &str, matches: impl Fn(&str) -> Option<T>) -> Option<(&str, T)> {
    if let Some(value) = matches(name) {
        return Some((name, value));
    }
    let data = name.strip_suffix(".idx")?;
    matches(data).map(|value| (data, value))
}

fn segment_number(base: &Path, name: &str) -> Option<u32> {
    if base
        .file_name()
        .is_some_and(|n| n.to_string_lossy() == name)
    {
        return Some(1);
    }
    let (stem, ext) = split_name(base);
    name.strip_prefix(&stem)?
        .strip_prefix('_')?
        .strip_suffix(&ext)
        .filter(|digits| !digits.starts_with(['0', '+']))
        .and_then(|digits| digits.parse::<u32>().ok())
        .filter(|n| *n >= 2)
}

/// The segment numbers that exist for `base`: 1 for the base itself, `n` for
/// each `<stem>_<n><ext>`. A timestamp index (`.idx`) takes its segment's
/// number as its `.raw` does, so a new segment never opens beside an index
/// it did not write (ADR-101).
fn existing_numbers(base: &Path) -> std::io::Result<Vec<u32>> {
    let folder = base.parent().unwrap_or_else(|| Path::new("."));
    let mut numbers = Vec::new();
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(numbers),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if let Some((_, n)) = classify(&name, |literal| segment_number(base, literal)) {
            numbers.push(n);
        }
    }
    Ok(numbers)
}

/// What every file source shares: the plan, the recording's lock, and the
/// choice of the next file.
struct Planner {
    plan: SegmentPlan,
    /// The recording's lock, once taken, held with every file call on its
    /// files until the last returns.
    lock: Option<Keep>,
}

impl Planner {
    fn new(plan: &SegmentPlan) -> Self {
        Self {
            plan: plan.clone(),
            lock: None,
        }
    }
}

impl Planner {
    /// Check the destination, take the lock, write the marker, and choose the
    /// next file and how to open it. Blocking — run it off the async runtime.
    fn prepare(
        &mut self,
        request: &OpenRequest,
        unlocked: &Keep,
    ) -> Result<(PathBuf, OverwritePolicy, Keep), OpenError> {
        let folder = self.plan.folder();
        let first = request.kind == OpenKind::First;
        let retry = |reason, error| OpenError::Retry { reason, error };
        let missing = || {
            retry(
                GapReason::DestinationMissing,
                RecordError::DestinationMissing(folder.display().to_string()),
            )
        };
        // A first open makes the folder and its first files, which is where
        // a protected folder refuses Listener.
        let hinted = |error| {
            if first {
                maybe_blocked(&folder, error)
            } else {
                error
            }
        };
        // A first open makes a missing folder for either kind of recording
        // (ADR-113). Recovery and a pinned Resume require the original folder.
        let expected = unlocked.run().destination_id(&folder);
        let initialize = first && expected.is_none();
        if initialize {
            if self.plan.rotation == FileRotationPolicy::None {
                std::fs::create_dir_all(&folder)
                    .map_err(|error| retry(GapReason::DestinationMissing, hinted(error.into())))?;
            } else {
                ensure_rotation_dir(&folder).map_err(|error| match error {
                    RecordError::RotationDestinationIsFile(_) => OpenError::Terminal(error),
                    other => retry(GapReason::DestinationMissing, hinted(other)),
                })?;
            }
        } else if !folder.is_dir() || !folder.join(DESTINATION_MARKER).is_file() {
            return Err(missing());
        }
        let id = marker_id(&folder, initialize).map_err(|e| {
            if initialize {
                retry(GapReason::OpenFailed, hinted(e.into()))
            } else {
                missing()
            }
        })?;
        if !unlocked.run().pin_destination(&folder, id) {
            return Err(missing());
        }
        let key = self.plan.lock_path();
        if self
            .lock
            .as_ref()
            .is_some_and(|k| !k.owns_lock(&key).unwrap_or(false))
        {
            self.lock = None;
        }
        if self.lock.is_none() {
            let lock = lock_file(&self.plan.lock_path()).map_err(|error| match error {
                RecordError::DestinationInUse if first => OpenError::Terminal(error),
                other => retry(GapReason::OpenFailed, hinted(other)),
            })?;
            self.lock = Some(unlocked.locked(lock));
        }
        let keep = self.lock.clone().unwrap_or_else(|| unlocked.clone());
        if read_marker(&folder).ok() != Some(id) {
            return Err(missing());
        }
        let mut base = self.plan.base(request.period.as_deref());
        let daily = self.plan.rotation == FileRotationPolicy::Daily;
        let scan = |path: &Path| {
            existing_numbers(path).map_err(|error| retry(GapReason::OpenFailed, error.into()))
        };
        if self.plan.rotation == FileRotationPolicy::Hourly {
            if let Some((date, hour)) = request.period.as_deref().and_then(|p| p.split_once('_')) {
                let tagged = self.plan.base(Some(&format!("{date}_h{hour}")));
                // An older version's file is continued only when its name can
                // mean nothing else: `_08` is an hour, but `_19` may be a day's
                // 19th segment. Otherwise it is left as it is (ADR-122).
                let ours = hour < "10" && !scan(&base)?.is_empty() && scan(&tagged)?.is_empty();
                if !ours {
                    base = tagged;
                }
            }
        }
        let numbered_files = scan(&base)?;
        let part = |n| {
            let (stem, ext) = split_name(&base);
            base.with_file_name(format!("{stem}_part{n:04}{ext}"))
        };
        let mut parts = Vec::new();
        if daily {
            let prefix = format!("{}_part", split_name(&base).0);
            for entry in
                std::fs::read_dir(&folder).map_err(|e| retry(GapReason::OpenFailed, e.into()))?
            {
                let name = entry
                    .map_err(|e| retry(GapReason::OpenFailed, e.into()))?
                    .file_name();
                let name = name.to_string_lossy();
                if let Some(n) = name
                    .strip_suffix(".idx")
                    .unwrap_or(&name)
                    .strip_prefix(&prefix)
                    .and_then(|s| s.strip_suffix(&self.plan.ext))
                    .and_then(|s| s.parse::<u32>().ok())
                {
                    if n >= 2 {
                        parts.push(n);
                    }
                }
            }
        }
        let numbers: Vec<u32> = numbered_files.iter().chain(&parts).copied().collect();
        // A day's `_10` to `_23` from an older version may be an hour's file,
        // so nothing is added to it: the next part goes after it (ADR-122).
        let unclear = |n: u32| daily && (10..=23).contains(&n) && !parts.contains(&n);
        let current_path = |n| {
            if daily && n > 1 && (parts.contains(&n) || !numbered_files.contains(&n)) {
                part(n)
            } else {
                numbered(&base, n)
            }
        };
        let highest = numbers.iter().copied().max();
        let next = |n: Option<u32>| -> Result<_, OpenError> {
            let n = n.unwrap_or(0).checked_add(1).ok_or_else(|| {
                OpenError::Terminal(std::io::Error::other("segment number exhausted").into())
            })?;
            Ok((current_path(n), OverwritePolicy::Refuse))
        };
        let previous = unlocked.run().last_segment(&self.plan.lock_path());
        // Overwrite can leave higher-numbered history from an earlier run.
        // Continue our own file when it still belongs to the selected period.
        let append_to = previous
            .as_ref()
            .and_then(|path| numbers.iter().copied().find(|&n| current_path(n) == *path))
            .or(highest);
        let policy = if previous.is_some() {
            OverwritePolicy::AppendIfExists
        } else {
            self.plan.overwrite
        };
        let (path, mode) = match (request.kind, policy) {
            (OpenKind::First, OverwritePolicy::Refuse) => (base.clone(), OverwritePolicy::Refuse),
            (OpenKind::First, OverwritePolicy::Overwrite) => {
                (base.clone(), OverwritePolicy::Overwrite)
            }
            (OpenKind::First, OverwritePolicy::AppendIfExists) => match append_to {
                None => (base.clone(), OverwritePolicy::AppendIfExists),
                Some(n) => {
                    let current = current_path(n);
                    let len = std::fs::metadata(&current).map(|m| m.len()).unwrap_or(0);
                    if !unclear(n) && self.plan.size_cap.is_none_or(|cap| len < cap) {
                        (current, OverwritePolicy::AppendIfExists)
                    } else {
                        next(highest)?
                    }
                }
            },
            _ => next(highest)?,
        };
        // A fixed destination can name another plan's selected segment or index.
        let mut keep = keep;
        let index = sidecar_path(&path);
        for leaf in std::iter::once(&path).chain((self.plan.ext == ".raw").then_some(&index)) {
            let key = lock_path(leaf);
            if key != self.plan.lock_path() {
                let lock = lock_file(&key).map_err(|error| match error {
                    RecordError::DestinationInUse if first => OpenError::Terminal(error),
                    other => retry(GapReason::OpenFailed, hinted(other)),
                })?;
                keep = keep.locked(lock);
            }
            physical::check_leaf(leaf).map_err(|e| OpenError::Terminal(e.into()))?;
        }
        Ok((path, mode, keep))
    }

    /// Classify a failed open of the chosen file.
    fn open_failed(kind: OpenKind, mode: OverwritePolicy, error: RecordError) -> OpenError {
        let refused =
            matches!(&error, RecordError::Io(io) if io.kind() == std::io::ErrorKind::AlreadyExists);
        if kind == OpenKind::First && mode == OverwritePolicy::Refuse && refused {
            OpenError::Terminal(error)
        } else {
            OpenError::Retry {
                reason: GapReason::OpenFailed,
                error,
            }
        }
    }
}

/// Run [`Planner::prepare`] on the blocking pool: its checks are filesystem
/// calls, and a slow drive must not hold an async worker.
///
/// The planner travels into the blocking task and back. A task that fails to
/// join does not give it back, so the next call builds another from `plan`;
/// the recording's lock went with the lost one and is taken again.
async fn prepare(
    planner: &mut Option<Planner>,
    plan: &SegmentPlan,
    request: &OpenRequest,
    unlocked: &Keep,
) -> Result<(PathBuf, OverwritePolicy, Keep), OpenError> {
    let mut taken = planner.take().unwrap_or_else(|| Planner::new(plan));
    let request = request.clone();
    // One call on the recorder's lane like any other; the lock it takes is
    // a handle of the same lane, and the planner carries it.
    let (taken, result) = physical::run(unlocked, move |unlocked| {
        let result = taken.prepare(&request, unlocked);
        Ok((taken, result))
    })
    .await
    .map_err(|error| OpenError::Retry {
        reason: GapReason::OpenFailed,
        error: RecordError::Io(std::io::Error::other(format!(
            "preparing the next file failed: {error}"
        ))),
    })?;
    *planner = Some(taken);
    result
}

/// Raw recording segments (`.raw`, with an optional `.raw.idx` sidecar, §57).
pub struct RawSegments {
    plan: SegmentPlan,
    /// `None` only while a blocking task has it, or after one lost it.
    planner: Option<Planner>,
    /// The run's raw lane, where every call on these files runs.
    lane: Keep,
    timestamps: bool,
}

impl RawSegments {
    /// The raw recording of `run`: its files open, are written and close as
    /// calls on the run's raw lane.
    pub fn new(plan: SegmentPlan, timestamps: bool, run: &Run) -> Self {
        Self {
            planner: Some(Planner::new(&plan)),
            lane: Keep::for_run(run, Lane::Raw, None),
            plan,
            timestamps,
        }
    }
}

#[async_trait::async_trait]
impl SegmentSource<Arc<ReceivedData>> for RawSegments {
    fn period_of(&self, at: SystemTime) -> Option<String> {
        self.plan.period_of(at)
    }

    fn size_cap(&self) -> Option<u64> {
        self.plan.size_cap
    }

    async fn open(
        &mut self,
        request: OpenRequest,
    ) -> Result<Box<dyn RecorderWriter<Arc<ReceivedData>>>, OpenError> {
        let (path, mode, keep) =
            prepare(&mut self.planner, &self.plan, &request, &self.lane).await?;
        match RawFileRecorder::open(&path, mode, self.timestamps, &keep).await {
            Ok(recorder) => {
                keep.run().note_recording_start(self.plan.lock_path(), path);
                Ok(Box::new(recorder))
            }
            Err(error) => Err(Planner::open_failed(request.kind, mode, error)),
        }
    }

    async fn release(&mut self) {
        self.planner = None;
        physical::closed(&self.lane).await;
    }
}

/// Display recording segments (`.disp`, §54).
pub struct DisplaySegments {
    plan: SegmentPlan,
    /// `None` only while a blocking task has it, or after one lost it.
    planner: Option<Planner>,
    /// The run's display lane, where every call on these files runs.
    lane: Keep,
    /// Whether each file carries `‹GAP …›` lines (see [`DisplayFileRecorder`]).
    mark_gaps: bool,
}

impl DisplaySegments {
    /// Mark gaps in the files this source opens; off by default.
    pub fn with_gap_marks(mut self, on: bool) -> Self {
        self.mark_gaps = on;
        self
    }

    /// The display recording of `run`: its files open, are written and close
    /// as calls on the run's display lane.
    pub fn new(plan: SegmentPlan, run: &Run) -> Self {
        Self {
            mark_gaps: false,
            planner: Some(Planner::new(&plan)),
            lane: Keep::for_run(run, Lane::Display, None),
            plan,
        }
    }
}

#[async_trait::async_trait]
impl SegmentSource<RenderedOutput> for DisplaySegments {
    fn period_of(&self, at: SystemTime) -> Option<String> {
        self.plan.period_of(at)
    }

    fn size_cap(&self) -> Option<u64> {
        self.plan.size_cap
    }

    async fn open(
        &mut self,
        request: OpenRequest,
    ) -> Result<Box<dyn RecorderWriter<RenderedOutput>>, OpenError> {
        let (path, mode, keep) =
            prepare(&mut self.planner, &self.plan, &request, &self.lane).await?;
        match DisplayFileRecorder::open(&path, mode, &keep).await {
            Ok(recorder) => {
                keep.run().note_recording_start(self.plan.lock_path(), path);
                Ok(Box::new(recorder.with_gap_marks(self.mark_gaps)))
            }
            Err(error) => Err(Planner::open_failed(request.kind, mode, error)),
        }
    }

    async fn release(&mut self) {
        self.planner = None;
        physical::closed(&self.lane).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{ChannelId, ChunkTime, RecordingState};
    use crate::record::controller::{start_recording, StreamPos, Timings};
    use std::time::{Duration, Instant};

    /// A folder is inside a protected one however its names are written:
    /// either slash, any case. A sibling whose name only starts the same is
    /// not inside it.
    #[cfg(windows)]
    #[test]
    fn a_folder_inside_a_protected_one_is_found_as_windows_names_it() {
        let root = Path::new(r"C:\Users\Me\Documents");
        assert!(within(Path::new(r"C:\Users\Me\Documents"), root));
        assert!(within(Path::new(r"C:\Users\Me\Documents/listener"), root));
        assert!(within(
            Path::new(r"c:\users\me\DOCUMENTS\listener\raw"),
            root
        ));
        assert!(!within(Path::new(r"C:\Users\Me\Documents2\listener"), root));
        assert!(!within(Path::new(r"D:\logs"), root));
    }

    /// The hint is added inside a protected folder, and only there.
    #[cfg(windows)]
    #[test]
    fn a_first_open_in_documents_says_windows_may_be_blocking_it() {
        let Some(documents) = dirs::document_dir() else {
            return;
        };
        let inside = maybe_blocked(&documents.join("listener"), RecordError::QueueOverflow);
        assert!(matches!(inside, RecordError::MaybeBlocked(_)));
        let message = inside.to_string();
        assert!(message.contains("Controlled folder access"));
        assert!(!message.contains("  "), "no run of spaces: {message}");
        let outside = maybe_blocked(Path::new(r"Q:\nowhere"), RecordError::QueueOverflow);
        assert!(matches!(outside, RecordError::QueueOverflow));
    }

    fn local(y: i16, mo: i8, d: i8, h: i8, mi: i8) -> SystemTime {
        let zoned = jiff::civil::date(y, mo, d)
            .at(h, mi, 0, 0)
            .to_zoned_datetime(jiff::tz::TimeZone::system())
            .expect("a local time jiff can represent");
        SystemTime::try_from(zoned.timestamp()).expect("a time the clock can hold")
    }

    fn chunk_at(bytes: &[u8], at: SystemTime) -> (Arc<ReceivedData>, StreamPos) {
        let item = Arc::new(ReceivedData {
            channel_id: ChannelId::new(),
            payload: bytes.to_vec(),
            received_at: ChunkTime {
                monotonic: Instant::now(),
                wall_clock: at,
                wall_clock_source: crate::core::ArrivalTimestampSource::PostRead,
            },
        });
        (item, StreamPos { offset: 0, at })
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("listener-seg-{tag}-{}", uuid::Uuid::new_v4()));
        p
    }

    fn plan(destination: &Path, rotation: FileRotationPolicy) -> SegmentPlan {
        SegmentPlan {
            destination: destination.to_path_buf(),
            channel: "GPS".to_owned(),
            ext: ".raw".to_owned(),
            rotation,
            overwrite: OverwritePolicy::AppendIfExists,
            size_cap: None,
        }
    }

    fn fast() -> Timings {
        Timings {
            retry: crate::retry::Backoff {
                first: Duration::from_millis(10),
                max: Duration::from_millis(40),
            },
            flush: Duration::from_secs(3600),
            ..Timings::default()
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn p1_rotation_families_do_not_share_segments() {
        let dir = temp_dir("families");
        std::fs::create_dir_all(&dir).unwrap();
        let daily = plan(&dir, FileRotationPolicy::Daily);
        let hourly = plan(&dir, FileRotationPolicy::Hourly);
        let req = |p: &str| OpenRequest {
            kind: OpenKind::First,
            period: Some(p.to_string()),
        };
        for h in ["02", "09", "10", "12", "23"] {
            let period = format!("2099-06-03_{h}");
            let mut source = RawSegments::new(hourly.clone(), false, &physical::test_run());
            let mut file = source.open(req(&period)).await.unwrap();
            let path = file.path().unwrap().to_owned();
            file.finalize().await.unwrap();
            drop(file);
            source.release().await;
            assert!(daily
                .segment(path.file_name().unwrap().to_str().unwrap())
                .is_none());
        }
        let mut source = RawSegments::new(daily.clone(), false, &physical::test_run());
        let file = source.open(req("2099-06-03")).await.unwrap();
        assert_eq!(file.path().unwrap(), dir.join("GPS_2099-06-03.raw"));
        drop(file);
        source.release().await;
        let mut daily_cap = daily.clone();
        daily_cap.size_cap = Some(1);
        std::fs::write(dir.join("GPS_2099-06-03.raw"), b"A").unwrap();
        let mut capped = RawSegments::new(daily_cap, false, &physical::test_run());
        let file = capped.open(req("2099-06-03")).await.unwrap();
        assert_eq!(
            file.path().unwrap(),
            dir.join("GPS_2099-06-03_part0002.raw")
        );
        drop(file);
        capped.release().await;
        std::fs::write(dir.join("GPS_2099-06-05_4294967295.raw"), b"A").unwrap();
        assert!(capped.open(req("2099-06-05")).await.is_err());
        capped.release().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// ADR-122: files an older version left never stop a recording. One whose
    /// name can mean only one thing is continued; any other keeps its bytes,
    /// and the recording goes in a new file, which the next start continues.
    #[tokio::test]
    async fn files_from_an_older_version_never_stop_a_recording() {
        use FileRotationPolicy::{Daily, Hourly};
        for (rotation, period, old, expected) in [
            (Hourly, "2099-06-03_08", vec!["_08"], "_08"),
            (Hourly, "2099-06-03_08", vec!["_08", "_08_2"], "_08_2"),
            (Hourly, "2099-06-03_08", vec!["_08", "_h08"], "_h08"),
            (Hourly, "2099-06-03_19", vec!["_19"], "_h19"),
            (Hourly, "2099-06-03_19", vec!["_08", "_19", "_19_2"], "_h19"),
            (Hourly, "2099-06-03_19", vec!["_19", "_h19"], "_h19"),
            (Daily, "2099-06-03", vec!["", "_2", "_9"], "_9"),
            (Daily, "2099-06-03", vec!["", "_2", "_12"], "_part0013"),
            (Daily, "2099-06-03", vec!["_19"], "_part0020"),
            (
                Daily,
                "2099-06-03",
                vec!["", "_12", "_part0012"],
                "_part0012",
            ),
            (
                Daily,
                "2099-06-03",
                vec!["", "_3", "_part0003"],
                "_part0003",
            ),
        ] {
            let dir = temp_dir("older");
            std::fs::create_dir_all(&dir).unwrap();
            let path = |suffix: &str| dir.join(format!("GPS_2099-06-03{suffix}.raw"));
            for suffix in &old {
                std::fs::write(path(suffix), b"old").unwrap();
            }
            for start in ["A", "B"] {
                let run = physical::test_run();
                let mut source = RawSegments::new(plan(&dir, rotation), false, &run);
                let mut file = source
                    .open(OpenRequest {
                        kind: OpenKind::First,
                        period: Some(period.to_owned()),
                    })
                    .await
                    .unwrap_or_else(|_| panic!("{old:?} stopped start {start}"));
                assert_eq!(file.path().unwrap(), path(expected), "{old:?}");
                let (item, _) = chunk_at(start.as_bytes(), local(2099, 6, 3, 8, 0));
                file.write(&item).await.unwrap();
                file.finalize().await.unwrap();
                drop(file);
                source.release().await;
            }
            for suffix in &old {
                let held = std::fs::read(path(suffix)).unwrap();
                let added = if *suffix == expected { "oldAB" } else { "old" };
                assert_eq!(String::from_utf8_lossy(&held), added, "{old:?} {suffix}");
            }
            assert!(std::fs::read(path(expected)).unwrap().ends_with(b"AB"));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn p1_overwrite_continues_own_segment_only() {
        let dir = temp_dir("continued");
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("gps.raw");
        let old = dir.join("gps_2.raw");
        std::fs::write(&old, b"history").unwrap();
        let mut plan = plan(&base, FileRotationPolicy::None);
        plan.overwrite = OverwritePolicy::Overwrite;
        let run = physical::test_run();
        for _ in 0..2 {
            let mut source = RawSegments::new(plan.clone(), false, &run);
            let mut writer = source
                .open(OpenRequest {
                    kind: OpenKind::First,
                    period: None,
                })
                .await
                .unwrap();
            assert_eq!(writer.path(), Some(base.as_path()));
            writer.finalize().await.unwrap();
            drop(writer);
            source.release().await;
        }
        assert_eq!(std::fs::read(old).unwrap(), b"history");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn p1_recovery_rejects_replaced_marker() {
        let dir = temp_dir("replaced");
        let mut source = RawSegments::new(
            plan(&dir.join("gps.raw"), FileRotationPolicy::None),
            false,
            &physical::test_run(),
        );
        let req = |kind| OpenRequest { kind, period: None };
        drop(source.open(req(OpenKind::First)).await.unwrap());
        let original = std::fs::read(dir.join(DESTINATION_MARKER)).unwrap();
        std::fs::remove_file(dir.join(DESTINATION_MARKER)).unwrap();
        marker_id(&dir, true).unwrap();
        let result = source.open(req(OpenKind::Recovery)).await;
        assert!(result.is_err());
        assert!(!dir.join("gps_2.raw").exists());
        std::fs::write(dir.join(DESTINATION_MARKER), original).unwrap();
        drop(source.open(req(OpenKind::Recovery)).await.unwrap());
        source.release().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn p0_hard_link_cannot_bypass_selected_lock() {
        let dir = temp_dir("links");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("one.raw");
        std::fs::write(&path, b"OLD").unwrap();
        let alias = dir.join("two.raw");
        std::fs::hard_link(&path, &alias).unwrap();
        assert!(physical::check_leaf(&alias).is_err());
        assert!(physical::check_leaf(&path).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn p0_selected_segment_and_index_have_one_owner() {
        let dir = temp_dir("owners");
        let file = dir.join("GPS_2099-06-03_h08.raw");
        let rotating = plan(&dir, FileRotationPolicy::Hourly);
        let hourly = OpenRequest {
            kind: OpenKind::First,
            period: Some("2099-06-03_08".into()),
        };
        let fixed = OpenRequest {
            kind: OpenKind::First,
            period: None,
        };
        for alias in [file.clone(), sidecar_path(&file)] {
            for reverse in [false, true] {
                let mut single = plan(&alias, FileRotationPolicy::None);
                single.overwrite = OverwritePolicy::Overwrite;
                let mut a = RawSegments::new(rotating.clone(), true, &physical::test_run());
                let mut b = RawSegments::new(single, false, &physical::test_run());
                let (owner, other, x, y) = if reverse {
                    (&mut b, &mut a, &fixed, &hourly)
                } else {
                    (&mut a, &mut b, &hourly, &fixed)
                };
                let first = owner.open(x.clone()).await.unwrap();
                let conflict = other.open(y.clone()).await;
                assert!(
                    matches!(
                        conflict,
                        Err(OpenError::Terminal(RecordError::DestinationInUse))
                    ),
                    "shared {alias:?} reverse={reverse}"
                );
                drop(first);
                owner.release().await;
                other.release().await;
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_source_whose_planner_was_lost_still_opens_the_next_file() {
        // A blocking task that fails to join takes the planner with it. The
        // next open must build another, not panic the recorder task.
        let dir = temp_dir("lost-planner");
        std::fs::create_dir_all(&dir).unwrap();
        let mut source = RawSegments::new(
            plan(&dir.join("run.raw"), FileRotationPolicy::None),
            false,
            &physical::test_run(),
        );
        source.planner = None;
        let opened = source
            .open(OpenRequest {
                kind: OpenKind::First,
                period: None,
            })
            .await;
        assert!(opened.is_ok(), "{:?}", opened.err());
        assert!(dir.join("run.raw").is_file());
        drop(opened);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Reservations, correction 4: opening a segment (planning it, taking
    /// the destination lock, opening the file) waits for the run's raw lane
    /// and takes it once. With the lane held elsewhere it does not start;
    /// once free, it finishes on a lane of one, so no step inside takes the
    /// lane again.
    #[tokio::test]
    async fn opening_a_segment_waits_for_its_lane_and_takes_it_once() {
        use crate::runtime::lifecycle::{Lane, WorkPool};
        let dir = temp_dir("lane");
        std::fs::create_dir_all(&dir).unwrap();
        let pool = WorkPool::with_limit(4);
        let run = pool.admit_run(1, None, 4).unwrap();
        let mut source = RawSegments::new(
            plan(&dir.join("run.raw"), FileRotationPolicy::None),
            false,
            &run,
        );
        let held = run.lane(Lane::Raw).await;
        let opening = source.open(OpenRequest {
            kind: OpenKind::First,
            period: None,
        });
        tokio::pin!(opening);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut opening)
                .await
                .is_err(),
            "the open started while another call held the lane"
        );
        assert!(!dir.join("run.raw").exists());
        drop(held);
        let opened = tokio::time::timeout(Duration::from_secs(5), opening)
            .await
            .expect("the open took the lane once and finished");
        assert!(opened.is_ok(), "{:?}", opened.err());
        drop(opened);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn numbered_segments_add_their_number_before_the_extension() {
        let base = Path::new("rec").join("GPS_2026-06-03_08.raw");
        assert_eq!(numbered(&base, 1), base);
        assert_eq!(
            numbered(&base, 3),
            Path::new("rec").join("GPS_2026-06-03_08_3.raw")
        );
        assert_eq!(
            numbered(Path::new("run.raw"), 2),
            PathBuf::from("run_2.raw")
        );
    }

    #[test]
    fn lc3_literal_idx_data_and_its_index_are_distinct() {
        let dir = temp_dir("literal-idx");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data.idx");
        let plan = plan(&path, FileRotationPolicy::None);
        for (file, size) in [
            ("data.idx", 3),
            ("data_2.idx", 5),
            ("data_02.idx", 11),
            ("data.idx.idx.idx", 19),
        ] {
            std::fs::write(dir.join(file), vec![0; size]).unwrap();
        }
        assert_eq!(plan.scan_size(None).unwrap(), 8);
        std::fs::write(dir.join("data.idx.idx"), [0; 7]).unwrap();
        std::fs::write(dir.join("data_2.idx.idx"), [0; 9]).unwrap();
        assert_eq!(plan.scan_size(None).unwrap(), 24);
        assert_eq!(plan.scan_size(Some(&path)).unwrap(), 14);
        assert_eq!(plan.scan_size(Some(&dir.join("data_2.idx"))).unwrap(), 10);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_recording_s_size_counts_only_its_own_segments_and_indexes() {
        let dir = temp_dir("size");
        std::fs::create_dir_all(&dir).unwrap();
        for (name, len) in [
            ("GPS_2026-06-03_08.raw", 5),
            ("GPS_2026-06-03_08.raw.idx", 3),
            ("GPS_2026-06-03_08_2.raw", 4),
            ("GPS_2_2026-06-03_08.raw", 100), // another channel
            ("GPS_2026-06-03_08.disp", 50),   // the other tap
            ("GPS.raw.lock", 7),
            (DESTINATION_MARKER, 9),
            ("notes.txt", 11),
        ] {
            std::fs::write(dir.join(name), vec![b'x'; len]).unwrap();
        }
        assert_eq!(
            plan(&dir, FileRotationPolicy::Hourly).files_size().unwrap(),
            12
        );

        let single = dir.join("run.raw");
        for (name, len) in [
            ("run.raw", 2),
            ("run_2.raw", 3),
            ("run_2.raw.idx", 1),
            ("run_x.raw", 13),
            ("runner.raw", 17),
        ] {
            std::fs::write(dir.join(name), vec![b'x'; len]).unwrap();
        }
        assert_eq!(
            plan(&single, FileRotationPolicy::None)
                .files_size()
                .unwrap(),
            6
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_size_without_a_segment_plus_that_segment_is_the_whole_size() {
        let dir = temp_dir("size-split");
        std::fs::create_dir_all(&dir).unwrap();
        for (name, len) in [
            ("GPS_2026-06-03_08.raw", 5),
            ("GPS_2026-06-03_08.raw.idx", 3),
            ("GPS_2026-06-03_08_2.raw", 4),
            ("GPS_2026-06-03_08_2.raw.idx", 2),
            ("GPS_2026-06-03_08.disp", 50),
        ] {
            std::fs::write(dir.join(name), vec![b'x'; len]).unwrap();
        }
        let plan = plan(&dir, FileRotationPolicy::Hourly);
        let current = dir.join("GPS_2026-06-03_08_2.raw");
        assert_eq!(plan.files_size_except(&current).unwrap(), 8);
        assert_eq!(plan.segment_size(&current), 6);
        assert_eq!(plan.files_size().unwrap(), 14);
        assert_eq!(plan.segment_size(&dir.join("missing.raw")), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "benchmark: prints the cost of one size scan over 20,000 files"]
    fn files_size_over_twenty_thousand_files() {
        let dir = temp_dir("size-bench");
        std::fs::create_dir_all(&dir).unwrap();
        for n in 2..20_002 {
            std::fs::File::create(dir.join(format!("GPS_2026-06-03_08_{n}.raw"))).unwrap();
        }
        let plan = plan(&dir, FileRotationPolicy::Hourly);
        let started = std::time::Instant::now();
        let size = plan.files_size().unwrap();
        println!("files_size over 20000 files: {:?}", started.elapsed());
        assert_eq!(size, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn hourly_rotation_writes_one_file_per_period_with_a_marker_and_segment_locks() {
        let dir = temp_dir("hourly");
        let mut recording = start_recording(
            RawSegments::new(
                plan(&dir, FileRotationPolicy::Hourly),
                false,
                &physical::test_run(),
            ),
            crate::record::DEFAULT_QUEUE_BUDGET,
            fast(),
        );
        // Periods after now: the first file is for the hour the recording
        // started in, and rotation only moves forward from there.
        for (bytes, at) in [
            (b"A".as_slice(), local(2099, 6, 3, 8, 30)),
            (b"B", local(2099, 6, 3, 8, 45)),
            (b"C", local(2099, 6, 3, 9, 5)),
        ] {
            let (item, pos) = chunk_at(bytes, at);
            recording.try_record(item, pos);
        }
        assert!(recording.finalize().await.fault.is_none());

        assert_eq!(
            std::fs::read(dir.join("GPS_2099-06-03_h08.raw")).unwrap(),
            b"AB"
        );
        assert_eq!(
            std::fs::read(dir.join("GPS_2099-06-03_h09.raw")).unwrap(),
            b"C"
        );
        let names = names(&dir);
        assert!(names.contains(&DESTINATION_MARKER.to_owned()), "{names:?}");
        assert!(names.contains(&"GPS.raw.lock".to_owned()), "{names:?}");
        assert!(names.iter().any(|n| n.ends_with(".raw.idx.lock")));
        assert!(names
            .iter()
            .any(|n| n.ends_with(".raw.lock") && n != "GPS.raw.lock"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_clock_stepped_back_keeps_writing_the_current_file() {
        // §59: rotation only moves forward, so an earlier period never reopens
        // (and, under Overwrite, never truncates) a file already written.
        let dir = temp_dir("backwards");
        let mut recording = start_recording(
            RawSegments::new(
                plan(&dir, FileRotationPolicy::Hourly),
                false,
                &physical::test_run(),
            ),
            crate::record::DEFAULT_QUEUE_BUDGET,
            fast(),
        );
        let future = |h| local(2099, 1, 1, h, 0);
        for (bytes, at) in [(b"A".as_slice(), future(10)), (b"B", future(9))] {
            let (item, pos) = chunk_at(bytes, at);
            recording.try_record(item, pos);
        }
        assert!(recording.finalize().await.fault.is_none());
        assert_eq!(
            std::fs::read(dir.join("GPS_2099-01-01_h10.raw")).unwrap(),
            b"AB"
        );
        assert!(!dir.join("GPS_2099-01-01_h09.raw").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_size_cap_numbers_segments_and_derives_each_index_from_its_raw() {
        let dir = temp_dir("cap");
        std::fs::create_dir_all(&dir).unwrap();
        let destination = dir.join("run.raw");
        let mut p = plan(&destination, FileRotationPolicy::None);
        p.size_cap = Some(4);
        let mut recording = start_recording(
            RawSegments::new(p, true, &physical::test_run()),
            crate::record::DEFAULT_QUEUE_BUDGET,
            fast(),
        );
        for bytes in [b"AB".as_slice(), b"CD", b"EF"] {
            let (item, pos) = chunk_at(bytes, SystemTime::now());
            recording.try_record(item, pos);
        }
        assert!(recording.finalize().await.fault.is_none());
        assert_eq!(std::fs::read(dir.join("run.raw")).unwrap(), b"ABCD");
        assert_eq!(std::fs::read(dir.join("run_2.raw")).unwrap(), b"EF");
        assert!(dir.join("run.raw.idx").exists());
        assert!(dir.join("run_2.raw.idx").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rotated_sidecars_index_their_own_period_file_across_a_restart() {
        // ADR-039: a period file reopened by a restart continues its index from
        // the file's end, through the same path as a fresh one.
        let dir = temp_dir("sidecar-restart");
        let period = |at| period_key(FileRotationPolicy::Daily, at);
        let started = period(SystemTime::now());
        for bytes in [b"ABCDE".as_slice(), b"FG"] {
            let mut recording = start_recording(
                RawSegments::new(
                    plan(&dir, FileRotationPolicy::Daily),
                    true,
                    &physical::test_run(),
                ),
                crate::record::DEFAULT_QUEUE_BUDGET,
                fast(),
            );
            let (item, pos) = chunk_at(bytes, SystemTime::now());
            recording.try_record(item, pos);
            assert!(recording.finalize().await.fault.is_none());
        }
        // Across local midnight the runs belong to two periods — not this case.
        if period(SystemTime::now()) == started {
            let raw = dir.join(format!("GPS_{}.raw", started.unwrap()));
            assert_eq!(std::fs::read(&raw).unwrap(), b"ABCDEFG");
            let index = std::fs::read_to_string(super::super::file::sidecar_path(&raw)).unwrap();
            let offsets: Vec<&str> = index
                .lines()
                .map(|line| line.split(',').next().unwrap())
                .collect();
            assert_eq!(offsets, ["0", "5"]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_restart_appends_to_the_highest_segment_under_the_cap() {
        let dir = temp_dir("restart");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("run.raw"), b"full").unwrap();
        std::fs::write(dir.join("run_2.raw"), b"X").unwrap();
        let destination = dir.join("run.raw");
        let mut p = plan(&destination, FileRotationPolicy::None);
        p.size_cap = Some(4);
        let mut recording = start_recording(
            RawSegments::new(p, false, &physical::test_run()),
            crate::record::DEFAULT_QUEUE_BUDGET,
            fast(),
        );
        let (item, pos) = chunk_at(b"Y", SystemTime::now());
        recording.try_record(item, pos);
        assert!(recording.finalize().await.fault.is_none());
        assert_eq!(std::fs::read(dir.join("run.raw")).unwrap(), b"full");
        assert_eq!(std::fs::read(dir.join("run_2.raw")).unwrap(), b"XY");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// LT-9: a lone `.idx` takes its segment number, so a new segment is
    /// never opened beside an index it did not write.
    #[test]
    fn a_lone_index_takes_its_segment_number() {
        let dir = temp_dir("lone-index");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("run.raw"), b"").unwrap();
        std::fs::write(dir.join("run_2.raw"), b"").unwrap();
        std::fs::write(dir.join("run_3.raw.idx"), b"").unwrap();
        let mut numbers = existing_numbers(&dir.join("run.raw")).unwrap();
        numbers.sort_unstable();
        numbers.dedup();
        assert_eq!(numbers, [1, 2, 3]);
        let _ = std::fs::remove_dir_all(&dir);

        let dir = temp_dir("lone-base-index");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("run.raw.idx"), b"").unwrap();
        assert_eq!(existing_numbers(&dir.join("run.raw")).unwrap(), [1]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A recording whose own name ends in `.idx` is numbered as a segment,
    /// not taken for an index, so it can roll to its next file.
    #[test]
    fn a_recording_named_with_idx_is_a_segment_not_an_index() {
        let dir = temp_dir("idx-named");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("capture.idx"), b"").unwrap();
        std::fs::write(dir.join("capture_2.idx"), b"").unwrap();
        std::fs::write(dir.join("capture_3.idx.idx"), b"").unwrap();
        let mut numbers = existing_numbers(&dir.join("capture.idx")).unwrap();
        numbers.sort_unstable();
        assert_eq!(numbers, [1, 2, 3]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn refuse_over_an_existing_file_cannot_begin() {
        let dir = temp_dir("refuse");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("run.raw"), b"precious").unwrap();
        let mut p = plan(&dir.join("run.raw"), FileRotationPolicy::None);
        p.overwrite = OverwritePolicy::Refuse;
        let recording = start_recording(
            RawSegments::new(p, false, &physical::test_run()),
            crate::record::DEFAULT_QUEUE_BUDGET,
            fast(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while recording.state() != RecordingState::Faulted {
            assert!(Instant::now() < deadline, "never faulted");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(std::fs::read(dir.join("run.raw")).unwrap(), b"precious");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_never_recreates_a_vanished_folder_and_needs_its_marker() {
        // §59: after the first open, a missing folder — or one without the
        // marker, like a mount point left behind by an unplugged drive — is
        // waited for, never recreated.
        let dir = temp_dir("vanish");
        let mut planner = Planner {
            plan: plan(&dir, FileRotationPolicy::Daily),
            lock: None,
        };
        let recovery = OpenRequest {
            kind: OpenKind::Recovery,
            period: Some("2026-06-03".to_owned()),
        };
        assert!(matches!(
            planner.prepare(&recovery, &Keep::for_test()),
            Err(OpenError::Retry {
                reason: GapReason::DestinationMissing,
                ..
            })
        ));
        assert!(!dir.exists(), "recovery must not create the folder");

        std::fs::create_dir_all(&dir).unwrap(); // the mount point, empty
        assert!(matches!(
            planner.prepare(&recovery, &Keep::for_test()),
            Err(OpenError::Retry {
                reason: GapReason::DestinationMissing,
                ..
            })
        ));

        marker_id(&dir, true).unwrap(); // the drive is back
        let (path, mode, _) = planner.prepare(&recovery, &Keep::for_test()).unwrap();
        assert_eq!(path, dir.join("GPS_2026-06-03.raw"));
        assert_eq!(
            mode,
            OverwritePolicy::Refuse,
            "segments are always created new"
        );
        drop(planner);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_single_file_first_open_makes_its_folder_and_recovery_does_not() {
        // ADR-113: a first open makes the folder a single file goes in, as it
        // does a rotating recording's. Recovery still never makes one.
        let dir = temp_dir("single-parent");
        let file = dir.join("nested").join("run.raw");
        let first = OpenRequest {
            kind: OpenKind::First,
            period: None,
        };
        let recovery = OpenRequest {
            kind: OpenKind::Recovery,
            period: None,
        };

        let mut planner = Planner {
            plan: plan(&file, FileRotationPolicy::None),
            lock: None,
        };
        let (path, _, _) = planner.prepare(&first, &Keep::for_test()).unwrap();
        assert_eq!(path, file);
        assert!(file.parent().unwrap().join(DESTINATION_MARKER).is_file());
        drop(planner);
        std::fs::remove_dir_all(&dir).unwrap();

        let mut planner = Planner {
            plan: plan(&file, FileRotationPolicy::None),
            lock: None,
        };
        assert!(matches!(
            planner.prepare(&recovery, &Keep::for_test()),
            Err(OpenError::Retry {
                reason: GapReason::DestinationMissing,
                ..
            })
        ));
        assert!(!dir.exists(), "recovery must not create the folder");
    }

    // ---- gap marks in a Display recording (§56.1) ----

    use crate::core::GapReason;
    use crate::record::controller::{OpenKind, RecordItem, RecorderReport, PER_ITEM_OVERHEAD};

    fn at(second: u32) -> StreamPos {
        StreamPos {
            offset: u64::from(second),
            at: local(2026, 11, 13, 14, 2) + Duration::from_secs(u64::from(second)),
        }
    }

    fn rendered(text: &str) -> RenderedOutput {
        RenderedOutput {
            channel_id: ChannelId::new(),
            text: text.to_owned(),
            timestamp: None,
        }
    }

    fn raw_item(text: &str) -> Arc<ReceivedData> {
        chunk_at(text.as_bytes(), SystemTime::now()).0
    }

    /// Offer "AB", overflow the queue so "EF" is lost, wait for recording to
    /// resume, offer "GH" at second 12, and stop. Returns the reports and the contents of the files
    /// the recording wrote, in order.
    async fn record_across_a_gap<I: RecordItem, S: SegmentSource<I>>(
        source: S,
        make: impl Fn(&str) -> I,
        dir: &Path,
        ext: &str,
    ) -> (Vec<RecorderReport>, Vec<Vec<u8>>) {
        let budget = 2 * (2 + PER_ITEM_OVERHEAD); // room for two 2-byte items
        let mut recording = start_recording(source, budget, fast());
        recording.try_record(make("AB"), at(0));
        // A queue overflow: "EF" is offered at second 4 and lost.
        recording.try_record(make("CD"), at(2));
        recording.try_record(make("EF"), at(4)); // does not fit
        let mut reports = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !reports.iter().any(|r| {
            matches!(
                r,
                RecorderReport::SegmentOpened {
                    kind: OpenKind::Recovery,
                    ..
                }
            )
        }) {
            assert!(Instant::now() < deadline, "recording never resumed");
            reports.extend(recording.take_reports());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        recording.try_record(make("GH"), at(12));
        let finalized = recording.finalize().await;
        reports.extend(finalized.reports);
        let files = names(dir)
            .into_iter()
            .filter(|name| name.ends_with(ext))
            .map(|name| std::fs::read(dir.join(name)).unwrap())
            .collect();
        (reports, files)
    }

    fn display_source(dir: &Path, mark_gaps: bool) -> DisplaySegments {
        let mut plan = plan(&dir.join("run.disp"), FileRotationPolicy::None);
        plan.ext = ".disp".to_owned();
        DisplaySegments::new(plan, &physical::test_run()).with_gap_marks(mark_gaps)
    }

    #[tokio::test]
    async fn a_display_recording_resumes_with_a_gap_line_before_the_first_item() {
        let dir = temp_dir("gap-mark");
        std::fs::create_dir_all(&dir).unwrap();
        let (reports, files) =
            record_across_a_gap(display_source(&dir, true), rendered, &dir, ".disp").await;
        assert!(reports
            .iter()
            .any(|r| matches!(r, RecorderReport::GapClosed { start: Some(_), .. })));
        assert_eq!(files.len(), 2);
        assert_eq!(files[0], b"ABCD", "what was recorded before the gap");
        assert_eq!(
            String::from_utf8(files[1].clone()).unwrap(),
            format!(
                "\u{2039}GAP the recording queue overflowed \u{b7} {} to {} \u{b7} not \
                 recorded\u{203a}\nGH",
                crate::record::local_time(at(4).at),
                crate::record::local_time(at(12).at)
            ),
            "the line goes first in the new file, then the item recording resumed with"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_display_recording_with_marks_off_resumes_with_just_the_item() {
        let dir = temp_dir("gap-mark-off");
        std::fs::create_dir_all(&dir).unwrap();
        let (_, files) =
            record_across_a_gap(display_source(&dir, false), rendered, &dir, ".disp").await;
        assert_eq!(files, vec![b"ABCD".to_vec(), b"GH".to_vec()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_raw_recording_never_gets_a_gap_line() {
        let dir = temp_dir("gap-mark-raw");
        std::fs::create_dir_all(&dir).unwrap();
        let source = RawSegments::new(
            plan(&dir.join("run.raw"), FileRotationPolicy::None),
            false,
            &physical::test_run(),
        );
        let (reports, files) = record_across_a_gap(source, raw_item, &dir, ".raw").await;
        assert!(reports
            .iter()
            .any(|r| matches!(r, RecorderReport::GapClosed { start: Some(_), .. })));
        assert_eq!(
            files,
            vec![b"ABCD".to_vec(), b"GH".to_vec()],
            "a .raw file is exactly the bytes received"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
