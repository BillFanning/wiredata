//! Standard output and standard error, written so that a stream nobody reads
//! any more never stops a run (ADR-093).
//!
//! A pipe whose reader has ended fails every write, and so can a redirect to
//! a full disk. `println!` and `eprintln!` panic on a failed write, which ends
//! the process with an exit code no caller expects. Nothing here panics: a
//! failed write is noted, and the run says once, in its log, that the stream
//! has gone.

use std::fmt::Display;
use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

/// One of the two console streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Out,
    Err,
}

impl Stream {
    /// The stream's name in a sentence.
    pub fn name(self) -> &'static str {
        match self {
            Self::Out => "standard output",
            Self::Err => "standard error",
        }
    }
}

/// Write `line` and a newline to `stream`, ignoring a failure. For lines
/// written before a run has a [`Console`] or after it is done with one.
pub fn print(stream: Stream, line: impl Display) {
    let _ = match stream {
        Stream::Out => write_line(std::io::stdout().lock(), line),
        Stream::Err => write_line(std::io::stderr().lock(), line),
    };
}

/// `line` and a newline, flushed so that a failure shows now.
fn write_line(mut out: impl Write, line: impl Display) -> std::io::Result<()> {
    writeln!(out, "{line}")?;
    out.flush()
}

const WORKING: u8 = 0;
const LOST: u8 = 1;
const REPORTED: u8 = 2;

/// Whether writing to a stream has failed, and the first failure. Clones
/// share one record.
#[derive(Debug, Clone, Default)]
struct Watch(Arc<WatchState>);

#[derive(Debug, Default)]
struct WatchState {
    state: AtomicU8,
    first_error: OnceLock<String>,
}

impl Watch {
    fn note(&self, error: &std::io::Error) {
        let _ = self.0.first_error.set(error.to_string());
        let _ = self
            .0
            .state
            .compare_exchange(WORKING, LOST, Ordering::AcqRel, Ordering::Acquire);
    }

    /// The first failure, the first time this is asked after one.
    fn take_new(&self) -> Option<String> {
        self.0
            .state
            .compare_exchange(LOST, REPORTED, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| self.0.first_error.get().cloned().unwrap_or_default())
    }
}

/// `inner`, noting each write or flush that fails. The failure is still
/// returned, so a caller that stops on one, such as `--echo`, still does.
pub struct Watched<W> {
    inner: W,
    watch: Watch,
}

impl<W: Write> Write for Watched<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner
            .write(buf)
            .inspect_err(|error| self.watch.note(error))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner
            .flush()
            .inspect_err(|error| self.watch.note(error))
    }
}

/// The process's two console streams, and whether writing to each has
/// failed. Clones share the record.
#[derive(Debug, Clone, Default)]
pub struct Console {
    out: Watch,
    err: Watch,
}

impl Console {
    /// Standard output, watched: for the log queue and `--echo`.
    pub fn watched_stdout(&self) -> Watched<std::io::Stdout> {
        self.watched(std::io::stdout(), Stream::Out)
    }

    /// `inner` as `stream`, watched.
    pub fn watched<W: Write>(&self, inner: W, stream: Stream) -> Watched<W> {
        Watched {
            inner,
            watch: self.watch(stream).clone(),
        }
    }

    /// Write one line to standard error. Never panics; a failure is noted.
    pub fn err_line(&self, line: impl Display) {
        let mut err = self.watched(std::io::stderr().lock(), Stream::Err);
        let _ = write_line(&mut err, line);
    }

    /// Each stream whose writes have started failing since the last call,
    /// with its first failure. A stream is reported once.
    pub fn newly_lost(&self) -> Vec<(Stream, String)> {
        [Stream::Out, Stream::Err]
            .into_iter()
            .filter_map(|stream| Some((stream, self.watch(stream).take_new()?)))
            .collect()
    }

    fn watch(&self, stream: Stream) -> &Watch {
        match stream {
            Stream::Out => &self.out,
            Stream::Err => &self.err,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pipe whose reader has ended.
    struct Closed;

    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }

    #[test]
    fn a_failed_write_is_returned_and_reported_once_with_its_error() {
        let console = Console::default();
        let mut out = console.watched(Closed, Stream::Out);
        assert!(
            write_line(&mut out, "one").is_err(),
            "the caller still sees it"
        );
        assert!(write_line(&mut out, "two").is_err());

        let lost = console.newly_lost();
        assert_eq!(lost.len(), 1, "{lost:?}");
        assert_eq!(lost[0].0, Stream::Out);
        assert_eq!(
            lost[0].1,
            std::io::Error::from(std::io::ErrorKind::BrokenPipe).to_string()
        );
        assert!(console.newly_lost().is_empty(), "reported once");
    }

    #[test]
    fn the_two_streams_are_watched_apart() {
        let console = Console::default();
        let mut out = console.watched(Vec::new(), Stream::Out);
        write_line(&mut out, "fine").unwrap();
        assert_eq!(out.inner, b"fine\n");
        assert!(console.newly_lost().is_empty(), "nothing failed");

        let _ = write_line(console.watched(Closed, Stream::Err), "lost");
        let lost: Vec<Stream> = console.newly_lost().into_iter().map(|(s, _)| s).collect();
        assert_eq!(lost, [Stream::Err]);
    }

    #[test]
    fn a_clone_shares_the_record() {
        let console = Console::default();
        let _ = write_line(console.clone().watched(Closed, Stream::Out), "lost");
        assert_eq!(console.newly_lost().len(), 1);
    }
}
