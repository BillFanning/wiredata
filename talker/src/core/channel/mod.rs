mod config;
mod serial;
mod system_list;
mod udp;

pub use config::{
    describe_problems, ChannelConfig, ChannelField, ChannelProblem, CheckedInterface, DataBits,
    FlowControl, InterfaceConfig, Parity, PreparedRun, SerialConfig, StopBits, UdpConfig, UdpMode,
};
pub use serial::RTS_HIGH_UNDER_RTS_CTS;
pub(crate) use serial::WRITE_TIMEOUT;
pub(crate) use system_list::{AddressList, LocalAddress, PortList};
pub(crate) use udp::UDP_BIND_CONTEXT;

/// Stable identity of one configured channel, minted when the channel is
/// created and unchanged for its whole life (ADR-020).
///
/// Channel *slots* are positional — they shift down when a channel above is
/// removed — but a running runner thread keeps stamping the identity it was
/// started with. When that stamp was the slot index, every status and log
/// line from a runner below a removed channel was attributed to the wrong
/// row. Everything that attributes across time (the structured `channel`
/// tracing field, `TalkerStatus`) therefore carries this id; positional
/// indices remain only for "which row right now" (rendering, command
/// routing through the supervisor's slots).
///
/// Runtime-only: never persisted (profiles identify channels by position and
/// name), never reused within a process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChannelId(u64);

impl ChannelId {
    /// Mint the next process-unique id (1-based, monotonic).
    pub fn mint() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// The raw id value — what the structured `channel` tracing field carries.
    pub fn as_u64(self) -> u64 {
        self.0
    }

    /// Rebuild an id from a raw `channel` tracing-field value (the log layer's
    /// inverse of [`as_u64`](Self::as_u64)).
    pub fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

impl std::fmt::Display for ChannelId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// A serial port's six control lines (spec §4.2, ADR-070). RTS and DTR are
/// what this computer last set, since an output cannot be read back; CTS, DSR,
/// DCD and RI are read from the port.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ControlLines {
    /// None when not confirmed by the driver, or managed by flow control.
    pub rts: Option<bool>,
    /// None when not confirmed by the driver.
    pub dtr: Option<bool>,
    pub cts: bool,
    pub dsr: bool,
    pub dcd: bool,
    pub ri: bool,
}

/// A serial output line this computer sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OutputLine {
    Rts,
    Dtr,
}

impl OutputLine {
    /// The line's name as the screen shows it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Rts => "RTS",
            Self::Dtr => "DTR",
        }
    }
}

/// A live interface that can send raw bytes.
///
/// An interface is owned by a single talker thread; `Send` is required so it
/// can be moved into that thread.
pub trait Interface: Send {
    fn send(&mut self, data: &[u8]) -> anyhow::Result<()>;

    /// [`send`](Self::send), asking `stop` between the parts of a long
    /// write whether to end it there. A transport whose one send can take
    /// longer than a stop may wait, a serial port at a low baud rate, writes
    /// in parts and returns [`SendStopped`] when `stop` says so (TI-3). The
    /// default sends in one call and never asks.
    fn send_until(&mut self, data: &[u8], _stop: &mut dyn FnMut() -> bool) -> anyhow::Result<()> {
        self.send(data)
    }

    /// Prepare the live handle for a scheduled retry after a send failure.
    ///
    /// Most transient send errors can be retried on the existing handle, so
    /// the default does nothing. A transport whose failed OS handle cannot
    /// become usable again may reopen it from `current`; the runner calls this
    /// only when retry backoff permits another attempt. Returns `true` only
    /// when this call replaced the operating-system handle. An error withholds
    /// that due fire without calling [`send`](Self::send).
    fn prepare_retry(&mut self, _current: Option<&InterfaceConfig>) -> anyhow::Result<bool> {
        Ok(false)
    }

    /// Apply `next` to the existing handle when reopening would conflict with
    /// the resource it already owns. Returns `true` when applied in place;
    /// `false` asks the runner to open a replacement and swap on success.
    fn reconfigure(
        &mut self,
        _current: &InterfaceConfig,
        _next: &InterfaceConfig,
    ) -> anyhow::Result<bool> {
        Ok(false)
    }

    /// Set a serial output line on the open handle, never reopening it
    /// (ADR-070). Only a serial port has control lines.
    fn set_output(&mut self, _line: OutputLine, _high: bool) -> anyhow::Result<()> {
        anyhow::bail!("this interface has no control lines")
    }

    /// Individual driver writes that failed while applying settings.
    fn unconfirmed_outputs(&self) -> &[(OutputLine, String)] {
        &[]
    }

    /// The control lines now, or `None` when the interface has none or its
    /// handle cannot be read, such as an unplugged port.
    fn control_lines(&mut self) -> Option<ControlLines> {
        None
    }
}

/// A write that failed after the interface accepted part of the message
/// (§4.4, ADR-059). The receiver may hold that fragment, so the runner counts
/// the send as **possibly partial** rather than failed, and never resends it.
/// Attached as context to the write error, so the message reads
/// "wrote 12 of 40 bytes before the write failed: …".
#[derive(Debug)]
pub struct PartialWrite {
    /// Bytes the interface reported accepting before the error. 0 when the OS
    /// cannot say how much went, though part of the message may have gone.
    pub written: usize,
    /// The message's length.
    pub total: usize,
}

impl std::fmt::Display for PartialWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.written == 0 {
            write!(
                f,
                "the OS cannot say how much of the {} bytes went before the write failed",
                self.total
            )
        } else {
            write!(
                f,
                "wrote {} of {} bytes before the write failed",
                self.written, self.total
            )
        }
    }
}

/// A send ended partway through its message because the channel was told to
/// stop (TI-3): the receiver got the first `written` bytes of `total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendStopped {
    pub written: usize,
    pub total: usize,
}

impl std::fmt::Display for SendStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the stop came partway through the message: {} of {} bytes were sent",
            self.written, self.total
        )
    }
}

impl std::error::Error for SendStopped {}

/// Write all of `data`, keeping count of what the writer accepted (§4.4), in
/// parts of at most `part` bytes, asking `stop` before each part after the
/// first. `Ok(Some(_))` says how much was written when `stop` ended it.
pub(super) fn write_counted_until<W: std::io::Write + ?Sized>(
    writer: &mut W,
    data: &[u8],
    part: usize,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Option<SendStopped>, WriteFailure> {
    let part = part.max(1);
    let mut written = 0;
    while written < data.len() {
        if written > 0 && written % part == 0 && stop() {
            return Ok(Some(SendStopped {
                written,
                total: data.len(),
            }));
        }
        let end = data.len().min(written + part - written % part);
        match writer.write(&data[written..end]) {
            Ok(0) => {
                return Err(WriteFailure {
                    io: std::io::ErrorKind::WriteZero.into(),
                    written,
                    total: data.len(),
                })
            }
            Ok(n) => written += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(WriteFailure {
                    io: error,
                    written,
                    total: data.len(),
                })
            }
        }
    }
    Ok(None)
}

/// A failed [`write_counted_until`]: the OS error, for a transport that classifies
/// it, and how much of the message the writer accepted first.
pub(super) struct WriteFailure {
    pub io: std::io::Error,
    written: usize,
    total: usize,
}

impl WriteFailure {
    /// The error to report. A failure after part of the message was accepted
    /// carries [`PartialWrite`]; one before any byte was accepted is the bare
    /// error.
    pub fn into_error(self, context: &'static str) -> anyhow::Error {
        let Self { io, written, total } = self;
        possibly_partial(
            anyhow::Error::new(io).context(context),
            written,
            total,
            false,
        )
    }

    /// [`into_error`](Self::into_error) with `cause` in place of the OS error.
    /// `sent_unknown` marks a write the OS reports nothing of although part of
    /// it may have gone, which is possibly partial too (§4.4).
    pub fn into_error_as(
        self,
        cause: anyhow::Error,
        context: &'static str,
        sent_unknown: bool,
    ) -> anyhow::Error {
        possibly_partial(
            cause.context(context),
            self.written,
            self.total,
            sent_unknown,
        )
    }
}

fn possibly_partial(
    error: anyhow::Error,
    written: usize,
    total: usize,
    sent_unknown: bool,
) -> anyhow::Error {
    if written > 0 || sent_unknown {
        error.context(PartialWrite { written, total })
    } else {
        error
    }
}

/// A built-in interface needed its confirmed configuration to replace a failed
/// handle, but the runner did not have one. This is talker's state disagreeing
/// with itself, not an error reported by the configured link (ADR-054).
#[derive(Debug)]
pub(crate) struct MissingRetryConfiguration;

impl std::fmt::Display for MissingRetryConfiguration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("retry has no current interface configuration")
    }
}

impl std::error::Error for MissingRetryConfiguration {}

/// Change a live handle's settings in place, and never leave it holding a
/// mixture of the old and the new.
///
/// `apply_next` is tried first. If it fails, `restore` puts the previous
/// settings back. If that fails too the handle may hold some of each, so it
/// is released and `reopen` opens a fresh one with the previous settings;
/// should that fail as well, `handle` is left `None` for the interface's
/// retry to reopen. Every failure is returned as an error that says which of
/// these happened; `what` names the handle ("serial port", "UDP socket").
pub(super) fn change_or_restore<H>(
    handle: &mut Option<H>,
    what: &str,
    apply_next: impl FnOnce(&mut H) -> anyhow::Result<()>,
    restore: impl FnOnce(&mut H) -> anyhow::Result<()>,
    reopen: impl FnOnce() -> anyhow::Result<H>,
) -> anyhow::Result<()> {
    let Some(live) = handle.as_mut() else {
        anyhow::bail!("the {what} is not open");
    };
    let Err(change_err) = apply_next(live) else {
        return Ok(());
    };
    let Err(restore_err) = restore(live) else {
        return Err(change_err.context(format!(
            "applying the new {what} settings; the previous settings were restored"
        )));
    };
    // Released before the reopen: a serial port is exclusive, and a socket
    // holds its local port.
    drop(handle.take());
    match reopen() {
        Ok(fresh) => {
            *handle = Some(fresh);
            Err(change_err.context(format!(
                "applying the new {what} settings; the previous settings could not be \
                 restored in place ({restore_err:#}), so the {what} was reopened with them"
            )))
        }
        Err(reopen_err) => Err(change_err.context(format!(
            "applying the new {what} settings; the previous settings could not be \
             restored in place ({restore_err:#}), and reopening the {what} with them \
             failed ({reopen_err:#}). The {what} is closed, and nothing is sent until a \
             retry reopens it with the previous settings"
        ))),
    }
}

impl InterfaceConfig {
    /// Open the live interface described by this config.
    pub fn open(&self) -> anyhow::Result<Box<dyn Interface>> {
        match self {
            Self::Serial(c) => Ok(Box::new(serial::SerialInterface::open(c)?)),
            Self::Udp(c) => Ok(Box::new(udp::UdpInterface::open(c)?)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::UdpSocket;

    use super::*;

    /// A stand-in handle: the settings it holds, by name.
    type Fake = &'static str;

    fn fails(_: &mut Fake) -> anyhow::Result<()> {
        anyhow::bail!("the driver refused")
    }

    #[test]
    fn a_change_that_applies_keeps_the_handle() {
        let mut handle = Some("old");
        change_or_restore(
            &mut handle,
            "serial port",
            |h| {
                *h = "new";
                Ok(())
            },
            |_| unreachable!("nothing to restore"),
            || unreachable!("nothing to reopen"),
        )
        .unwrap();
        assert_eq!(handle, Some("new"));
    }

    #[test]
    fn a_refused_change_restores_the_previous_settings() {
        let mut handle = Some("old");
        let error = change_or_restore(
            &mut handle,
            "serial port",
            |h| {
                *h = "half new";
                fails(h)
            },
            |h| {
                *h = "old";
                Ok(())
            },
            || unreachable!("the restore worked"),
        )
        .unwrap_err();
        assert_eq!(handle, Some("old"));
        assert!(
            format!("{error:#}").contains("the previous settings were restored"),
            "{error:#}"
        );
    }

    #[test]
    fn a_failed_restore_reopens_with_the_previous_settings() {
        let mut handle = Some("old");
        let error = change_or_restore(
            &mut handle,
            "serial port",
            |h| {
                *h = "half new";
                fails(h)
            },
            fails,
            || Ok("old, reopened"),
        )
        .unwrap_err();
        assert_eq!(handle, Some("old, reopened"), "never the mixture");
        let text = format!("{error:#}");
        assert!(
            text.contains("so the serial port was reopened with them"),
            "{text}"
        );
    }

    #[test]
    fn a_failed_restore_and_reopen_leave_no_handle_to_send_on() {
        let mut handle = Some("old");
        let error = change_or_restore(
            &mut handle,
            "UDP socket",
            |h| {
                *h = "half new";
                fails(h)
            },
            fails,
            || anyhow::bail!("address in use"),
        )
        .unwrap_err();
        assert_eq!(handle, None, "a mixed handle must not be sent on");
        let text = format!("{error:#}");
        assert!(text.contains("The UDP socket is closed"), "{text}");
        assert!(text.contains("address in use"), "{text}");
    }

    #[test]
    fn open_udp_unicast_succeeds() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let cfg = InterfaceConfig::Udp(UdpConfig::unicast(receiver.local_addr().unwrap()));
        assert!(cfg.open().is_ok());
    }

    /// Accepts `accept` bytes, then fails every write.
    struct Stalls {
        accept: usize,
        written: Vec<u8>,
    }

    impl std::io::Write for Stalls {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            let room = self.accept - self.written.len();
            if room == 0 {
                return Err(std::io::ErrorKind::ConnectionReset.into());
            }
            // One byte at a time, as a slow link may.
            let n = data.len().min(room).min(1);
            self.written.extend_from_slice(&data[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_write_that_fails_after_some_bytes_is_possibly_partial() {
        let mut link = Stalls {
            accept: 3,
            written: Vec::new(),
        };
        let failure = write_counted_until(&mut link, b"$GPGGA", 6, &mut || false).unwrap_err();
        assert_eq!(link.written, b"$GP");
        assert_eq!(failure.io.kind(), std::io::ErrorKind::ConnectionReset);
        let error = failure.into_error("writing");
        let partial = error.downcast_ref::<PartialWrite>().unwrap();
        assert_eq!((partial.written, partial.total), (3, 6));
        assert!(
            format!("{error:#}")
                .starts_with("wrote 3 of 6 bytes before the write failed: writing: "),
            "{error:#}"
        );
    }

    #[test]
    fn a_write_that_fails_before_any_byte_is_failed() {
        let mut link = Stalls {
            accept: 0,
            written: Vec::new(),
        };
        let failure = write_counted_until(&mut link, b"$GPGGA", 6, &mut || false).unwrap_err();
        assert!(failure
            .into_error("writing")
            .downcast_ref::<PartialWrite>()
            .is_none());

        let mut link = Stalls {
            accept: 6,
            written: Vec::new(),
        };
        assert_eq!(
            write_counted_until(&mut link, b"$GPGGA", 6, &mut || false).ok(),
            Some(None)
        );
        assert_eq!(link.written, b"$GPGGA");
    }

    /// TI-3: a long write ends at a part boundary when asked, and is asked
    /// only between parts, never before the first byte or after the last.
    #[test]
    fn a_long_write_stops_between_parts() {
        let mut link = Stalls {
            accept: usize::MAX,
            written: Vec::new(),
        };
        let mut asked = 0;
        let stopped = write_counted_until(&mut link, b"0123456789", 4, &mut || {
            asked += 1;
            asked == 2
        });
        assert_eq!(
            stopped.ok(),
            Some(Some(SendStopped {
                written: 8,
                total: 10
            }))
        );
        assert_eq!(link.written, b"01234567");

        let mut asked = 0;
        let mut link = Stalls {
            accept: usize::MAX,
            written: Vec::new(),
        };
        let done = write_counted_until(&mut link, b"0123456789", 4, &mut || {
            asked += 1;
            false
        });
        assert_eq!(done.ok(), Some(None));
        assert_eq!(asked, 2, "asked before the second and third parts only");

        let mut link = Stalls {
            accept: usize::MAX,
            written: Vec::new(),
        };
        let short = write_counted_until(&mut link, b"0123", 4, &mut || panic!("one part"));
        assert_eq!(short.ok(), Some(None));
    }

    #[test]
    fn open_serial_bad_port_returns_error() {
        let cfg = InterfaceConfig::Serial(SerialConfig::new("/dev/does_not_exist_xyz"));
        assert!(cfg.open().is_err());
    }
}
