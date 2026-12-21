//! The recorder's physical file I/O (core redesign step 4).
//!
//! Every blocking file call runs on the blocking pool as one call on its
//! recorder's lane of the run (`runtime::lifecycle`), and carries into that
//! call what must outlive whatever waits for it:
//!
//! - the lane, and through it the run's units and claim, so a drive that
//!   stops answering keeps them taken, and the next call of the recorder, or
//!   of the one that replaces it, waits for this one to return;
//! - a hold on the recording's destination lock ([`Keep`]), so the lock is
//!   released only when the last physical operation on its files has
//!   returned, never while a write a cancelled task started is still running.
//!
//! Every file this opens, the lock file included, is closed as work on the
//! same lane, wherever its last owner lets go of it (see [`Handle`]).
//!
//! A future that is dropped, by a Stop that gave up or a runtime shutting
//! down, abandons only its wait: the call, its file and its lock hold stay
//! with the blocking thread until the OS call returns.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::core::RecordError;
use crate::runtime::lifecycle::{Lane, Run};

use super::OverwritePolicy;

#[cfg(test)]
type Hook = Option<Arc<dyn Fn() + Send + Sync>>;

/// An open file of a run, closed as work on its lane when dropped: by the
/// call holding the lane, or by a closer thread, never inline where it is
/// let go, which may be an async thread.
pub(crate) struct Handle {
    file: Option<std::fs::File>,
    run: Run,
    lane: Lane,
    #[cfg(test)]
    close_hook: Hook,
}

impl Handle {
    fn new(file: std::fs::File, keep: &Keep) -> Self {
        Self {
            file: Some(file),
            run: keep.0.run.clone(),
            lane: keep.0.lane,
            #[cfg(test)]
            close_hook: keep.0.close_hook.clone(),
        }
    }

    fn file(&self) -> &std::fs::File {
        self.file
            .as_ref()
            .expect("a handle holds its file until dropped")
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let Some(file) = self.file.take() else {
            return;
        };
        #[cfg(test)]
        let hook = self.close_hook.clone();
        self.run.close_on(
            self.lane,
            Box::new(move || {
                #[cfg(test)]
                if let Some(hook) = hook {
                    hook();
                }
                drop(file);
            }),
        );
    }
}

struct KeepInner {
    run: Run,
    lane: Lane,
    /// The recording's destination lock, if this recording holds one.
    _lock: Option<Handle>,
    _parent: Option<Keep>,
    /// Runs inside every blocking call before it touches a file (tests use
    /// it to hold one).
    #[cfg(test)]
    hook: Hook,
    /// Runs where a file of this recording is closed (tests use it to hold
    /// a close).
    #[cfg(test)]
    close_hook: Hook,
}

/// Where a recorder's physical calls run (its run and lane), and what they
/// keep alive until they return: its destination lock. Cheap to clone; the
/// lock is released when the recorder, its planner and every call in flight
/// have all let go.
#[derive(Clone)]
pub(crate) struct Keep(Arc<KeepInner>);

impl Keep {
    pub(super) fn owns_lock(&self, path: &Path) -> std::io::Result<bool> {
        let Some(handle) = &self.0._lock else {
            return Ok(false);
        };
        let old = handle.file();
        let current = std::fs::File::open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let (a, b) = (old.metadata()?, current.metadata()?);
            Ok(a.dev() == b.dev() && a.ino() == b.ino())
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
            };
            let key = |f: &std::fs::File| -> std::io::Result<_> {
                let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
                // SAFETY: f remains open and the output storage fits the requested structure.
                if unsafe { GetFileInformationByHandle(f.as_raw_handle(), info.as_mut_ptr()) } == 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                // SAFETY: the system call initialized the output on success.
                let i = unsafe { info.assume_init() };
                Ok((i.dwVolumeSerialNumber, i.nFileIndexHigh, i.nFileIndexLow))
            };
            Ok(key(old)? == key(&current)?)
        }
        #[cfg(not(any(unix, windows)))]
        {
            Ok(false)
        }
    }
    pub(crate) fn run(&self) -> &Run {
        &self.0.run
    }

    /// What a recorder of `run` keeps, its calls taking `lane`. Build it on
    /// the blocking thread that opened `lock`, so the lock is a [`Handle`]
    /// before anything can drop it.
    pub(crate) fn for_run(run: &Run, lane: Lane, lock: Option<std::fs::File>) -> Self {
        Self::build(
            run,
            lane,
            lock,
            None,
            #[cfg(test)]
            None,
            #[cfg(test)]
            None,
        )
    }

    fn build(
        run: &Run,
        lane: Lane,
        lock: Option<std::fs::File>,
        parent: Option<Keep>,
        #[cfg(test)] hook: Hook,
        #[cfg(test)] close_hook: Hook,
    ) -> Self {
        let mut inner = KeepInner {
            run: run.clone(),
            lane,
            _lock: None,
            _parent: parent,
            #[cfg(test)]
            hook,
            #[cfg(test)]
            close_hook,
        };
        if let Some(lock) = lock {
            inner._lock = Some(Handle {
                file: Some(lock),
                run: run.clone(),
                lane,
                #[cfg(test)]
                close_hook: inner.close_hook.clone(),
            });
        }
        Self(Arc::new(inner))
    }

    /// This keep's run and lane, with `lock` held as well.
    pub(crate) fn locked(&self, lock: std::fs::File) -> Self {
        Self::build(
            &self.0.run,
            self.0.lane,
            Some(lock),
            Some(self.clone()),
            #[cfg(test)]
            self.0.hook.clone(),
            #[cfg(test)]
            self.0.close_hook.clone(),
        )
    }

    /// A keep on the raw lane of one run all such keeps share (tests only).
    /// Sharing the lane keeps a test's files in the order production does:
    /// a recorder dropped, then opened again on the same path, finds the old
    /// lock closed, as its close and the new lock's open take turns on it.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        static SHARED: std::sync::OnceLock<Run> = std::sync::OnceLock::new();
        Self::for_run(SHARED.get_or_init(test_run), Lane::Raw, None)
    }

    #[cfg(test)]
    pub(crate) fn for_run_with_hooks(
        run: &Run,
        lane: Lane,
        lock: Option<std::fs::File>,
        hook: Hook,
        close_hook: Hook,
    ) -> Self {
        Self::build(run, lane, lock, None, hook, close_hook)
    }

    #[cfg(test)]
    pub(crate) fn with_hook(
        lock: Option<std::fs::File>,
        hook: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self::build(&test_run(), Lane::Raw, lock, None, Some(hook), None)
    }
}

/// A run from a small pool of its own, for tests that need one.
#[cfg(test)]
pub(crate) fn test_run() -> Run {
    crate::runtime::lifecycle::WorkPool::with_limit(4)
        .admit_run(crate::runtime::lifecycle::new_instance(), None, 4)
        .expect("a fresh pool has room")
}

/// Wait for `keep`'s lane, then start `op` on the blocking pool holding the
/// lane and `keep` until it returns.
async fn spawn<T, F>(keep: &Keep, op: F) -> tokio::task::JoinHandle<Result<T, RecordError>>
where
    T: Send + 'static,
    F: FnOnce(&Keep) -> Result<T, RecordError> + Send + 'static,
{
    let permit = keep.0.run.lane(keep.0.lane).await;
    let keep = keep.clone();
    #[expect(
        clippy::disallowed_methods,
        reason = "the caller awaits the handle; a panic is a RecordError there (joined)"
    )]
    let task = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if let Some(hook) = &keep.0.hook {
            hook();
        }
        let result = op(&keep);
        // Dropping the keep may release the lock; its close waits on the
        // lane, which `finish` closes here before letting go.
        drop(keep);
        permit.finish();
        result
    });
    task
}

fn joined<T>(
    joined: Result<Result<T, RecordError>, tokio::task::JoinError>,
) -> Result<T, RecordError> {
    joined.map_err(|join| {
        RecordError::Io(std::io::Error::other(format!("a file call failed: {join}")))
    })?
}

/// Wait until every file of `keep`'s lane let go before now has closed. A
/// close waiting for the lane is run by whoever holds it before letting go,
/// so once this holds the lane, nothing let go earlier is still open.
pub(crate) async fn closed(keep: &Keep) {
    // Dropped, not finished: a close queued while this holds the lane goes
    // to a closer thread, never to this async thread.
    let permit = keep.0.run.lane(keep.0.lane).await;
    // Test-only scheduling point: lets a test queue a close after this has
    // the lane and before it lets go.
    #[cfg(test)]
    if let Some(hook) = &keep.0.hook {
        hook();
    }
    drop(permit);
}

/// Run `op` on the blocking pool as one call on `keep`'s lane, holding
/// `keep`. `op` is given the keep, to wrap what it opens.
pub(crate) async fn run<T, F>(keep: &Keep, op: F) -> Result<T, RecordError>
where
    T: Send + 'static,
    F: FnOnce(&Keep) -> Result<T, RecordError> + Send + 'static,
{
    joined(spawn(keep, op).await.await)
}

fn staging(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".wiredata-replace");
    name.into()
}

fn check_replacement(path: &Path) -> std::io::Result<()> {
    let dir = staging(path);
    match std::fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(_) => Err(std::io::Error::other(format!(
            "inspect interrupted replacement at {} before recording",
            dir.display()
        ))),
    }
}

/// Stage writable handles beside the destination. The final data rename
/// commits the pair. Earlier failures restore the old index (ADR-114).
pub(crate) async fn replace(
    path: &Path,
    timestamps: Option<bool>,
    keep: &Keep,
) -> Result<(PhysicalFile, Option<PhysicalFile>), RecordError> {
    use std::fs::{self, File};
    fn stage(old: &Path, new: &Path, create: bool) -> std::io::Result<(bool, Option<File>)> {
        check_leaf(old)?;
        let previous = if old.try_exists()? {
            let meta = fs::metadata(old)?;
            if !meta.is_file() || meta.permissions().readonly() {
                return Err(std::io::Error::other(format!(
                    "cannot replace {}",
                    old.display()
                )));
            }
            File::options().write(true).open(old)?;
            Some(meta.permissions())
        } else {
            None
        };
        let exists = previous.is_some();
        let file = if create {
            let file = File::create_new(new)?;
            if let Some(permissions) = previous {
                file.set_permissions(permissions)?;
            }
            Some(file)
        } else {
            None
        };
        Ok((exists, file))
    }
    let path = path.to_owned();
    run(keep, move |keep| {
        let index = super::file::sidecar_path(&path);
        let dir = staging(&path);
        let data = dir.join("new-data");
        let new_index = dir.join("new-index");
        let backup = dir.join("old-index");
        check_replacement(&path)?;
        fs::create_dir(&dir)?;
        let mut saved = false;
        let mut installed = false;
        let result = (|| -> std::io::Result<_> {
            let (_, raw) = stage(&path, &data, true)?;
            let raw = raw.ok_or_else(|| std::io::Error::other("missing staged data"))?;
            let mut idx = None;
            if let Some(enabled) = timestamps {
                let (exists, file) = stage(&index, &new_index, enabled)?;
                if exists {
                    fs::rename(&index, &backup)?;
                    saved = true;
                }
                if file.is_some() {
                    fs::rename(&new_index, &index)?;
                    installed = true;
                }
                idx = file;
            }
            fs::rename(&data, &path)?;
            Ok((raw, idx))
        })();
        if let Err(cause) = &result {
            let restore = if saved {
                fs::rename(&backup, &index)
            } else if installed {
                fs::remove_file(&index)
            } else {
                Ok(())
            };
            if let Err(error) = restore {
                return Err(std::io::Error::other(format!(
                    "{cause}; index restore failed: {error}; recover from {}",
                    dir.display()
                ))
                .into());
            }
        }
        for file in [&data, &new_index, &backup] {
            if let Err(error) = fs::remove_file(file) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(?file,%error,"replacement cleanup failed");
                }
            }
        }
        if let Err(error) = fs::remove_dir(&dir) {
            tracing::warn!(?dir,%error,"inspect replacement directory");
        }
        let (raw, idx) = result?;
        let wrap = |file: File| PhysicalFile {
            #[cfg(test)]
            fail_after: None,
            watch_names: watch_names(&file),
            file: Arc::new(Handle::new(file, keep)),
            buf: Vec::with_capacity(BUFFER),
            len: 0,
            confirmed: 0,
            failed: false,
            keep: keep.clone(),
            pending: None,
        };
        Ok((wrap(raw), idx.map(wrap)))
    })
    .await
}

/// Open a recording destination, enforcing the overwrite policy (§55, §121).
///
/// `Refuse` opens with `create_new`, which fails atomically with
/// `AlreadyExists` if the file is present, so no existing file is touched.
/// `Overwrite` truncates; `AppendIfExists` appends.
pub(crate) async fn open(
    path: &Path,
    policy: OverwritePolicy,
    keep: &Keep,
) -> Result<PhysicalFile, RecordError> {
    if policy == OverwritePolicy::Overwrite {
        return Ok(replace(path, None, keep).await?.0);
    }
    let path: PathBuf = path.to_path_buf();
    let (file, len, watch_names) = run(keep, move |keep| {
        check_replacement(&path)?;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true);
        // Windows append-only handles deny set_len during rollback. Under
        // exclusive ownership a writable handle can seek to the same end.
        if policy == OverwritePolicy::Refuse {
            opts.create_new(true);
        } else {
            opts.create(true);
        }
        let mut file = opts.open(&path)?;
        let len = file.seek(SeekFrom::End(0))?;
        let watch_names = watch_names(&file);
        Ok((Handle::new(file, keep), len, watch_names))
    })
    .await?;
    Ok(PhysicalFile {
        file: Arc::new(file),
        buf: Vec::with_capacity(BUFFER),
        len,
        confirmed: len,
        failed: false,
        keep: keep.clone(),
        pending: None,
        #[cfg(test)]
        fail_after: None,
        watch_names,
    })
}

/// Open a recording's timestamp index before its `.raw` (§57, ADR-101), and
/// say whether this call created it. Overwrite uses a staged pair.
pub(crate) async fn open_sidecar(
    path: &Path,
    policy: OverwritePolicy,
    keep: &Keep,
) -> Result<(PhysicalFile, bool), RecordError> {
    let path: PathBuf = path.to_path_buf();
    let (file, len, created, watch_names) = run(keep, move |keep| {
        check_replacement(&path)?;
        if let Some(raw) = path.file_stem() {
            check_replacement(&path.with_file_name(raw))?;
        }
        let mut new = std::fs::OpenOptions::new();
        new.write(true).create_new(true);
        let (mut file, created) = match new.open(&path) {
            Ok(file) => (file, true),
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists
                    && policy != OverwritePolicy::Refuse =>
            {
                let file = std::fs::OpenOptions::new().write(true).open(&path)?;
                (file, false)
            }
            Err(error) => return Err(error.into()),
        };
        let len = file.seek(SeekFrom::End(0))?;
        let watch_names = watch_names(&file);
        Ok((Handle::new(file, keep), len, created, watch_names))
    })
    .await?;
    Ok((
        PhysicalFile {
            file: Arc::new(file),
            buf: Vec::with_capacity(BUFFER),
            len,
            confirmed: len,
            failed: false,
            keep: keep.clone(),
            pending: None,
            #[cfg(test)]
            fail_after: None,
            watch_names,
        },
        created,
    ))
}

/// Remove the file at `path`, if it is there.
pub(crate) async fn remove(path: &Path, keep: &Keep) -> Result<(), RecordError> {
    let path: PathBuf = path.to_path_buf();
    run(keep, move |_| match std::fs::remove_file(&path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    })
    .await
}

/// Whether a file is at `path`.
pub(crate) async fn exists(path: &Path, keep: &Keep) -> Result<bool, RecordError> {
    let path: PathBuf = path.to_path_buf();
    run(keep, move |_| Ok(path.try_exists()?)).await
}

/// How much is gathered before it is written, as `tokio::io::BufWriter` did.
const BUFFER: usize = 8 * 1024;

/// A recording file opened for writing, buffered. Its writes are calls on
/// its lane, holding the lock (see the module docs), made one at a time in
/// the order asked: a write whose waiter was cancelled still runs, and the
/// next one waits for it, so the bytes land in order.
pub(crate) struct PhysicalFile {
    file: Arc<Handle>,
    /// Gathered bytes, never more than [`BUFFER`].
    buf: Vec<u8>,
    /// Absolute end of completed writes and the last joint flush.
    len: u64,
    confirmed: u64,
    /// Set before awaiting a physical write, cleared only on success.
    failed: bool,
    keep: Keep,
    /// The write in flight, kept until it has returned: one whose waiter
    /// was cancelled is still settled before the next is started.
    pending: Option<tokio::task::JoinHandle<Result<(), RecordError>>>,
    /// Whether each write checks that the file still has a name, so bytes
    /// written after it was deleted fail rather than vanish (ADR-110).
    watch_names: bool,
    #[cfg(test)]
    pub(super) fail_after: Option<usize>,
}

/// Whether to watch an opened `file` for deletion (ADR-110). A file system
/// that cannot say, or says a file just opened has no name, is not watched,
/// so it cannot make every write fail.
fn watch_names(file: &std::fs::File) -> bool {
    has_name(file).unwrap_or(false)
}

/// Whether the open `file` still has a name, so what is written to it can be
/// read back (ADR-110). Unix counts its links; Windows also reports a
/// delete in progress.
#[cfg(unix)]
fn has_name(file: &std::fs::File) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.metadata()?.nlink() > 0)
}

/// Companion locks require one unambiguous leaf name.
pub(crate) fn check_leaf(path: &Path) -> std::io::Result<()> {
    let invalid = || std::io::Error::other(format!("unsafe recording alias {}", path.display()));
    if let Some(name) = path.file_name() {
        let name = name.to_string_lossy();
        if name.to_ascii_lowercase().ends_with(".lock")
            || (cfg!(windows) && (name.ends_with(['.', ' ']) || name.contains(':')))
        {
            return Err(invalid());
        }
    }
    let meta = match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    if meta.is_symlink() {
        return Err(invalid());
    }
    if meta.is_file() {
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
            return Err(invalid());
        }
        #[cfg(windows)]
        if link_info(&std::fs::File::open(path)?)?.0 != 1
            || !path
                .canonicalize()?
                .file_name()
                .zip(path.file_name())
                .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            return Err(invalid());
        }
    }
    Ok(())
}

#[cfg(windows)]
fn has_name(file: &std::fs::File) -> std::io::Result<bool> {
    let (links, deleted) = link_info(file)?;
    Ok(links > 0 && !deleted)
}

#[cfg(windows)]
fn link_info(file: &std::fs::File) -> std::io::Result<(u32, bool)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileStandardInfo, GetFileInformationByHandleEx, FILE_STANDARD_INFO,
    };
    let mut info = std::mem::MaybeUninit::<FILE_STANDARD_INFO>::zeroed();
    // SAFETY: `file` owns a valid handle for the call, and `info` is
    // writable for exactly the size passed.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            info.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so it filled `info`.
    let info = unsafe { info.assume_init() };
    Ok((info.NumberOfLinks, info.DeletePending != 0))
}

#[cfg(not(any(unix, windows)))]
fn has_name(_: &std::fs::File) -> std::io::Result<bool> {
    Err(std::io::Error::other("no way to ask on this system"))
}

impl PhysicalFile {
    /// The file's length when it was opened.
    pub(crate) fn opened_len(&self) -> u64 {
        self.len
    }

    pub(super) async fn after_repair(&mut self) -> Result<(), RecordError> {
        let file = self.file.clone();
        self.len = run(&self.keep, move |_| {
            Ok(file.file().seek(SeekFrom::End(0))?)
        })
        .await?;
        self.confirm();
        Ok(())
    }

    pub(super) fn confirm(&mut self) {
        self.confirmed = self.len;
    }

    pub(super) fn failed(&self) -> bool {
        self.failed
    }

    /// Terminal cleanup only. Never extend a shortened file with zeroes.
    pub(super) async fn rollback(&mut self) -> Result<(), RecordError> {
        self.buf.clear();
        let _ = self.settle().await;
        let end = self.confirmed;
        let file = self.file.clone();
        let watch = self.watch_names;
        run(&self.keep, move |_| {
            let file = file.file();
            let len = file.metadata()?.len();
            if len > end {
                file.set_len(end)?;
            }
            if file.metadata()?.len() != end || (watch && !has_name(file)?) {
                return Err(
                    std::io::Error::other(format!("cannot verify confirmed length {end}")).into(),
                );
            }
            Ok(())
        })
        .await
    }

    /// Gather `bytes`, as `tokio::io::BufWriter` does: what has gathered is
    /// written first if `bytes` would not fit, and `bytes` as large as the
    /// buffer go straight to the file.
    pub(crate) async fn write_all(&mut self, bytes: &[u8]) -> Result<(), RecordError> {
        if self.buf.len() + bytes.len() > BUFFER {
            self.flush().await?;
        }
        if bytes.len() >= BUFFER {
            self.write(bytes.to_vec()).await
        } else {
            self.buf.extend_from_slice(bytes);
            Ok(())
        }
    }

    /// Write everything gathered.
    pub(crate) async fn flush(&mut self) -> Result<(), RecordError> {
        self.settle().await?;
        if self.buf.is_empty() {
            return Ok(());
        }
        let bytes = std::mem::replace(&mut self.buf, Vec::with_capacity(BUFFER));
        self.write(bytes).await
    }

    /// Write `bytes` after any write still in flight.
    async fn write(&mut self, bytes: Vec<u8>) -> Result<(), RecordError> {
        self.settle().await?;
        let file = Arc::clone(&self.file);
        self.failed = true;
        let count = bytes.len() as u64;
        let watch_names = self.watch_names;
        #[cfg(test)]
        let fail_after = self.fail_after.take();
        self.pending = Some(
            spawn(&self.keep, move |_| {
                let mut file = file.file();
                #[cfg(test)]
                if let Some(limit) = fail_after {
                    file.write_all(&bytes[..limit])?;
                    return Err(std::io::Error::other("injected partial write").into());
                }
                file.write_all(&bytes)?;
                // Checked after each write, so every byte that landed in a
                // deleted file is in a write that failed (ADR-110). A check
                // that cannot answer is no reason to fail the write.
                if watch_names && has_name(file).ok() == Some(false) {
                    return Err(std::io::Error::other(
                        "the file was deleted while it was being recorded",
                    )
                    .into());
                }
                Ok(())
            })
            .await,
        );
        self.settle().await?;
        self.len += count;
        self.failed = false;
        Ok(())
    }

    /// Wait for the write in flight, if any, and report how it went. A
    /// cancelled wait leaves it pending, for the next call to settle.
    async fn settle(&mut self) -> Result<(), RecordError> {
        let Some(pending) = self.pending.as_mut() else {
            return Ok(());
        };
        let result = pending.await;
        self.pending = None;
        joined(result)
    }
}

/// Read the last `window` bytes of the file at `path` and, if `cut` says so,
/// cut it there; the repair of an index (§57) runs as one blocking call.
pub(crate) async fn repair<T, F>(
    path: &Path,
    raw: &Path,
    keep: &Keep,
    plan: F,
) -> Result<Option<T>, RecordError>
where
    T: Send + 'static,
    F: FnOnce(&mut std::fs::File, u64) -> Result<T, RecordError> + Send + 'static,
{
    let (path, raw) = (path.to_path_buf(), raw.to_path_buf());
    run(keep, move |_| {
        let mut file = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let raw_len = match std::fs::metadata(&raw) {
            Ok(meta) => meta.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        plan(&mut file, raw_len).map(Some)
    })
    .await
}

/// Read `len` bytes from `start` of `file`.
pub(crate) fn read_at(
    file: &mut std::fs::File,
    start: u64,
    len: usize,
) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![0; len];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::file::lock_file;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    fn temp(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("listener-physical-{tag}-{}", uuid::Uuid::new_v4()))
    }

    /// A hook that, once `hold` is set, says it entered and waits for leave.
    fn holding_hook(
        hold: Arc<AtomicBool>,
    ) -> (
        Arc<dyn Fn() + Send + Sync>,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (leave_tx, leave_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = Mutex::new(entered_tx);
        let leave_rx = Mutex::new(leave_rx);
        let hook = Arc::new(move || {
            if hold.load(Ordering::Acquire) {
                let _ = entered_tx.lock().unwrap().send(());
                let _ = leave_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(30));
            }
        });
        (hook, entered_rx, leave_tx)
    }

    /// The case behind this module: a write whose task was cancelled keeps
    /// the destination locked and its work counted until the OS call returns,
    /// even after the recorder and every other hold are gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_write_keeps_the_lock_and_its_count_until_it_returns() {
        let path = temp("cancelled");
        let lock_path = temp("cancelled-lock");
        let hold = Arc::new(AtomicBool::new(false));
        let (hook, entered, leave) = holding_hook(Arc::clone(&hold));
        let (pool, run) = reserved(4);
        let keep = Keep::for_run_with_hooks(
            &run,
            Lane::Raw,
            Some(lock_file(&lock_path).unwrap()),
            Some(hook),
            None,
        );
        let mut file = open(&path, OverwritePolicy::Overwrite, &keep)
            .await
            .unwrap();
        drop((keep, run));

        hold.store(true, Ordering::Release);
        let writer = tokio::spawn(async move {
            file.write_all(b"held").await.unwrap();
            file.flush().await
        });
        tokio::task::spawn_blocking(move || entered.recv().unwrap())
            .await
            .unwrap();
        writer.abort();
        assert!(writer.await.is_err(), "the waiting task was cancelled");

        assert_eq!(pool.units_taken(), 4, "the blocked write holds the run");
        assert!(
            matches!(lock_file(&lock_path), Err(RecordError::DestinationInUse)),
            "the lock was released while the write was still running"
        );

        leave.send(()).unwrap();
        let released = async {
            while lock_file(&lock_path).is_err() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), released)
            .await
            .expect("the lock was released once the write returned");
        assert_eq!(std::fs::read(&path).unwrap(), b"held");
        tokio::time::timeout(Duration::from_secs(5), async {
            while pool.units_taken() != 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the run's units returned once the file closed");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&lock_path);
    }

    /// A cancelled flush still runs; a later write on the same file must not
    /// pass it. (Codex's reproducer, 2110Z.)

    #[tokio::test(flavor = "multi_thread")]
    async fn cancelled_flush_cannot_be_overtaken_when_the_writer_is_reused() {
        let path = temp("reuse-cancelled");
        let hold = Arc::new(AtomicBool::new(false));
        let (hook, entered, leave) = holding_hook(Arc::clone(&hold));
        let keep = Keep::with_hook(None, hook);
        let mut file = open(&path, OverwritePolicy::Overwrite, &keep)
            .await
            .unwrap();
        file.write_all(b"first").await.unwrap();
        hold.store(true, Ordering::Release);
        let entered = tokio::task::spawn_blocking(move || entered.recv().unwrap());
        tokio::select! {
            result = file.flush() => panic!("held write unexpectedly completed: {result:?}"),
            result = entered => result.unwrap(),
        }
        // Dropping the flush future releases its mutable borrow, but its
        // blocking write has not returned. A later write must not pass it.
        hold.store(false, Ordering::Release);
        // Let the held write return a little later, while the next flush
        // waits for it (it would otherwise wait out the hook's timeout).
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            let _ = leave.send(());
        });
        file.write_all(b"second").await.unwrap();
        file.flush().await.unwrap();
        releaser.join().unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while std::fs::metadata(&path).unwrap().len() != 11 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        drop(file);
        drop(keep);
        let _ = std::fs::remove_file(&path);
        assert_eq!(bytes, b"firstsecond");
    }

    /// Counts the calls inside a hook, and holds them while told to.
    struct Gate {
        entered: AtomicUsize,
        active: AtomicUsize,
        most: AtomicUsize,
        hold: AtomicBool,
        released: (Mutex<bool>, std::sync::Condvar),
        thread: Mutex<Option<std::thread::ThreadId>>,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entered: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                most: AtomicUsize::new(0),
                hold: AtomicBool::new(false),
                released: (Mutex::new(false), std::sync::Condvar::new()),
                thread: Mutex::new(None),
            })
        }

        fn hook(self: &Arc<Self>) -> Hook {
            let gate = Arc::clone(self);
            Some(Arc::new(move || {
                let now = gate.active.fetch_add(1, Ordering::AcqRel) + 1;
                gate.most.fetch_max(now, Ordering::AcqRel);
                *gate.thread.lock().unwrap() = Some(std::thread::current().id());
                gate.entered.fetch_add(1, Ordering::AcqRel);
                if gate.hold.load(Ordering::Acquire) {
                    let (lock, cvar) = &gate.released;
                    let released = lock.lock().unwrap();
                    let _ = cvar
                        .wait_timeout_while(released, Duration::from_secs(30), |r| !*r)
                        .unwrap();
                }
                gate.active.fetch_sub(1, Ordering::AcqRel);
            }))
        }

        fn release(&self) {
            let (lock, cvar) = &self.released;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }

        fn entered(&self) -> usize {
            self.entered.load(Ordering::Acquire)
        }

        /// Releases the gate when dropped, so a failing test does not leave
        /// a held call waiting out its timeout.
        fn on_exit(self: &Arc<Self>) -> impl Drop {
            struct Release(Arc<Gate>);
            impl Drop for Release {
                fn drop(&mut self) {
                    self.0.release();
                }
            }
            Release(Arc::clone(self))
        }

        async fn until_entered(&self, n: usize) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while self.entered() < n {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .expect("the call entered");
        }
    }

    fn reserved(units: u32) -> (crate::runtime::lifecycle::WorkPool, Run) {
        let pool = crate::runtime::lifecycle::WorkPool::with_limit(units as usize);
        let run = pool.admit_run(1, None, units).unwrap();
        (pool, run)
    }

    /// Reservations, correction 1: a recorder replaced after a cancelled
    /// call (a re-arm, or the next segment's recorder) takes the run's lane,
    /// so its first call cannot enter while the old one is still inside.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replaced_recorder_waits_for_the_cancelled_call_of_the_one_before() {
        let (_pool, run) = reserved(4);
        let gate = Gate::new();
        let _release = gate.on_exit();
        let old = Keep::for_run_with_hooks(&run, Lane::Raw, None, gate.hook(), None);
        let new = Keep::for_run_with_hooks(&run, Lane::Raw, None, gate.hook(), None);
        gate.hold.store(true, Ordering::Release);
        let cancelled = tokio::spawn(async move { super::run(&old, |_| Ok(())).await });
        gate.until_entered(1).await;
        cancelled.abort();
        let _ = cancelled.await;

        gate.hold.store(false, Ordering::Release);
        let next = tokio::spawn(async move { super::run(&new, |_| Ok(())).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            gate.entered(),
            1,
            "the new recorder's call entered while the cancelled one was inside"
        );
        gate.release();
        tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .expect("the new call ran once the old one returned")
            .unwrap()
            .unwrap();
        assert_eq!(gate.most.load(Ordering::Acquire), 1);
    }

    /// Reservations: a call keeps its run's units until it returns, after
    /// its waiter, its recorder and the coordinator have all let go.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_holds_its_run_until_it_returns() {
        let (pool, run) = reserved(3);
        let gate = Gate::new();
        let _release = gate.on_exit();
        let keep = Keep::for_run_with_hooks(&run, Lane::Raw, None, gate.hook(), None);
        gate.hold.store(true, Ordering::Release);
        let call = {
            let keep = keep.clone();
            tokio::spawn(async move { super::run(&keep, |_| Ok(())).await })
        };
        gate.until_entered(1).await;
        call.abort();
        let _ = call.await;
        drop((keep, run));
        assert_eq!(pool.units_taken(), 3, "the call inside still holds the run");
        gate.release();
        tokio::time::timeout(Duration::from_secs(5), async {
            while pool.units_taken() != 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the units returned when the call did");
    }

    /// Reservations, row 6: dropping a recording file closes it as counted
    /// work on its lane, off the async thread. A close stuck on a drive then
    /// holds the run's units and blocks nothing else. Run on a one-thread
    /// runtime, so a close made inline would hold up the async thread.
    #[test]
    fn a_dropped_file_closes_in_counted_work_off_the_async_thread() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let path = temp("close");
            let (pool, run) = reserved(3);
            let gate = Gate::new();
            let _release = gate.on_exit();
            let keep = Keep::for_run_with_hooks(&run, Lane::Raw, None, None, gate.hook());
            let file = open(&path, OverwritePolicy::Overwrite, &keep)
                .await
                .unwrap();
            let async_thread = std::thread::current().id();
            gate.hold.store(true, Ordering::Release);
            let releaser = {
                let gate = Arc::clone(&gate);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(400));
                    gate.release();
                })
            };
            // The gate holds the close for 400 ms, so a close made here would
            // hold up the drop at least that long.
            let dropping = std::time::Instant::now();
            drop((file, keep, run));
            assert!(
                dropping.elapsed() < Duration::from_millis(300),
                "the async thread was blocked by the close"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(gate.entered(), 1, "the file was not closed in counted work");
            assert_ne!(
                *gate.thread.lock().unwrap(),
                Some(async_thread),
                "the file was closed on the async thread"
            );
            assert_eq!(pool.units_taken(), 3, "a close in progress holds the run");
            releaser.join().unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while pool.units_taken() != 0 {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .expect("the units returned when the close did");
            let _ = std::fs::remove_file(&path);
        });
    }

    /// Inject the legal interleaving where a different recorder generation
    /// lets go of a file after the completion barrier acquires the run's
    /// shared lane. The barrier must not execute that late close on its
    /// async caller. The hook above only makes this scheduling window exact.
    #[test]
    fn a_close_enqueued_during_the_barrier_stays_off_the_async_thread() {
        let path = temp("barrier-close");
        let (_pool, run) = reserved(3);
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let (queued_tx, queued_rx) = std::sync::mpsc::channel();
        let queued_rx = Mutex::new(queued_rx);
        let after_acquisition = Arc::new(move || {
            acquired_tx.send(()).unwrap();
            queued_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .expect("the concurrent drop queued its close");
        });
        let (closed_tx, closed_rx) = std::sync::mpsc::channel();
        let on_close = Arc::new(move || {
            closed_tx.send(std::thread::current().id()).unwrap();
        });
        let keep = Keep::for_run_with_hooks(
            &run,
            Lane::Raw,
            None,
            Some(after_acquisition),
            Some(on_close),
        );
        // Construct directly so only the completion barrier uses the
        // scheduling hook; an ordinary physical open would use it too.
        let file = Handle::new(std::fs::File::create(&path).unwrap(), &keep);
        let concurrent_drop = std::thread::spawn(move || {
            acquired_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("the barrier acquired its lane");
            drop(file);
            queued_tx.send(()).unwrap();
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let async_thread = std::thread::current().id();
        runtime.block_on(closed(&keep));
        concurrent_drop.join().unwrap();
        let close_thread = closed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the queued close ran");
        runtime.block_on(closed(&Keep::for_run(&run, Lane::Raw, None)));
        let _ = std::fs::remove_file(&path);
        assert_ne!(
            close_thread, async_thread,
            "a completion barrier ran a concurrently queued close on its async thread"
        );
    }

    #[tokio::test]
    async fn writes_gather_until_flushed_or_the_buffer_fills() {
        let path = temp("gather");
        let keep = Keep::for_test();
        let mut file = open(&path, OverwritePolicy::Overwrite, &keep)
            .await
            .unwrap();
        file.write_all(b"abc").await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        file.write_all(&vec![b'x'; BUFFER]).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap().len(), BUFFER + 3);
        assert!(
            file.buf.is_empty(),
            "a write as large as the buffer is not gathered"
        );
        file.write_all(b"z").await.unwrap();
        file.flush().await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap().len(), BUFFER + 4);
        file.write_all(&vec![b'y'; BUFFER - 1]).await.unwrap();
        file.write_all(b"yy").await.unwrap();
        assert!(
            file.buf.len() <= BUFFER,
            "gathering never passes the buffer"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// A recording file deleted while it is open still takes writes, on
    /// Linux and on Windows alike, into a file no one can reach: the first
    /// write after the deletion fails instead (ADR-110).
    #[tokio::test]
    async fn a_write_after_the_file_was_deleted_fails() {
        let path = temp("deleted");
        let keep = Keep::for_test();
        let mut file = open(&path, OverwritePolicy::Overwrite, &keep)
            .await
            .unwrap();
        assert!(file.watch_names, "a file just opened has a name");
        file.write_all(b"kept").await.unwrap();
        file.flush().await.unwrap();
        std::fs::remove_file(&path).expect("an open recording can be deleted");
        file.write_all(b"lost").await.unwrap();
        let flushed = file.flush().await;
        assert!(
            matches!(&flushed, Err(RecordError::Io(e)) if e.to_string().contains("deleted")),
            "the write after the deletion fails: {flushed:?}"
        );
    }

    #[tokio::test]
    async fn open_reports_the_length_an_append_starts_from() {
        let path = temp("append");
        std::fs::write(&path, b"12345").unwrap();
        let keep = Keep::for_test();
        let file = open(&path, OverwritePolicy::AppendIfExists, &keep)
            .await
            .unwrap();
        assert_eq!(file.opened_len(), 5);
        let refused = open(&path, OverwritePolicy::Refuse, &keep).await;
        assert!(
            matches!(refused, Err(RecordError::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists)
        );
        let _ = std::fs::remove_file(&path);
    }
}
