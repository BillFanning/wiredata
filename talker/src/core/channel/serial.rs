use anyhow::Context;

use super::config::{DataBits, FlowControl, InterfaceConfig, Parity, SerialConfig, StopBits};
use super::{
    change_or_restore, write_counted_until, ControlLines, Interface, MissingRetryConfiguration,
    OutputLine, WriteFailure,
};

/// Whether RTS is known to be high under RTS/CTS flow control. serialport on
/// Windows opens such a port with RTS switched on and leaves it on, so the
/// level is known; on Linux and macOS the driver raises and lowers it to pace
/// the sender. Listener's transport states the same fact (listener ADR-073).
pub const RTS_HIGH_UNDER_RTS_CTS: bool = cfg!(windows);

/// RTS and DTR as this computer last set them: from the profile at open
/// (ADR-070), then from a click. RTS is `None` while RTS/CTS flow control
/// sets it.
type Outputs = (Option<bool>, bool);

/// How long one serial write call may make no progress, on flow control or a
/// full driver buffer, before it fails as timed out. It does not limit a
/// whole message: a long one is written in parts (see [`write_part`]), and a
/// stop is checked between them.
pub(crate) const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// The bytes one write call takes: about 100 ms on the wire, at least 16
/// and at most 1024. A message of up to this size goes in one call, as
/// before; a longer one is written in parts, so a stop waits for one part
/// rather than the whole message (TI-3). The cap keeps a part within the
/// driver's output buffer, so on Linux and macOS a write blocks for one part
/// at most while the line is moving.
pub(super) fn write_part(baud_rate: u32) -> usize {
    // Ten bits a byte with start and stop bits; a tenth of a second.
    usize::try_from(baud_rate / 100)
        .unwrap_or(usize::MAX)
        .clamp(16, 1024)
}

/// Windows' `ERROR_OPERATION_ABORTED`, which Rust maps to `TimedOut` and which
/// USB serial drivers commonly return when an unplug aborts `WriteFile`.
const WINDOWS_ERROR_OPERATION_ABORTED: i32 = 995;

pub(super) struct SerialInterface {
    // `None` only between a failed handle being dropped and a later retry
    // successfully reopening the configured port.
    port: Option<Box<dyn serialport::SerialPort>>,
    /// The last write showed that this OS handle cannot be trusted again.
    /// Ordinary timeouts keep the handle: flow control can stall one write and
    /// then recover without a USB device having disappeared. The classifier
    /// still recognizes Windows' timeout-shaped aborted-write unplug error.
    reopen_required: bool,
    /// Desired levels survive a settings change. Only acknowledged writes
    /// may be shown as confirmed.
    unknown: Vec<(OutputLine, String)>,
    outputs: Outputs,
}

impl SerialInterface {
    pub(super) fn open(config: &SerialConfig) -> anyhow::Result<Self> {
        Ok(Self {
            port: Some(open_port(config)?),
            reopen_required: false,
            unknown: Vec::new(),
            outputs: config.outputs_at_open(),
        })
    }
}

/// The outputs to keep after a live settings change to `next`: the levels as
/// last set stay, except that RTS belongs to the flow control under RTS/CTS,
/// and takes the profile's level, else low, when RTS/CTS is left.
fn outputs_after_change(before: Outputs, next: &SerialConfig) -> Outputs {
    let rts = (next.flow_control != FlowControl::Hardware)
        .then(|| before.0.unwrap_or(next.rts.unwrap_or(false)));
    (rts, before.1)
}

fn record_output(
    unknown: &mut Vec<(OutputLine, String)>,
    line: OutputLine,
    result: &anyhow::Result<()>,
) {
    unknown.retain(|(which, _)| *which != line);
    if let Err(error) = result {
        unknown.push((line, format!("{error:#}")));
    }
}

fn apply_levels(
    (rts, dtr): Outputs,
    mut write: impl FnMut(OutputLine, bool) -> anyhow::Result<()>,
) -> Vec<(OutputLine, String)> {
    let mut unknown = Vec::new();
    if let Some(high) = rts {
        record_output(&mut unknown, OutputLine::Rts, &write(OutputLine::Rts, high));
    }
    record_output(&mut unknown, OutputLine::Dtr, &write(OutputLine::Dtr, dtr));
    unknown
}

fn write_level(
    port: &mut dyn serialport::SerialPort,
    line: OutputLine,
    high: bool,
) -> anyhow::Result<()> {
    match line {
        OutputLine::Rts => port.write_request_to_send(high).context("setting RTS"),
        OutputLine::Dtr => port.write_data_terminal_ready(high).context("setting DTR"),
    }
}

fn write_outputs(
    port: &mut dyn serialport::SerialPort,
    levels: Outputs,
) -> Vec<(OutputLine, String)> {
    apply_levels(levels, |line, high| write_level(port, line, high))
}

fn open_port(config: &SerialConfig) -> anyhow::Result<Box<dyn serialport::SerialPort>> {
    serialport::new(&config.port, config.baud_rate)
        .data_bits(to_sp_data_bits(config.data_bits))
        .parity(to_sp_parity(config.parity))
        .stop_bits(to_sp_stop_bits(config.stop_bits))
        .flow_control(to_sp_flow_control(config.flow_control))
        .timeout(WRITE_TIMEOUT)
        .open()
        .map_err(|error| describe_open_failure(&config.port, error))
        .and_then(|mut port| {
            // The levels shown are the levels set (ADR-070).
            let failed = write_outputs(port.as_mut(), config.outputs_at_open());
            anyhow::ensure!(
                failed.is_empty(),
                "{}",
                failed
                    .into_iter()
                    .map(|(_, why)| why)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            Ok(port)
        })
        // Names the port. Why a port that appears in the list can still fail to
        // open is the UI's to explain (`serial_port_hint`) — only it knows what
        // is currently enumerated, and saying it here too put the same sentence
        // on screen twice.
        .with_context(|| format!("opening serial port {:?}", config.port))
}

/// Say what a failed open means for a serial port, not for a file.
///
/// The OS is reported verbatim for everything it describes in the reader's own
/// terms — permission denied, device busy — because it usually knows more than
/// we do. The one case it does not is absence: Windows opens a COM port through
/// the filesystem namespace, so a port that is not there can read "The system
/// cannot find the file specified." A technician looking at COM4 has no file in
/// mind and is left hunting for one.
///
/// `ErrorKind::NoDevice` is not narrow enough for this decision: serialport also
/// maps Windows access denied and POSIX busy/lock failures to it. Translate only
/// the known Windows file/path wording; an unfamiliar or localized message is
/// safer preserved than guessed at.
fn describe_open_failure(port: &str, error: serialport::Error) -> anyhow::Error {
    let description = error.to_string();
    let windows_not_found = [
        "The system cannot find the file specified",
        "The system cannot find the path specified",
    ];
    if error.kind() == serialport::ErrorKind::NoDevice
        && windows_not_found.iter().any(|known| {
            description
                .trim_end_matches('.')
                .eq_ignore_ascii_case(known)
        })
    {
        anyhow::anyhow!("no device is present at {port}")
    } else {
        anyhow::Error::new(error)
    }
}

impl Interface for SerialInterface {
    fn send(&mut self, data: &[u8]) -> anyhow::Result<()> {
        self.send_until(data, &mut || false)
    }

    fn send_until(&mut self, data: &[u8], stop: &mut dyn FnMut() -> bool) -> anyhow::Result<()> {
        let port = self.port.as_mut().context("serial port is not open")?;
        let part = write_part(port.baud_rate().unwrap_or(9600));
        match write_counted_until(port.as_mut(), data, part, stop) {
            Ok(None) => Ok(()),
            Ok(Some(stopped)) => Err(stopped.into()),
            Err(failure) => {
                self.reopen_required = write_error_requires_reopen(&failure.io);
                Err(write_error(failure))
            }
        }
    }

    fn prepare_retry(&mut self, current: Option<&InterfaceConfig>) -> anyhow::Result<bool> {
        // A timeout-shaped flow-control stall retries this handle as-is and
        // needs no configuration. Check that before enforcing the stronger
        // replacement invariant below.
        if !self.reopen_required {
            return Ok(false);
        }
        let Some(InterfaceConfig::Serial(config)) = current else {
            return Err(MissingRetryConfiguration.into());
        };

        // A write classified as requiring reopen makes this handle untrusted.
        // Serial ports are exclusive, so release it before trying to open the
        // configured name again. This is essential when Windows re-enumerates
        // a returned USB serial device behind a new OS handle. Leave `None` on
        // failure so every later backoff retry performs another real open.
        drop(self.port.take());
        self.port = Some(open_port(config)?);
        self.unknown.clear();
        self.outputs = config.outputs_at_open();
        self.reopen_required = false;
        Ok(true)
    }

    fn reconfigure(
        &mut self,
        current: &InterfaceConfig,
        next: &InterfaceConfig,
    ) -> anyhow::Result<bool> {
        let (InterfaceConfig::Serial(current), InterfaceConfig::Serial(next)) = (current, next)
        else {
            return Ok(false);
        };

        if self.reopen_required {
            // A successful edit can heal the same failed handle immediately.
            // Drop first because serial ports are exclusive; if the new open
            // fails, ordinary recovery continues with the still-confirmed old
            // settings and no untrusted handle.
            drop(self.port.take());
            self.port = Some(open_port(next)?);
            self.unknown.clear();
            self.outputs = next.outputs_at_open();
            self.reopen_required = false;
            return Ok(true);
        }
        if !can_reconfigure_in_place(current, next) {
            return Ok(false);
        }

        if self.port.is_none() {
            // The handle was released after a send failure. Let the runner's
            // ordinary replacement-open path apply this edit atomically.
            return Ok(false);
        }

        let before = self.outputs;
        let changed = change_or_restore(
            &mut self.port,
            "serial port",
            |port| apply_config(port.as_mut(), next),
            |port| apply_config(port.as_mut(), current),
            || open_port(current),
        );
        // A port left closed is reopened by the next retry.
        self.reopen_required = self.port.is_none();
        // A change of flow control can move RTS, and a failed change may have
        // put the old settings back in place or reopened the port, which sets
        // the profile's levels. Either way, write the levels meant now, so the
        // levels shown are the levels set.
        let meant = if changed.is_ok() {
            outputs_after_change(before, next)
        } else {
            before
        };
        if let Some(port) = self.port.as_mut() {
            self.unknown = write_outputs(port.as_mut(), meant);
            self.outputs = meant;
            for (line, why) in &self.unknown {
                tracing::warn!(
                    "serial port {:?}: {} unknown ({why})",
                    next.port,
                    line.name()
                );
            }
            if !self.unknown.is_empty() {
                let lines = self
                    .unknown
                    .iter()
                    .map(|(line, _)| line.name())
                    .collect::<Vec<_>>()
                    .join(", ");
                return changed
                    .map(|()| true)
                    .map_err(|e| anyhow::anyhow!("{e:#}. Output level unknown: {lines}"));
            }
        }
        changed.map(|()| true)
    }

    fn unconfirmed_outputs(&self) -> &[(OutputLine, String)] {
        &self.unknown
    }

    fn set_output(&mut self, line: OutputLine, high: bool) -> anyhow::Result<()> {
        let port = self.port.as_mut().context("the serial port is not open")?;
        anyhow::ensure!(
            line != OutputLine::Rts || self.outputs.0.is_some(),
            "RTS is set by RTS/CTS flow control"
        );
        let result = write_level(port.as_mut(), line, high);
        record_output(&mut self.unknown, line, &result);
        result?;
        match line {
            OutputLine::Rts => self.outputs.0 = Some(high),
            OutputLine::Dtr => self.outputs.1 = high,
        }
        Ok(())
    }

    fn control_lines(&mut self) -> Option<ControlLines> {
        let port = self.port.as_mut()?;
        let read = (|| -> serialport::Result<ControlLines> {
            Ok(ControlLines {
                rts: self
                    .outputs
                    .0
                    .filter(|_| !self.unknown.iter().any(|(l, _)| *l == OutputLine::Rts)),
                dtr: (!self.unknown.iter().any(|(l, _)| *l == OutputLine::Dtr))
                    .then_some(self.outputs.1),
                cts: port.read_clear_to_send()?,
                dsr: port.read_data_set_ready()?,
                dcd: port.read_carrier_detect()?,
                ri: port.read_ring_indicator()?,
            })
        })();
        read.ok()
    }
}

/// A write the port took nothing of for [`WRITE_TIMEOUT`], said in talker's
/// words.
#[derive(Debug)]
struct WriteTimedOut;

impl std::fmt::Display for WriteTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the port took no data for {} s (write timed out)",
            WRITE_TIMEOUT.as_secs()
        )
    }
}

impl std::error::Error for WriteTimedOut {}

/// The error for a failed write. A timed-out write is said in talker's words;
/// error 995 is not one, since it is what an unplug raises.
fn write_error(failure: WriteFailure) -> anyhow::Error {
    // Unix reports a write timeout as would-block. Windows reports it as timed
    // out, or, from a USB serial driver held up by CTS, as a write that took no
    // bytes, which `write_counted_until` turns into write-zero.
    let timed_out = matches!(
        failure.io.kind(),
        std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::WriteZero
    ) && failure.io.raw_os_error() != Some(WINDOWS_ERROR_OPERATION_ABORTED);
    if timed_out {
        failure.into_error_as(
            anyhow::Error::new(WriteTimedOut),
            "writing to serial port",
            false,
        )
    } else {
        failure.into_error("writing to serial port")
    }
}

fn write_error_requires_reopen(error: &std::io::Error) -> bool {
    // Windows maps ERROR_OPERATION_ABORTED to `TimedOut`, but USB serial
    // drivers commonly return it when an unplug aborts `WriteFile`. Preserve
    // the raw code before exempting ordinary timeouts or a zero-byte write
    // caused by flow control.
    if error.raw_os_error() == Some(WINDOWS_ERROR_OPERATION_ABORTED) {
        return true;
    }
    // Removal-shaped errors vary by driver and OS, and many collapse into an
    // unclassified/Other kind. Keep only the observed transient cases below;
    // an unfamiliar error leaves a handle that just failed untrusted.
    !matches!(
        error.kind(),
        std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WriteZero
    )
}

fn apply_config(
    port: &mut dyn serialport::SerialPort,
    config: &SerialConfig,
) -> anyhow::Result<()> {
    port.set_baud_rate(config.baud_rate)
        .context("setting serial baud rate")?;
    port.set_data_bits(to_sp_data_bits(config.data_bits))
        .context("setting serial data bits")?;
    port.set_parity(to_sp_parity(config.parity))
        .context("setting serial parity")?;
    port.set_stop_bits(to_sp_stop_bits(config.stop_bits))
        .context("setting serial stop bits")?;
    port.set_flow_control(to_sp_flow_control(config.flow_control))
        .context("setting serial flow control")?;
    Ok(())
}

fn can_reconfigure_in_place(current: &SerialConfig, next: &SerialConfig) -> bool {
    current.port == next.port
}

fn to_sp_data_bits(d: DataBits) -> serialport::DataBits {
    match d {
        DataBits::Five => serialport::DataBits::Five,
        DataBits::Six => serialport::DataBits::Six,
        DataBits::Seven => serialport::DataBits::Seven,
        DataBits::Eight => serialport::DataBits::Eight,
    }
}

fn to_sp_parity(p: Parity) -> serialport::Parity {
    match p {
        Parity::None => serialport::Parity::None,
        Parity::Odd => serialport::Parity::Odd,
        Parity::Even => serialport::Parity::Even,
    }
}

fn to_sp_stop_bits(s: StopBits) -> serialport::StopBits {
    match s {
        StopBits::One => serialport::StopBits::One,
        StopBits::Two => serialport::StopBits::Two,
    }
}

fn to_sp_flow_control(f: FlowControl) -> serialport::FlowControl {
    match f {
        FlowControl::None => serialport::FlowControl::None,
        FlowControl::Software => serialport::FlowControl::Software,
        FlowControl::Hardware => serialport::FlowControl::Hardware,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_write_part_is_about_a_tenth_of_a_second() {
        assert_eq!(super::write_part(9600), 96);
        assert_eq!(super::write_part(300), 16, "at least 16 bytes");
        assert_eq!(super::write_part(921_600), 1024, "within the driver buffer");
    }
    use super::*;
    use crate::core::channel::PartialWrite;

    #[test]
    fn absent_serial_port_is_described_as_a_device() {
        let error = serialport::Error::new(
            serialport::ErrorKind::NoDevice,
            "The system cannot find the file specified.",
        );

        assert_eq!(
            describe_open_failure("COM4", error).to_string(),
            "no device is present at COM4"
        );
    }

    #[test]
    fn other_serial_open_errors_keep_their_system_detail() {
        // The crate maps access denied to NoDevice on Windows, so the kind
        // alone must never be treated as proof that the port is absent.
        let access_denied =
            serialport::Error::new(serialport::ErrorKind::NoDevice, "Access is denied.");
        assert_eq!(
            describe_open_failure("COM4", access_denied).to_string(),
            "Access is denied."
        );

        let error = serialport::Error::new(serialport::ErrorKind::Unknown, "device is busy");

        assert_eq!(
            describe_open_failure("COM4", error).to_string(),
            "device is busy"
        );
    }

    #[test]
    fn device_errors_reopen_but_flow_control_timeouts_keep_the_handle() {
        assert!(write_error_requires_reopen(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Access is denied"
        )));
        assert!(write_error_requires_reopen(&std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "device disconnected"
        )));
        assert!(write_error_requires_reopen(&std::io::Error::other(
            "unclassified driver error"
        )));
        assert!(!write_error_requires_reopen(&std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "CTS remained low"
        )));
        assert!(!write_error_requires_reopen(&std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "try again"
        )));
        assert!(!write_error_requires_reopen(&std::io::Error::new(
            std::io::ErrorKind::WriteZero,
            "flow-controlled write returned no bytes"
        )));

        let unplug_aborted_write = std::io::Error::from_raw_os_error(995);
        #[cfg(windows)]
        assert_eq!(
            unplug_aborted_write.kind(),
            std::io::ErrorKind::TimedOut,
            "Rust's Windows mapping is why raw error 995 needs precedence"
        );
        assert!(write_error_requires_reopen(&unplug_aborted_write));

        #[cfg(windows)]
        for code in [6, 31, 1167] {
            assert!(
                write_error_requires_reopen(&std::io::Error::from_raw_os_error(code)),
                "Windows device-removal-shaped error {code} must replace the handle"
            );
        }
    }

    fn failure(kind: std::io::ErrorKind, written: usize, total: usize) -> WriteFailure {
        WriteFailure {
            io: kind.into(),
            written,
            total,
        }
    }

    #[test]
    fn a_write_timeout_is_said_in_talkers_words() {
        // Unix reports a write timeout as would-block. On Windows the driver
        // can report it as timed out, or as a write that took no bytes, which
        // `write_counted_until` turns into write-zero.
        for kind in [
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::WouldBlock,
            std::io::ErrorKind::WriteZero,
        ] {
            let error = write_error(failure(kind, 0, 40));
            assert_eq!(
                format!("{error:#}"),
                "writing to serial port: the port took no data for 1 s (write timed out)"
            );
            assert!(error.downcast_ref::<PartialWrite>().is_none(), "{error:#}");
        }
    }

    #[test]
    fn a_timeout_after_part_was_accepted_is_possibly_partial() {
        let error = write_error(failure(std::io::ErrorKind::TimedOut, 12, 40));
        let partial = error
            .downcast_ref::<PartialWrite>()
            .expect("possibly partial");
        assert_eq!(partial.written, 12);
        assert_eq!(
            format!("{error:#}"),
            "wrote 12 of 40 bytes before the write failed: \
             writing to serial port: the port took no data for 1 s (write timed out)"
        );
    }

    #[test]
    fn other_write_errors_keep_the_os_detail() {
        let error = write_error(WriteFailure {
            io: std::io::Error::new(std::io::ErrorKind::BrokenPipe, "device disconnected"),
            written: 0,
            total: 40,
        });
        assert_eq!(
            format!("{error:#}"),
            "writing to serial port: device disconnected"
        );
    }

    #[cfg(windows)]
    #[test]
    fn an_unplug_aborted_write_is_not_called_a_timeout() {
        // Windows words error 995 as a timeout, but it is what an unplug
        // raises, and the port did not merely stall.
        let error = write_error(WriteFailure {
            io: std::io::Error::from_raw_os_error(WINDOWS_ERROR_OPERATION_ABORTED),
            written: 0,
            total: 40,
        });
        assert!(
            !format!("{error:#}").contains("write timed out"),
            "{error:#}"
        );
    }

    /// A live change keeps the levels as last set, but RTS/CTS takes RTS, and
    /// leaving RTS/CTS gives RTS back at the profile's level, else low.
    #[test]
    fn t5_output_restoration_tracks_failures_independently() {
        for failed in [
            vec![],
            vec![OutputLine::Rts],
            vec![OutputLine::Dtr],
            vec![OutputLine::Rts, OutputLine::Dtr],
        ] {
            let mut calls = Vec::new();
            let mut unknown = apply_levels((Some(true), false), |line, high| {
                calls.push((line, high));
                if failed.contains(&line) {
                    anyhow::bail!("driver refused");
                }
                Ok(())
            });
            assert_eq!(calls, [(OutputLine::Rts, true), (OutputLine::Dtr, false)]);
            assert_eq!(
                unknown.iter().map(|(line, _)| *line).collect::<Vec<_>>(),
                failed
            );
            record_output(&mut unknown, OutputLine::Dtr, &Ok(()));
            assert_eq!(
                unknown.len(),
                usize::from(failed.contains(&OutputLine::Rts))
            );
        }
        let errors = apply_levels((None, true), |line, high| {
            assert_eq!((line, high), (OutputLine::Dtr, true));
            Ok(())
        });
        assert!(errors.is_empty());
    }

    #[test]
    fn a_settings_change_keeps_the_outputs_but_hands_rts_to_flow_control() {
        let mut config = SerialConfig::new("COM3");
        assert_eq!(
            outputs_after_change((Some(true), true), &config),
            (Some(true), true),
            "a baud or framing change keeps what was clicked"
        );
        config.flow_control = FlowControl::Hardware;
        assert_eq!(
            outputs_after_change((Some(true), true), &config),
            (None, true)
        );
        config.flow_control = FlowControl::None;
        config.rts = Some(true);
        assert_eq!(
            outputs_after_change((None, false), &config),
            (Some(true), false),
            "leaving RTS/CTS sets the profile's RTS"
        );
        config.rts = None;
        assert_eq!(
            outputs_after_change((None, false), &config),
            (Some(false), false)
        );
    }

    #[test]
    fn a_transient_retry_does_not_require_reopen_configuration() {
        let mut interface = SerialInterface {
            port: None,
            reopen_required: false,
            unknown: Vec::new(),
            outputs: (Some(false), false),
        };

        assert!(!interface
            .prepare_retry(None)
            .expect("the existing handle needs no configuration to be retried"));
    }

    #[test]
    fn replacing_a_handle_requires_confirmed_serial_configuration() {
        let mut interface = SerialInterface {
            port: None,
            reopen_required: true,
            unknown: Vec::new(),
            outputs: (Some(false), false),
        };

        let error = interface.prepare_retry(None).unwrap_err();
        assert!(error.is::<MissingRetryConfiguration>());
    }

    #[test]
    fn open_nonexistent_port_returns_error() {
        let config = SerialConfig::new("/dev/does_not_exist_xyz");
        let result = SerialInterface::open(&config);
        let msg = result
            .err()
            .expect("expected error opening nonexistent port")
            .to_string();
        assert!(msg.contains("does_not_exist_xyz"));
    }

    #[test]
    fn only_the_same_serial_port_can_reconfigure_in_place() {
        let current = SerialConfig::new("COM1");
        let mut same_port = current.clone();
        same_port.baud_rate = 115_200;
        assert!(can_reconfigure_in_place(&current, &same_port));
        assert!(!can_reconfigure_in_place(
            &current,
            &SerialConfig::new("COM2")
        ));
    }

    #[test]
    fn data_bits_conversion_covers_all_variants() {
        assert!(matches!(
            to_sp_data_bits(DataBits::Five),
            serialport::DataBits::Five
        ));
        assert!(matches!(
            to_sp_data_bits(DataBits::Six),
            serialport::DataBits::Six
        ));
        assert!(matches!(
            to_sp_data_bits(DataBits::Seven),
            serialport::DataBits::Seven
        ));
        assert!(matches!(
            to_sp_data_bits(DataBits::Eight),
            serialport::DataBits::Eight
        ));
    }

    #[test]
    fn parity_conversion_covers_all_variants() {
        assert!(matches!(
            to_sp_parity(Parity::None),
            serialport::Parity::None
        ));
        assert!(matches!(to_sp_parity(Parity::Odd), serialport::Parity::Odd));
        assert!(matches!(
            to_sp_parity(Parity::Even),
            serialport::Parity::Even
        ));
    }

    #[test]
    fn stop_bits_conversion_covers_all_variants() {
        assert!(matches!(
            to_sp_stop_bits(StopBits::One),
            serialport::StopBits::One
        ));
        assert!(matches!(
            to_sp_stop_bits(StopBits::Two),
            serialport::StopBits::Two
        ));
    }

    #[test]
    fn flow_control_conversion_covers_all_variants() {
        assert!(matches!(
            to_sp_flow_control(FlowControl::None),
            serialport::FlowControl::None
        ));
        assert!(matches!(
            to_sp_flow_control(FlowControl::Software),
            serialport::FlowControl::Software
        ));
        assert!(matches!(
            to_sp_flow_control(FlowControl::Hardware),
            serialport::FlowControl::Hardware
        ));
    }
}
