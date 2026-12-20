//! File-backed implementations of the two recorders (spec §53, §54, §55, §57).
//!
//! Their file calls run on the blocking pool through the recorder's physical
//! I/O layer, so the recorder task never blocks a runtime worker (§142), and
//! a call whose task was cancelled keeps the recording's lock and its work
//! count until it returns. The [`OverwritePolicy`] is enforced atomically at enable time
//! (§55, §121): `Refuse` uses `create_new`, so an existing file is never
//! clobbered.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::core::RecordError;
use crate::display::RenderedOutput;
use crate::transport::ReceivedData;

use super::physical::{self, Keep, PhysicalFile};
use super::{DisplayRecorder, GapMark, OverwritePolicy, RawRecorder};

pub(crate) fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// Take a cross-platform advisory exclusive lock guarding a recording destination
/// (§121, ADR-014), so two recordings can never write the same file — whether two
/// channels here or a second `listener` process.
///
/// The lock is taken on a companion `<path>.lock` file, **not** the data file itself:
/// that keeps locking independent of the destination's overwrite policy (Refuse must
/// still fail atomically via the data open; Overwrite/Append must not be clobbered by
/// the lock handle), and it is taken *before* the data file is opened, so a lock
/// conflict never touches the destination. The returned **synchronous**
/// [`std::fs::File`] is the lock holder: a `std::fs::File` closes *deterministically*
/// on drop. The recorder hands it to a [`Keep`], so it is released once the recorder
/// and every file call it started have let go (so a Stop→Start can re-lock as soon
/// as nothing still writes). Returns
/// [`RecordError::DestinationInUse`] if the destination is already locked.
#[cfg(test)]
fn lock_recording_destination(path: &Path) -> Result<std::fs::File, RecordError> {
    lock_file(&lock_path(path))
}

/// [`lock_recording_destination`] as a call on its lane: opening the lock
/// file can block on a drive that stopped answering, though taking the lock
/// does not.
#[cfg(test)]
async fn lock_destination(keep: &Keep, path: &Path) -> Result<Keep, RecordError> {
    let path = path.to_path_buf();
    physical::run(keep, move |keep| {
        Ok(keep.locked(lock_recording_destination(&path)?))
    })
    .await
}

/// Take the advisory exclusive lock on `lock` itself (see
/// `lock_recording_destination`). A recording made of segments holds one such
/// lock for its whole life, so its numbered files are allocated under it (§59).
///
/// The lock file is never deleted, so it stays beside the recording after
/// the lock is released. Deleting it on release would let a second recorder
/// create and lock a fresh file while a third still held the old one (on
/// Unix a deleted file can stay locked), so two would write at once.
pub(crate) fn lock_file(lock: &Path) -> Result<std::fs::File, RecordError> {
    // `std::fs::File::try_lock` (stable since Rust 1.89) — no fs4 needed
    // for the lock; fs4 stays for the free-space readout (§56.2).
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(std::fs::TryLockError::WouldBlock) => Err(RecordError::DestinationInUse),
        Err(std::fs::TryLockError::Error(e)) => Err(RecordError::Io(e)),
    }
}

pub(crate) fn sidecar_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".idx");
    PathBuf::from(name)
}

/// What reopening an index to append found and removed (§57).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct IndexRepair {
    /// Bytes of the index to keep: its whole, increasing entries that point
    /// inside the `.raw`.
    pub keep: usize,
    /// Whole entries removed: past the end of the `.raw`, or not increasing.
    pub dropped_entries: usize,
    /// A half-written last line was removed.
    pub partial_line: bool,
    /// Bytes at the end of the `.raw` known to have no timestamp: a removed
    /// line showed where their block began.
    pub unindexed_tail: u64,
}

impl IndexRepair {
    /// What was repaired, in words; `None` when the index was whole.
    pub fn describe(&self) -> Option<String> {
        let mut parts = Vec::new();
        match self.dropped_entries {
            0 => {}
            1 => parts.push("removed 1 entry past the end of the .raw or out of order".to_owned()),
            n => parts.push(format!(
                "removed {n} entries past the end of the .raw or out of order"
            )),
        }
        if self.partial_line {
            parts.push("removed a half-written last line".to_owned());
        }
        if self.unindexed_tail > 0 {
            parts.push(format!(
                "{} bytes at the end have no timestamp",
                self.unindexed_tail
            ));
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }
}

/// Plan the repair of an index's lines against a `.raw` of `raw_len` bytes
/// (§57). The `.raw` is authoritative: the index keeps its leading run of whole
/// `<offset>,<nanos>` lines whose offsets increase and lie inside the `.raw`,
/// and everything from the first line that does not is removed.
pub(crate) fn plan_index_repair(index: &[u8], raw_len: u64) -> IndexRepair {
    let mut repair = IndexRepair::default();
    let mut last: Option<u64> = None;
    let mut pos = 0;
    let mut cut = false;
    while pos < index.len() {
        let rest = &index[pos..];
        let (line, complete) = match rest.iter().position(|&b| b == b'\n') {
            Some(end) => (&rest[..end], true),
            None => (rest, false),
        };
        let text = std::str::from_utf8(line).unwrap_or_default();
        // An offset counts only once its comma was written, so a line cut
        // inside its offset is not mistaken for a smaller one.
        let (offset, nanos) = match text.split_once(',') {
            Some((offset, nanos)) => (offset.parse::<u64>().ok(), nanos.parse::<u128>().ok()),
            None => (None, None),
        };
        let increases = offset.is_some_and(|o| o < raw_len && last.is_none_or(|l| o > l));
        if !cut && complete && nanos.is_some() && increases {
            last = offset;
            pos += line.len() + 1;
            repair.keep = pos;
            continue;
        }
        if !cut {
            cut = true;
            // The block this line timed began inside the `.raw` and lost its
            // timestamp, so the bytes from there on have none.
            if let Some(offset) = offset.filter(|_| increases) {
                repair.unindexed_tail = raw_len - offset;
            }
        }
        if complete {
            repair.dropped_entries += 1;
            pos += line.len() + 1;
        } else {
            repair.partial_line = true;
            pos = index.len();
        }
    }
    repair
}

/// How much of an index's end the repair reads first. Damage is only ever at
/// the end, so it reads backwards, quadrupling the window until it reaches a
/// whole entry it keeps — an index can be far larger than memory should hold.
const INDEX_REPAIR_WINDOW: u64 = 64 * 1024;

/// Repair the index at `index` before appending to it (§57), against the `.raw`
/// at `raw`. Returns what was repaired, in words.
async fn repair_index(
    index: &Path,
    raw: &Path,
    window: u64,
    keep: &Keep,
) -> Result<Option<String>, RecordError> {
    let repaired = physical::repair(index, raw, keep, move |file, raw_len| {
        let len = file.metadata()?.len();
        let mut window = window.max(1).min(len);
        loop {
            let start = len - window;
            let tail = physical::read_at(file, start, window as usize)?;
            // A window that starts mid-file may start mid-line: begin after the
            // first line break.
            let skip = if start == 0 {
                0
            } else {
                tail.iter()
                    .position(|&b| b == b'\n')
                    .map_or(tail.len(), |n| n + 1)
            };
            let repair = plan_index_repair(&tail[skip..], raw_len);
            if repair.keep > 0 || start == 0 {
                let keep = start + (skip + repair.keep) as u64;
                if keep < len {
                    file.set_len(keep)?;
                }
                return Ok(repair.describe());
            }
            window = window.saturating_mul(4).min(len);
        }
    })
    .await?;
    Ok(repaired.flatten())
}

fn wall_clock_nanos(time: SystemTime) -> u128 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// A checkpoint covers both files. Never flush buffered rows after a write failed.
async fn flush_pair(
    data: &mut PhysicalFile,
    index: Option<&mut PhysicalFile>,
) -> Result<(), RecordError> {
    data.flush().await?;
    if let Some(index) = index {
        index.flush().await?;
        index.confirm();
    }
    data.confirm();
    Ok(())
}

async fn finish_pair(
    path: &Path,
    data: &mut PhysicalFile,
    mut index: Option<&mut PhysicalFile>,
) -> Result<(), RecordError> {
    let result = if data.failed() || index.as_ref().is_some_and(|i| i.failed()) {
        // The controller has already reported the failed write.
        Ok(())
    } else {
        match flush_pair(data, index.as_deref_mut()).await {
            Ok(()) => return Ok(()),
            Err(error) => Err(error),
        }
    };
    let raw_error = data.rollback().await.err();
    let index_error = if let Some(index) = index {
        index.rollback().await.err()
    } else {
        None
    };
    if raw_error.is_some() || index_error.is_some() {
        return Err(std::io::Error::other(format!("recording tail uncertain at {} after rollback: data {raw_error:?}, index {index_error:?}, final flush {result:?}",path.display())).into());
    }
    result
}

/// Raw Recording to a file: byte-exact, contiguous, with an optional timestamp
/// sidecar keyed by byte offset (§53, §57). The byte stream contains received
/// payload bytes only — timestamps never interleave it (§53).
pub struct RawFileRecorder {
    file: PhysicalFile,
    /// Timestamp index: one `offset,wall_clock_nanos` line per chunk (§57).
    sidecar: Option<PhysicalFile>,
    /// Absolute offset in the destination file where the next byte lands.
    ///
    /// Absolute, not "bytes this recorder wrote", because that is what the
    /// sidecar keys on: an index into a `.raw` has to count from the start of
    /// the file the bytes actually joined. Under `AppendIfExists` those differ,
    /// and they differ silently — the `.raw` stays perfectly correct while its
    /// index points into the wrong part of it.
    stream_offset: u64,
    path: PathBuf,
    /// What reopening the index repaired, until the controller reports it.
    open_note: Option<String>,
}

impl RawFileRecorder {
    /// Create the recording (and, if `timestamps`, its sidecar), failing per the
    /// overwrite policy if the destination exists (§55).
    #[cfg(test)]
    pub async fn create(
        path: &Path,
        policy: OverwritePolicy,
        timestamps: bool,
    ) -> Result<Self, RecordError> {
        let keep = lock_destination(&Keep::for_test(), path).await?;
        let keep = lock_destination(&keep, &sidecar_path(path)).await?;
        Self::open(path, policy, timestamps, &keep).await
    }

    /// Open one segment of a recording whose lock `keep` holds (§59). The
    /// overwrite policy applies as in `create`.
    pub(crate) async fn open(
        path: &Path,
        policy: OverwritePolicy,
        timestamps: bool,
        keep: &Keep,
    ) -> Result<Self, RecordError> {
        if policy == OverwritePolicy::Overwrite {
            let (file, sidecar) = physical::replace(path, Some(timestamps), keep).await?;
            return Ok(Self {
                file,
                sidecar,
                stream_offset: 0,
                path: path.to_owned(),
                open_note: None,
            });
        }
        // A begin that fails before its `.raw` opens leaves both files as it
        // found them (ADR-101). The index opens first, so if it cannot, the
        // `.raw` is untouched. It is changed, truncated or repaired, only once
        // the `.raw` has opened, and if the `.raw` cannot open, an index this
        // begin created is removed.
        let index = sidecar_path(path);
        let mut open_note = None;
        let mut sidecar = None;
        let mut created = false;
        if timestamps {
            let (file, made) = physical::open_sidecar(&index, policy, keep).await?;
            sidecar = Some(file);
            created = made;
        }
        let file = match physical::open(path, policy, keep).await {
            Ok(file) => file,
            Err(error) => {
                if created {
                    // Closed before it is removed: a removal holds the lane,
                    // so the close queued by this drop has run by then.
                    drop(sidecar);
                    // The open's failure is the one to report; a removal
                    // that fails leaves a lone index segment numbering skips.
                    let _ = physical::remove(&index, keep).await;
                }
                return Err(error);
            }
        };
        if timestamps && !created && policy == OverwritePolicy::AppendIfExists {
            // Appending continues an index an interrupted run may have left
            // damaged; repair it against the `.raw` (§57), which opening for
            // append did not change. Repair removes only lines that were
            // already wrong. Reset the cursor and checkpoint to the repaired end.
            open_note = repair_index(&index, path, INDEX_REPAIR_WINDOW, keep).await?;
            if let Some(index) = sidecar.as_mut() {
                index.after_repair().await?;
            }
        }
        if !timestamps
            && policy == OverwritePolicy::AppendIfExists
            && physical::exists(&index, keep).await?
        {
            open_note = Some(format!(
                "it stops at byte {}, so bytes recorded now have no timestamp",
                file.opened_len()
            ));
        }
        // Start counting from wherever this recording's first byte will land,
        // which under `AppendIfExists` (§55) is the end of what is already
        // there. Taken from the opened file rather than branched on the policy:
        // a truncated or freshly created destination reports zero, so one read
        // covers all three policies and cannot disagree with the open above.
        //
        // This matters more than it looks. Append is the default, rotation
        // coerces Refuse to Append (`effective_overwrite`, §59), and rotation
        // is also the default — so restarting a recording inside its current
        // period is the ordinary path, not a corner. Counting from zero there
        // left every new index entry pointing at bytes from the previous run.
        let stream_offset = file.opened_len();
        Ok(Self {
            file,
            sidecar,
            stream_offset,
            path: path.to_path_buf(),
            open_note,
        })
    }

    /// Absolute offset one past the last byte durably offered to the file — the
    /// sidecar's key for the next chunk, and the truncation point on fault
    /// (§56.1). Both want a position in the file, not a count for this run.
    pub fn stream_offset(&self) -> u64 {
        self.stream_offset
    }
}

#[async_trait::async_trait]
impl RawRecorder for RawFileRecorder {
    async fn write_chunk(&mut self, chunk: &ReceivedData) -> Result<(), RecordError> {
        let bytes = &chunk.payload[..];
        let offset = self.stream_offset;
        // Bytes before their index line (§57). The two buffers reach the disk
        // independently, so after a crash either file can run past the other:
        // repair trims index entries past the end of the `.raw`, but cannot
        // see bytes past the last entry (a stated limit, ADR-101).
        self.file.write_all(bytes).await?;
        self.stream_offset += bytes.len() as u64;
        if let Some(sidecar) = &mut self.sidecar {
            // Key the timestamp by the offset of this chunk's first byte (§57).
            let line = format!(
                "{},{}\n",
                offset,
                wall_clock_nanos(chunk.received_at.wall_clock)
            );
            sidecar.write_all(line.as_bytes()).await?;
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), RecordError> {
        flush_pair(&mut self.file, self.sidecar.as_mut()).await
    }

    async fn finalize(&mut self) -> Result<(), RecordError> {
        finish_pair(&self.path, &mut self.file, self.sidecar.as_mut()).await
    }

    fn written_len(&self) -> u64 {
        self.stream_offset
    }

    fn file_path(&self) -> Option<&Path> {
        Some(&self.path)
    }

    fn take_open_note(&mut self) -> Option<String> {
        self.open_note.take()
    }
}

/// Display Recording to a file: appends a view's rendered text exactly as
/// produced (§54) — the pipeline's `StreamRenderer` guarantees the concatenation
/// is the exact rendered stream, so this recorder adds **nothing** (no per-chunk
/// newline; read boundaries leave no trace). Not byte-exact. Any inline Mark
/// timestamps are already spliced into `output.text`; `‹MARK …›` marker lines
/// arrive pre-framed with their own newlines.
pub struct DisplayFileRecorder {
    file: PhysicalFile,
    /// Bytes in the file, for the size cap (§59).
    len: u64,
    path: PathBuf,
    /// Whether to write a `‹GAP …›` line where recording resumed after a gap
    /// that lost bytes (§56.1).
    mark_gaps: bool,
}

impl DisplayFileRecorder {
    /// Write a `‹GAP …›` line where this recording resumed after a gap that lost
    /// bytes. Off unless asked: a bare recorder adds nothing to the rendered text.
    pub fn with_gap_marks(mut self, on: bool) -> Self {
        self.mark_gaps = on;
        self
    }

    #[cfg(test)]
    pub async fn create(path: &Path, policy: OverwritePolicy) -> Result<Self, RecordError> {
        // Lock the destination first (§121, ADR-014) — same as Raw, so a `.disp` cannot
        // be shared by two recordings either.
        let keep = lock_destination(&Keep::for_test(), path).await?;
        Self::open(path, policy, &keep).await
    }

    /// Open one segment of a recording whose lock `keep` holds (§59).
    pub(crate) async fn open(
        path: &Path,
        policy: OverwritePolicy,
        keep: &Keep,
    ) -> Result<Self, RecordError> {
        let file = physical::open(path, policy, keep).await?;
        let len = file.opened_len();
        Ok(Self {
            file,
            len,
            path: path.to_path_buf(),
            mark_gaps: false,
        })
    }
}

#[async_trait::async_trait]
impl DisplayRecorder for DisplayFileRecorder {
    async fn mark_gap(&mut self, gap: &GapMark) -> Result<(), RecordError> {
        if !self.mark_gaps {
            return Ok(());
        }
        let line = gap.display_line();
        self.file.write_all(line.as_bytes()).await?;
        self.len += line.len() as u64;
        Ok(())
    }

    async fn write_rendered(&mut self, output: &RenderedOutput) -> Result<(), RecordError> {
        self.file.write_all(output.text.as_bytes()).await?;
        self.len += output.text.len() as u64;
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), RecordError> {
        flush_pair(&mut self.file, None).await
    }

    async fn finalize(&mut self) -> Result<(), RecordError> {
        finish_pair(&self.path, &mut self.file, None).await
    }

    fn written_len(&self) -> u64 {
        self.len
    }

    fn file_path(&self) -> Option<&Path> {
        Some(&self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{ChannelId, ChunkTime};
    use crate::record::{
        start_display_recording, start_raw_recording, StreamPos, DEFAULT_QUEUE_BUDGET,
    };
    use std::sync::Arc;

    fn temp_path(tag: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!("listener-rec-{tag}-{}.bin", uuid::Uuid::new_v4()));
        path
    }

    /// Where an item sits in the stream does not matter to these tests.
    fn pos() -> StreamPos {
        StreamPos {
            offset: 0,
            at: std::time::SystemTime::now(),
        }
    }

    fn chunk(bytes: &[u8]) -> Arc<ReceivedData> {
        Arc::new(ReceivedData {
            channel_id: ChannelId::new(),
            payload: bytes.to_vec(),
            received_at: ChunkTime::now(),
        })
    }

    #[tokio::test]
    async fn p0_torn_writes_restore_joint_append_boundary() {
        for fail_index in [false, true] {
            for at_stop in [false, true] {
                let path = temp_path("torn");
                let idx = sidecar_path(&path);
                std::fs::write(&path, b"OLD").unwrap();
                std::fs::write(&idx, b"0,1\ntorn").unwrap();
                let mut raw = RawFileRecorder::open(
                    &path,
                    OverwritePolicy::AppendIfExists,
                    true,
                    &Keep::for_test(),
                )
                .await
                .unwrap();
                raw.write_chunk(&chunk(b"GOOD")).await.unwrap();
                raw.flush().await.unwrap();
                let confirmed = std::fs::read(&idx).unwrap();
                assert!(confirmed.starts_with(b"0,1\n3,"));
                raw.write_chunk(&chunk(b"UNCONFIRMED")).await.unwrap();
                if fail_index {
                    raw.sidecar.as_mut().unwrap().fail_after = Some(2);
                } else {
                    raw.file.fail_after = Some(3);
                }
                if at_stop {
                    assert!(raw.finalize().await.is_err());
                } else {
                    assert!(raw.flush().await.is_err());
                    raw.finalize().await.unwrap();
                }
                assert_eq!(std::fs::read(&path).unwrap(), b"OLDGOOD");
                assert_eq!(std::fs::read(&idx).unwrap(), confirmed);
                drop(raw);
                cleanup(&path);
            }
        }
    }

    #[tokio::test]
    async fn p0_unrecoverable_tail_is_explicit() {
        let path = temp_path("short");
        std::fs::write(&path, b"OLD").unwrap();
        let mut raw = RawFileRecorder::open(
            &path,
            OverwritePolicy::AppendIfExists,
            true,
            &Keep::for_test(),
        )
        .await
        .unwrap();
        raw.file.fail_after = Some(3);
        assert!(raw.write_chunk(&chunk(&[1; 16384])).await.is_err());
        std::fs::write(&path, b"").unwrap();
        assert!(raw
            .finalize()
            .await
            .unwrap_err()
            .to_string()
            .contains("uncertain"));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        drop(raw);
        cleanup(&path);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn p0_denied_commit_restores_old_index() {
        use std::os::windows::fs::OpenOptionsExt;
        let path = temp_path("busy");
        let idx = sidecar_path(&path);
        std::fs::write(&path, b"OLD").unwrap();
        std::fs::write(&idx, b"0,1\n").unwrap();
        let guard = std::fs::File::options()
            .read(true)
            .share_mode(3)
            .open(&path)
            .unwrap();
        for timestamps in [true, false] {
            assert!(RawFileRecorder::open(
                &path,
                OverwritePolicy::Overwrite,
                timestamps,
                &Keep::for_test()
            )
            .await
            .is_err());
            assert_eq!(std::fs::read(&path).unwrap(), b"OLD");
            assert_eq!(std::fs::read(&idx).unwrap(), b"0,1\n");
        }
        drop(guard);
        cleanup(&path);
    }

    #[tokio::test]
    async fn p0_failed_overwrite_preserves_original_bytes() {
        let path = temp_path("keep");
        std::fs::write(&path, b"ORIGINAL").unwrap();
        let idx = sidecar_path(&path);
        std::fs::create_dir(&idx).unwrap();
        for timestamps in [false, true] {
            assert!(RawFileRecorder::open(
                &path,
                OverwritePolicy::Overwrite,
                timestamps,
                &Keep::for_test()
            )
            .await
            .is_err());
            assert_eq!(std::fs::read(&path).unwrap(), b"ORIGINAL");
            assert!(idx.is_dir());
        }
        std::fs::remove_dir(idx).unwrap();
        cleanup(&path);
    }

    #[tokio::test]
    async fn p0_interrupted_replacement_blocks_reuse() {
        let path = temp_path("interrupted");
        let marker = PathBuf::from(format!("{}.wiredata-replace", path.display()));
        std::fs::create_dir(&marker).unwrap();
        std::fs::write(&path, b"ORIGINAL").unwrap();
        for mode in [OverwritePolicy::AppendIfExists, OverwritePolicy::Overwrite] {
            assert!(RawFileRecorder::open(&path, mode, true, &Keep::for_test())
                .await
                .is_err());
            assert_eq!(std::fs::read(&path).unwrap(), b"ORIGINAL");
            assert!(!sidecar_path(&path).exists());
        }
        std::fs::remove_dir(marker).unwrap();
        cleanup(&path);
    }

    #[tokio::test]
    async fn refuse_policy_does_not_clobber_an_existing_file() {
        let path = temp_path("refuse");
        tokio::fs::write(&path, b"original").await.unwrap();

        let result = RawFileRecorder::create(&path, OverwritePolicy::Refuse, false).await;
        assert!(result.is_err());
        // The existing file is untouched.
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"original");

        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn a_second_recorder_on_the_same_file_is_refused_while_the_first_is_open() {
        // §121 / ADR-014: an advisory lock stops two live recordings sharing one file.
        let path = temp_path("locked");
        let _first = RawFileRecorder::create(&path, OverwritePolicy::Overwrite, false)
            .await
            .expect("first recorder takes the lock");

        // While the first holds the file, a second open is refused as in-use.
        let second = RawFileRecorder::create(&path, OverwritePolicy::AppendIfExists, false).await;
        assert!(
            matches!(second, Err(RecordError::DestinationInUse)),
            "a second recorder must be refused while the first is open"
        );

        // After the first is dropped (lock released), the destination is free again.
        drop(_first);
        let third = RawFileRecorder::create(&path, OverwritePolicy::AppendIfExists, false).await;
        assert!(third.is_ok(), "the lock releases on drop");

        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn overwrite_policy_truncates_then_appends_policy_keeps() {
        // Overwrite replaces existing content.
        let path = temp_path("overwrite");
        tokio::fs::write(&path, b"stale-and-longer").await.unwrap();
        {
            let mut rec = RawFileRecorder::create(&path, OverwritePolicy::Overwrite, false)
                .await
                .unwrap();
            rec.write_chunk(&chunk(b"new")).await.unwrap();
            rec.finalize().await.unwrap();
        }
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"new");

        // AppendIfExists keeps existing content and adds to it.
        {
            let mut rec = RawFileRecorder::create(&path, OverwritePolicy::AppendIfExists, false)
                .await
                .unwrap();
            rec.write_chunk(&chunk(b"-more")).await.unwrap();
            rec.finalize().await.unwrap();
        }
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"new-more");

        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn raw_recording_is_byte_exact_end_to_end() {
        let path = temp_path("byte-exact");
        let recorder = RawFileRecorder::create(&path, OverwritePolicy::Overwrite, false)
            .await
            .unwrap();
        let mut recording = start_raw_recording(recorder, DEFAULT_QUEUE_BUDGET);

        // Chunk boundaries must not appear in the byte stream (§53).
        recording.try_record(chunk(b"$GPGGA,"), pos());
        recording.try_record(chunk(b"123.4*7F\r\n"), pos());
        recording.try_record(chunk(b"\x00\x01\x02"), pos());
        let _ = recording.finalize().await;

        let written = tokio::fs::read(&path).await.unwrap();
        assert_eq!(written, b"$GPGGA,123.4*7F\r\n\x00\x01\x02");

        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn raw_timestamp_sidecar_keeps_the_byte_stream_pure() {
        let path = temp_path("sidecar");
        let recorder = RawFileRecorder::create(&path, OverwritePolicy::Overwrite, true)
            .await
            .unwrap();
        let mut recording = start_raw_recording(recorder, DEFAULT_QUEUE_BUDGET);
        recording.try_record(chunk(b"AB"), pos());
        recording.try_record(chunk(b"CDE"), pos());
        let _ = recording.finalize().await;

        // Byte stream holds only payload bytes — no timestamps interleaved (§53).
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"ABCDE");
        // Sidecar has one offset-keyed line per chunk (offsets 0 and 2).
        let sidecar = tokio::fs::read_to_string(&sidecar_path(&path))
            .await
            .unwrap();
        let offsets: Vec<&str> = sidecar
            .lines()
            .map(|l| l.split(',').next().unwrap())
            .collect();
        assert_eq!(offsets, vec!["0", "2"]);

        let _ = tokio::fs::remove_file(&path).await;
        let _ = tokio::fs::remove_file(&sidecar_path(&path)).await;
    }

    /// An appended run indexes where its bytes actually landed (§55, §57).
    ///
    /// The failure this pins is silent and asymmetric: the `.raw` stays
    /// perfectly byte-exact while its index points into the previous run's
    /// bytes, so nothing looks wrong until someone trusts a timestamp. It is
    /// also the ordinary path — append is the default, and rotation (also the
    /// default) coerces Refuse to Append, so any restart inside the current
    /// period lands here.
    #[tokio::test]
    async fn an_appended_sidecar_indexes_from_the_end_of_the_existing_file() {
        let path = temp_path("sidecar-append");
        {
            let recorder = RawFileRecorder::create(&path, OverwritePolicy::Overwrite, true)
                .await
                .unwrap();
            let mut recording = start_raw_recording(recorder, DEFAULT_QUEUE_BUDGET);
            recording.try_record(chunk(b"ABCDE"), pos());
            let _ = recording.finalize().await;
        }
        {
            let recorder = RawFileRecorder::create(&path, OverwritePolicy::AppendIfExists, true)
                .await
                .unwrap();
            let mut recording = start_raw_recording(recorder, DEFAULT_QUEUE_BUDGET);
            recording.try_record(chunk(b"FG"), pos());
            recording.try_record(chunk(b"HIJ"), pos());
            let _ = recording.finalize().await;
        }

        let raw = tokio::fs::read(&path).await.unwrap();
        assert_eq!(raw, b"ABCDEFGHIJ", "the byte stream is still exact");
        let sidecar = tokio::fs::read_to_string(&sidecar_path(&path))
            .await
            .unwrap();
        let offsets: Vec<&str> = sidecar
            .lines()
            .map(|line| line.split(',').next().unwrap())
            .collect();
        assert_eq!(
            offsets,
            vec!["0", "5", "7"],
            "the second run's entries must continue from the existing length, not restart"
        );
        // Every offset names the first byte of the chunk it timed.
        for (offset, expected) in offsets.iter().zip(["A", "F", "H"]) {
            let at: usize = offset.parse().unwrap();
            assert_eq!(&raw[at..at + 1], expected.as_bytes(), "offset {offset}");
        }

        let _ = tokio::fs::remove_file(&path).await;
        let _ = tokio::fs::remove_file(&sidecar_path(&path)).await;
    }

    /// A sidecar enabled on a later run indexes the file it is joining, and
    /// says nothing about the bytes recorded before it existed.
    #[tokio::test]
    async fn a_sidecar_added_to_an_existing_recording_starts_at_that_file_s_end() {
        let path = temp_path("sidecar-late");
        {
            let recorder = RawFileRecorder::create(&path, OverwritePolicy::Overwrite, false)
                .await
                .unwrap();
            let mut recording = start_raw_recording(recorder, DEFAULT_QUEUE_BUDGET);
            recording.try_record(chunk(b"early-bytes"), pos());
            let _ = recording.finalize().await;
        }
        assert!(
            tokio::fs::metadata(&sidecar_path(&path)).await.is_err(),
            "no sidecar while timestamps were off"
        );
        {
            let recorder = RawFileRecorder::create(&path, OverwritePolicy::AppendIfExists, true)
                .await
                .unwrap();
            let mut recording = start_raw_recording(recorder, DEFAULT_QUEUE_BUDGET);
            recording.try_record(chunk(b"late"), pos());
            let _ = recording.finalize().await;
        }

        let sidecar = tokio::fs::read_to_string(&sidecar_path(&path))
            .await
            .unwrap();
        let offsets: Vec<&str> = sidecar
            .lines()
            .map(|line| line.split(',').next().unwrap())
            .collect();
        assert_eq!(
            offsets,
            vec!["11"],
            "the first timed chunk sits after the untimed bytes it followed"
        );

        let _ = tokio::fs::remove_file(&path).await;
        let _ = tokio::fs::remove_file(&sidecar_path(&path)).await;
    }

    #[tokio::test]
    async fn display_recording_writes_rendered_lines() {
        let path = temp_path("display");
        let recorder = DisplayFileRecorder::create(&path, OverwritePolicy::Overwrite)
            .await
            .unwrap();
        let mut recording = start_display_recording(recorder, DEFAULT_QUEUE_BUDGET);
        let cid = ChannelId::new();
        recording.try_record(
            RenderedOutput {
                channel_id: cid,
                text: "first".to_string(),
                timestamp: None,
            },
            pos(),
        );
        recording.try_record(
            RenderedOutput {
                channel_id: cid,
                text: "second".to_string(),
                timestamp: None,
            },
            pos(),
        );
        let _ = recording.finalize().await;

        // The recorder appends verbatim — no injected separators (ADR-018): the
        // rendered stream's own text is the file, byte for byte.
        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            "firstsecond"
        );

        let _ = tokio::fs::remove_file(&path).await;
    }

    #[test]
    fn a_whole_index_needs_no_repair() {
        let index = b"0,10\n3,20\n";
        let repair = plan_index_repair(index, 5);
        assert_eq!(
            repair,
            IndexRepair {
                keep: index.len(),
                ..IndexRepair::default()
            }
        );
        assert_eq!(repair.describe(), None);
    }

    #[test]
    fn index_entries_past_the_end_of_the_raw_are_removed() {
        // The index reached the disk ahead of the bytes it timed (§57).
        let repair = plan_index_repair(b"0,10\n3,20\n5,30\n9,40\n", 5);
        assert_eq!(repair.keep, 10);
        assert_eq!(repair.dropped_entries, 2);
        assert_eq!(
            repair.unindexed_tail, 0,
            "those blocks never reached the .raw"
        );
    }

    #[test]
    fn a_half_written_line_is_removed_and_its_block_has_no_timestamp() {
        let repair = plan_index_repair(b"0,10\n3,2", 8);
        assert_eq!(repair.keep, 5);
        assert!(repair.partial_line);
        assert_eq!(repair.unindexed_tail, 5, "the block began at offset 3 of 8");
        assert_eq!(
            repair.describe().as_deref(),
            Some("removed a half-written last line; 5 bytes at the end have no timestamp")
        );
        // Cut inside its offset, a line does not say where its block began.
        let cut = plan_index_repair(b"0,10\n3", 8);
        assert!(cut.partial_line);
        assert_eq!(cut.unindexed_tail, 0);
    }

    #[test]
    fn index_offsets_that_do_not_increase_are_removed_with_what_follows() {
        let repair = plan_index_repair(b"0,10\n3,20\n3,30\n4,40\n", 8);
        assert_eq!(repair.keep, 10);
        assert_eq!(repair.dropped_entries, 2);
    }

    #[tokio::test]
    async fn reopening_to_append_repairs_the_index_before_adding_to_it() {
        // §57: the .raw is authoritative, so the index is cut back to it and
        // the new entries continue from its end.
        let path = temp_path("repair");
        tokio::fs::write(&path, b"ABCDE").await.unwrap();
        tokio::fs::write(sidecar_path(&path), b"0,1\n3,2\n9,3\n12,4")
            .await
            .unwrap();
        let mut recorder = RawFileRecorder::open(
            &path,
            OverwritePolicy::AppendIfExists,
            true,
            &Keep::for_test(),
        )
        .await
        .unwrap();
        assert_eq!(
            recorder.take_open_note().as_deref(),
            Some(
                "removed 1 entry past the end of the .raw or out of order; removed a \
                 half-written last line"
            )
        );
        assert_eq!(recorder.take_open_note(), None, "reported once");
        recorder.write_chunk(&chunk(b"FG")).await.unwrap();
        recorder.finalize().await.unwrap();
        drop(recorder);

        let index = tokio::fs::read_to_string(sidecar_path(&path))
            .await
            .unwrap();
        let offsets: Vec<&str> = index
            .lines()
            .map(|line| line.split(',').next().unwrap())
            .collect();
        assert_eq!(offsets, ["0", "3", "5"]);
        let _ = tokio::fs::remove_file(&path).await;
        let _ = tokio::fs::remove_file(sidecar_path(&path)).await;
    }

    #[tokio::test]
    async fn the_repair_reads_back_from_the_end_until_it_finds_an_entry_to_keep() {
        // A long run of damage, read through a tiny window, still cuts the index
        // back to its last good entry without reading it all at once.
        let raw = temp_path("repair-window");
        tokio::fs::write(&raw, b"ABCDE").await.unwrap();
        let index = sidecar_path(&raw);
        let mut damaged = b"0,1\n".to_vec();
        for _ in 0..50 {
            damaged.extend_from_slice(b"9,2\n");
        }
        damaged.push(b'1');
        tokio::fs::write(&index, &damaged).await.unwrap();

        let note = repair_index(&index, &raw, 8, &Keep::for_test())
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&index).await.unwrap(), b"0,1\n");
        assert_eq!(
            note.as_deref(),
            Some(
                "removed 50 entries past the end of the .raw or out of order; removed a \
                 half-written last line"
            )
        );
        let _ = tokio::fs::remove_file(&raw).await;
        let _ = tokio::fs::remove_file(&index).await;
    }

    /// A `.raw` path no policy can open for writing, on any OS: a folder.
    fn unopenable_raw(tag: &str) -> PathBuf {
        let path = temp_path(tag);
        std::fs::create_dir(&path).unwrap();
        path
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_dir(path);
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(sidecar_path(path));
    }

    /// ADR-101: Refuse over an existing `.raw` fails, changes nothing in it,
    /// and leaves no index the begin created.
    #[tokio::test]
    async fn refuse_over_an_existing_raw_leaves_it_and_no_index() {
        let path = temp_path("refuse-pair");
        std::fs::write(&path, b"precious").unwrap();
        let result =
            RawFileRecorder::open(&path, OverwritePolicy::Refuse, true, &Keep::for_test()).await;
        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"precious");
        assert!(
            !sidecar_path(&path).exists(),
            "the index this begin created is removed"
        );
        cleanup(&path);
    }

    /// ADR-101: an overwrite whose `.raw` cannot open leaves an existing
    /// index whole, rather than truncating it for a recording never touched.
    #[tokio::test]
    async fn a_failed_overwrite_leaves_an_existing_index_as_it_was() {
        let path = unopenable_raw("overwrite-keeps-index");
        std::fs::write(sidecar_path(&path), b"0,1\n3,2\n").unwrap();
        let result =
            RawFileRecorder::open(&path, OverwritePolicy::Overwrite, true, &Keep::for_test()).await;
        assert!(result.is_err());
        assert_eq!(std::fs::read(sidecar_path(&path)).unwrap(), b"0,1\n3,2\n");
        cleanup(&path);
    }

    /// ADR-101: an append whose `.raw` cannot open leaves the index as it
    /// was, even one with a damaged end that the append would have repaired.
    #[tokio::test]
    async fn a_failed_append_leaves_the_index_as_it_was() {
        let path = unopenable_raw("append-keeps-index");
        let damaged = b"0,1\nnot an entry";
        std::fs::write(sidecar_path(&path), damaged).unwrap();
        let result = RawFileRecorder::open(
            &path,
            OverwritePolicy::AppendIfExists,
            true,
            &Keep::for_test(),
        )
        .await;
        assert!(result.is_err());
        assert!(
            sidecar_path(&path).exists(),
            "an index that was there before the begin stays"
        );
        assert_eq!(std::fs::read(sidecar_path(&path)).unwrap(), damaged);
        cleanup(&path);
    }

    /// ADR-101 (LT-9): under every policy, a begin whose `.raw` cannot open
    /// removes the index it created, so no lone `.idx` is left behind.
    #[tokio::test]
    async fn a_failed_begin_removes_the_index_it_created() {
        for policy in [
            OverwritePolicy::Refuse,
            OverwritePolicy::Overwrite,
            OverwritePolicy::AppendIfExists,
        ] {
            let path = unopenable_raw("created-index");
            let result = RawFileRecorder::open(&path, policy, true, &Keep::for_test()).await;
            assert!(result.is_err(), "{policy:?}");
            assert!(!sidecar_path(&path).exists(), "{policy:?}");
            cleanup(&path);
        }
    }

    /// LT-6: with timestamps off, an overwrite empties the `.raw`, so an
    /// index of its old bytes would describe bytes that are gone.
    #[tokio::test]
    async fn an_overwrite_without_timestamps_removes_the_stale_index() {
        let path = temp_path("overwrite-stale");
        std::fs::write(&path, b"old bytes").unwrap();
        std::fs::write(sidecar_path(&path), b"0,1\n4,2\n").unwrap();
        let mut recorder =
            RawFileRecorder::open(&path, OverwritePolicy::Overwrite, false, &Keep::for_test())
                .await
                .unwrap();
        assert_eq!(recorder.take_open_note(), None);
        drop(recorder);
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        assert!(!sidecar_path(&path).exists());
        cleanup(&path);
    }

    /// LT-6: with timestamps off, an append keeps the index — it still
    /// describes the earlier bytes — and says the new bytes have none.
    #[tokio::test]
    async fn an_append_without_timestamps_keeps_the_index_and_says_so() {
        let path = temp_path("append-untimed");
        std::fs::write(&path, b"ABCDE").unwrap();
        std::fs::write(sidecar_path(&path), b"0,1\n3,2\n").unwrap();
        let mut recorder = RawFileRecorder::open(
            &path,
            OverwritePolicy::AppendIfExists,
            false,
            &Keep::for_test(),
        )
        .await
        .unwrap();
        assert_eq!(
            recorder.take_open_note().as_deref(),
            Some("it stops at byte 5, so bytes recorded now have no timestamp")
        );
        recorder.write_chunk(&chunk(b"FG")).await.unwrap();
        recorder.finalize().await.unwrap();
        drop(recorder);
        assert_eq!(std::fs::read(&path).unwrap(), b"ABCDEFG");
        assert_eq!(std::fs::read(sidecar_path(&path)).unwrap(), b"0,1\n3,2\n");
        cleanup(&path);
    }

    /// The limit §57 states (LT-5), recorded rather than guaranteed: an index
    /// that stops short of the `.raw` with no damaged line to show where
    /// its last block ended looks whole, so the bytes past it are not
    /// reported. This proves only that repair claims nothing it cannot see.
    #[test]
    fn an_index_short_of_the_raw_with_no_damage_reports_nothing() {
        let repair = plan_index_repair(b"0,10\n3,20\n", 1000);
        assert_eq!(repair.keep, 10);
        assert_eq!(repair.unindexed_tail, 0);
        assert_eq!(repair.describe(), None);
    }
}
