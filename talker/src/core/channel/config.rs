use std::net::{Ipv4Addr, SocketAddr};

use serde::{Deserialize, Serialize};

use crate::core::message::MessageConfig;
use crate::core::timing::CadenceAlignment;

/// One channel in a profile: a single interface and the messages sent on it.
///
/// A channel has exactly one interface port. Each message is configured
/// independently (payload, interval, timestamp and checksum).
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelConfig {
    /// Display name shown in the GUI channel list. Cosmetic only — channels
    /// are identified by position, so the name carries no uniqueness
    /// requirement. Empty means "unnamed"; the GUI falls back to
    /// "Channel N". Omitted from a profile when empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Optional UTC phase alignment for the first and re-based send deadlines.
    /// Omitted from a profile when it is the default, immediate start.
    #[serde(default, skip_serializing_if = "CadenceAlignment::is_immediate")]
    pub cadence_alignment: CadenceAlignment,
    pub interface: InterfaceConfig,
    #[serde(default)]
    pub messages: Vec<MessageConfig>,
}

impl ChannelConfig {
    pub fn new(interface: InterfaceConfig, messages: Vec<MessageConfig>) -> Self {
        Self {
            name: String::new(),
            cadence_alignment: CadenceAlignment::default(),
            interface,
            messages,
        }
    }

    /// [`ChannelConfig::new`] with a display name.
    pub fn named(
        name: impl Into<String>,
        interface: InterfaceConfig,
        messages: Vec<MessageConfig>,
    ) -> Self {
        Self {
            name: name.into(),
            cadence_alignment: CadenceAlignment::default(),
            interface,
            messages,
        }
    }
}

/// The interface type and parameters for one channel.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InterfaceConfig {
    Serial(SerialConfig),
    Udp(UdpConfig),
}

impl InterfaceConfig {
    /// Check that `message` compiles and that one send fits this interface.
    ///
    /// Only UDP limits size today, to what one datagram carries. Checked at
    /// validation, so an oversized message is refused before Start rather
    /// than failing every send.
    pub fn check_message(&self, message: &MessageConfig) -> anyhow::Result<()> {
        let compiled = message.compile()?;
        if let Self::Udp(udp) = self {
            let len = compiled.wire_len();
            let limit = udp.max_message_len();
            anyhow::ensure!(
                len <= limit,
                "a {len}-byte message is larger than one UDP datagram can carry ({limit} bytes)"
            );
        }
        Ok(())
    }
}

// ── Serial ────────────────────────────────────────────────────────────────────

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SerialConfig {
    pub port: String,
    #[serde(default = "default_baud")]
    pub baud_rate: u32,
    #[serde(default)]
    pub data_bits: DataBits,
    #[serde(default)]
    pub parity: Parity,
    #[serde(default)]
    pub stop_bits: StopBits,
    #[serde(default)]
    pub flow_control: FlowControl,
    /// RTS at open. `None` sets it low (ADR-070). Ignored under RTS/CTS flow
    /// control, which sets RTS itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rts: Option<bool>,
    /// DTR at open. `None` sets it low (ADR-070).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dtr: Option<bool>,
}

fn default_baud() -> u32 {
    9600
}

impl SerialConfig {
    pub fn new(port: impl Into<String>) -> Self {
        Self {
            port: port.into(),
            baud_rate: default_baud(),
            data_bits: DataBits::default(),
            parity: Parity::default(),
            stop_bits: StopBits::default(),
            flow_control: FlowControl::default(),
            rts: None,
            dtr: None,
        }
    }

    /// The RTS and DTR levels an open sets (ADR-070, following listener
    /// ADR-073): what the profile says, else low, so the level shown is the
    /// level set. RTS is `None` under RTS/CTS flow control, which sets it.
    pub fn outputs_at_open(&self) -> (Option<bool>, bool) {
        let rts = (self.flow_control != FlowControl::Hardware).then(|| self.rts.unwrap_or(false));
        (rts, self.dtr.unwrap_or(false))
    }
}

#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataBits {
    Five,
    Six,
    Seven,
    #[default]
    Eight,
}

#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Parity {
    #[default]
    None,
    Odd,
    Even,
}

#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopBits {
    #[default]
    One,
    Two,
}

#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlowControl {
    #[default]
    None,
    Software,
    Hardware,
}

// ── UDP ───────────────────────────────────────────────────────────────────────

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UdpConfig {
    pub mode: UdpMode,
    /// Local port to bind; `None` lets the OS choose an ephemeral port.
    #[serde(default)]
    pub local_port: Option<u16>,
}

impl UdpConfig {
    pub fn unicast(destination: SocketAddr) -> Self {
        Self {
            mode: UdpMode::Unicast { destination },
            local_port: None,
        }
    }

    pub fn broadcast(destination: SocketAddr) -> Self {
        Self {
            mode: UdpMode::Broadcast { destination },
            local_port: None,
        }
    }

    pub fn multicast(group: Ipv4Addr, port: u16) -> Self {
        Self {
            mode: UdpMode::Multicast {
                group,
                port,
                interface: None,
                ttl: None,
            },
            local_port: None,
        }
    }

    /// Where datagrams go: the unicast or broadcast destination, or the
    /// multicast group and port.
    pub fn destination(&self) -> SocketAddr {
        match &self.mode {
            UdpMode::Unicast { destination } | UdpMode::Broadcast { destination } => *destination,
            UdpMode::Multicast { group, port, .. } => SocketAddr::from((*group, *port)),
        }
    }

    /// The largest message one datagram to [`Self::destination`] can carry:
    /// 65,535 bytes less the 8-byte UDP header and, for IPv4, the 20-byte IP
    /// header (IPv6's length field excludes its own header).
    pub fn max_message_len(&self) -> usize {
        if self.destination().is_ipv6() {
            65_527
        } else {
            65_507
        }
    }

    /// Multicast with an explicit outgoing `interface` and/or `ttl`
    /// (either `None` = OS default). See [`UdpMode::Multicast`].
    pub fn multicast_with(
        group: Ipv4Addr,
        port: u16,
        interface: Option<Ipv4Addr>,
        ttl: Option<u32>,
    ) -> Self {
        Self {
            mode: UdpMode::Multicast {
                group,
                port,
                interface,
                ttl,
            },
            local_port: None,
        }
    }
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum UdpMode {
    Unicast {
        destination: SocketAddr,
    },
    Broadcast {
        destination: SocketAddr,
    },
    Multicast {
        group: Ipv4Addr,
        port: u16,
        /// Outgoing interface, by its local IPv4 address; `None` means the
        /// OS default interface (`IP_MULTICAST_IF`).
        #[serde(default)]
        interface: Option<Ipv4Addr>,
        /// Multicast hop limit (`IP_MULTICAST_TTL`); `None` leaves the OS
        /// default, which is `1` — datagrams stay on the local subnet.
        /// Raise it to route multicast across routers.
        #[serde(default)]
        ttl: Option<u32>,
    },
}

// ── checks ────────────────────────────────────────────────────────────────────

/// Something that keeps a channel from running. The one list of interface and
/// channel rules: the GUI's Save and Start, a live interface change and the
/// CLI all check through [`InterfaceConfig::problems`] and
/// [`ChannelConfig::problems`], so a value one of them refuses, the others
/// refuse too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelProblem {
    NoSerialPort,
    ZeroBaud,
    ZeroPort,
    NotMulticast(Ipv4Addr),
    TtlTooHigh(u32),
    Ipv6Broadcast,
    NoMessages,
    /// Message `number` (1-based) does not compile or fit its interface.
    Message {
        number: usize,
        why: String,
    },
}

impl std::fmt::Display for ChannelProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSerialPort => f.write_str("no serial port is chosen"),
            Self::ZeroBaud => f.write_str("the baud rate is 0"),
            Self::ZeroPort => {
                f.write_str("the destination port is 0; choose port number from 1 to 65535")
            }
            Self::NotMulticast(group) => write!(
                f,
                "{group} is not a multicast group; groups run from 224.0.0.0 to 239.255.255.255"
            ),
            Self::TtlTooHigh(ttl) => write!(f, "a TTL of {ttl} is over the limit of 255"),
            Self::Ipv6Broadcast => {
                f.write_str("IPv6 has no broadcast; send to an IPv6 address as unicast instead")
            }
            Self::NoMessages => f.write_str("the channel has no messages"),
            Self::Message { number, why } => write!(f, "message {number}: {why}"),
        }
    }
}

impl std::error::Error for ChannelProblem {}

/// The one setting a [`ChannelProblem`] is about, for a front end to point at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelField {
    SerialPort,
    BaudRate,
    /// The destination address, or the multicast group.
    Address,
    /// The destination port.
    Port,
    Ttl,
}

impl ChannelProblem {
    /// The setting this problem is about; `None` for one that is about the
    /// channel as a whole, or about a message, whose own checks name the
    /// part of it that is wrong.
    pub fn field(&self) -> Option<ChannelField> {
        match self {
            Self::NoSerialPort => Some(ChannelField::SerialPort),
            Self::ZeroBaud => Some(ChannelField::BaudRate),
            Self::ZeroPort => Some(ChannelField::Port),
            Self::NotMulticast(_) | Self::Ipv6Broadcast => Some(ChannelField::Address),
            Self::TtlTooHigh(_) => Some(ChannelField::Ttl),
            Self::NoMessages | Self::Message { .. } => None,
        }
    }
}

impl InterfaceConfig {
    /// Every problem with this interface's settings; empty when it can be
    /// opened as far as configuration can tell. Whether the port or address
    /// exists is found when it opens.
    pub fn problems(&self) -> Vec<ChannelProblem> {
        let mut problems = Vec::new();
        match self {
            Self::Serial(serial) => {
                if serial.port.trim().is_empty() {
                    problems.push(ChannelProblem::NoSerialPort);
                }
                if serial.baud_rate == 0 {
                    problems.push(ChannelProblem::ZeroBaud);
                }
            }
            Self::Udp(udp) => match &udp.mode {
                UdpMode::Unicast { destination } => {
                    if destination.port() == 0 {
                        problems.push(ChannelProblem::ZeroPort);
                    }
                }
                UdpMode::Broadcast { destination } => {
                    if destination.port() == 0 {
                        problems.push(ChannelProblem::ZeroPort);
                    }
                    if destination.is_ipv6() {
                        problems.push(ChannelProblem::Ipv6Broadcast);
                    }
                }
                UdpMode::Multicast {
                    group, port, ttl, ..
                } => {
                    if !group.is_multicast() {
                        problems.push(ChannelProblem::NotMulticast(*group));
                    }
                    if *port == 0 {
                        problems.push(ChannelProblem::ZeroPort);
                    }
                    if let Some(ttl) = ttl.filter(|ttl| *ttl > 255) {
                        problems.push(ChannelProblem::TtlTooHigh(ttl));
                    }
                }
            },
        }
        problems
    }

    /// This interface, if it has no [`problems`](Self::problems). A live
    /// interface change takes only a [`CheckedInterface`].
    pub fn checked(self) -> Result<CheckedInterface, Vec<ChannelProblem>> {
        let problems = self.problems();
        if problems.is_empty() {
            Ok(CheckedInterface(self))
        } else {
            Err(problems)
        }
    }
}

/// An interface configuration with no [`problems`](InterfaceConfig::problems).
/// Only [`InterfaceConfig::checked`] makes one.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckedInterface(InterfaceConfig);

impl CheckedInterface {
    pub fn get(&self) -> &InterfaceConfig {
        &self.0
    }

    pub fn into_inner(self) -> InterfaceConfig {
        self.0
    }
}

impl ChannelConfig {
    /// Every problem that keeps this channel from running: its interface's,
    /// having no messages, and each message that does not compile or does
    /// not fit its interface. Empty for a channel that can run.
    pub fn problems(&self) -> Vec<ChannelProblem> {
        let mut problems = self.interface.problems();
        if self.messages.is_empty() {
            problems.push(ChannelProblem::NoMessages);
        }
        for (i, message) in self.messages.iter().enumerate() {
            if let Err(error) = self.interface.check_message(message) {
                problems.push(ChannelProblem::Message {
                    number: i + 1,
                    why: format!("{error:#}"),
                });
            }
        }
        problems
    }
}

/// A channel ready to run: its configuration has no
/// [`problems`](ChannelConfig::problems), and its schedule compiled. Only
/// [`PreparedRun::new`] makes one, so the supervisor and the CLI's runners
/// never start a channel that skipped the check.
#[derive(Debug)]
pub struct PreparedRun {
    config: ChannelConfig,
    schedule: crate::core::scheduler::Schedule,
}

impl PreparedRun {
    /// Check `config` and compile its schedule, unarmed: the runner arms it
    /// when its interface opens.
    pub fn new(config: ChannelConfig) -> Result<Self, Vec<ChannelProblem>> {
        let problems = config.problems();
        if !problems.is_empty() {
            return Err(problems);
        }
        // Every message compiled in the check, so this cannot fail on them;
        // a failure is still reported rather than assumed away.
        let schedule = crate::core::scheduler::Schedule::compile_unarmed(&config.messages)
            .map_err(|error| {
                vec![ChannelProblem::Message {
                    number: 1,
                    why: format!("{error:#}"),
                }]
            })?
            .with_alignment(config.cadence_alignment);
        Ok(Self { config, schedule })
    }

    pub fn config(&self) -> &ChannelConfig {
        &self.config
    }

    pub fn into_parts(self) -> (ChannelConfig, crate::core::scheduler::Schedule) {
        (self.config, self.schedule)
    }
}

/// The problems of a channel, one line each, labelled the way the GUI names
/// the channel: "channel 2", or "channel 2 ("GPS")" when it has a name.
pub fn describe_problems(index: usize, name: &str, problems: &[ChannelProblem]) -> Vec<String> {
    let label = if name.is_empty() {
        format!("channel {}", index + 1)
    } else {
        format!("channel {} (\u{201C}{name}\u{201D})", index + 1)
    };
    problems.iter().map(|p| format!("{label}: {p}")).collect()
}

// ── tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn udp(mode: UdpMode) -> InterfaceConfig {
        InterfaceConfig::Udp(UdpConfig {
            mode,
            local_port: None,
        })
    }

    /// Every problem either names the one setting it is about, which a front
    /// end outlines, or is on the short list of problems with none, which
    /// only the list of reasons gives (ADR-087). A new variant does not
    /// compile until [`ChannelProblem::field`] decides which.
    #[test]
    fn every_problem_names_its_setting_or_has_none() {
        use ChannelField as F;
        let cases = [
            (ChannelProblem::NoSerialPort, Some(F::SerialPort)),
            (ChannelProblem::ZeroBaud, Some(F::BaudRate)),
            (ChannelProblem::ZeroPort, Some(F::Port)),
            (
                ChannelProblem::NotMulticast(Ipv4Addr::new(192, 168, 1, 5)),
                Some(F::Address),
            ),
            (ChannelProblem::TtlTooHigh(300), Some(F::Ttl)),
            (ChannelProblem::Ipv6Broadcast, Some(F::Address)),
            (ChannelProblem::NoMessages, None),
            (
                ChannelProblem::Message {
                    number: 1,
                    why: "too long".to_owned(),
                },
                None,
            ),
        ];
        for (problem, field) in cases {
            assert_eq!(problem.field(), field, "{problem}");
        }
    }

    /// TI-4, TD-5: the rules the GUI's fields showed are the core's, so the
    /// CLI refuses the same values before opening anything.
    #[test]
    fn an_interface_that_cannot_work_has_its_problems_named() {
        let mut serial = SerialConfig::new("");
        serial.baud_rate = 0;
        assert_eq!(
            InterfaceConfig::Serial(serial).problems(),
            vec![ChannelProblem::NoSerialPort, ChannelProblem::ZeroBaud]
        );
        let to = |a: &str| UdpMode::Unicast {
            destination: a.parse().unwrap(),
        };
        assert_eq!(
            udp(to("192.168.1.5:0")).problems(),
            vec![ChannelProblem::ZeroPort]
        );
        assert!(
            udp(to("[fe80::1]:5000")).problems().is_empty(),
            "IPv6 unicast is fine"
        );
        assert_eq!(
            udp(UdpMode::Broadcast {
                destination: "[fe80::1]:5000".parse().unwrap()
            })
            .problems(),
            vec![ChannelProblem::Ipv6Broadcast]
        );
        let group = |g: &str, ttl| UdpMode::Multicast {
            group: g.parse().unwrap(),
            port: 5000,
            interface: None,
            ttl,
        };
        assert!(udp(group("239.1.2.3", Some(255))).problems().is_empty());
        assert_eq!(
            udp(group("192.168.1.5", None)).problems(),
            vec![ChannelProblem::NotMulticast("192.168.1.5".parse().unwrap())]
        );
        assert_eq!(
            udp(group("239.1.2.3", Some(300))).problems(),
            vec![ChannelProblem::TtlTooHigh(300)]
        );
    }

    /// TG-7: a channel with no messages cannot run, so it cannot be saved or
    /// started either; the CLI used to be the only one to refuse it.
    #[test]
    fn a_channel_without_messages_cannot_run() {
        let channel = ChannelConfig::new(
            udp(UdpMode::Unicast {
                destination: "127.0.0.1:5000".parse().unwrap(),
            }),
            Vec::new(),
        );
        assert_eq!(channel.problems(), vec![ChannelProblem::NoMessages]);
        assert!(PreparedRun::new(channel).is_err());
    }

    #[test]
    fn a_serial_profile_sets_rts_and_dtr_only_when_it_says_so() {
        let mut config = SerialConfig::new("COM3");
        let plain = toml::to_string(&config).unwrap();
        assert!(
            !plain.contains("rts") && !plain.contains("dtr"),
            "unset lines are not written: {plain}"
        );
        config.rts = Some(true);
        config.dtr = Some(false);
        let text = toml::to_string(&config).unwrap();
        let back: SerialConfig = toml::from_str(&text).unwrap();
        assert_eq!(back, config, "{text}");
        let unset: SerialConfig = toml::from_str("port = \"COM3\"").unwrap();
        assert_eq!((unset.rts, unset.dtr), (None, None));
    }

    /// ADR-070, following listener ADR-073: both outputs low at open unless
    /// the profile sets them, and RTS left to the flow control under RTS/CTS.
    #[test]
    fn the_outputs_set_at_open_follow_the_profile_and_the_flow_control() {
        let mut config = SerialConfig::new("COM3");
        assert_eq!(config.outputs_at_open(), (Some(false), false));
        config.rts = Some(true);
        config.dtr = Some(true);
        assert_eq!(config.outputs_at_open(), (Some(true), true));
        config.flow_control = FlowControl::Hardware;
        assert_eq!(
            config.outputs_at_open(),
            (None, true),
            "under RTS/CTS the flow control sets RTS"
        );
        config.flow_control = FlowControl::Software;
        assert_eq!(config.outputs_at_open(), (Some(true), true));
    }
    use crate::core::message::PayloadConfig;

    fn round_trip<T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug>(
        value: &T,
    ) {
        let json = serde_json::to_string(value).unwrap();
        let back: T = serde_json::from_str(&json).unwrap();
        assert_eq!(*value, back);
    }

    fn raw_message(len: usize) -> MessageConfig {
        MessageConfig::new(PayloadConfig::raw_hex("AA".repeat(len)), 100)
    }

    /// One send must fit one datagram: 65,535 bytes less the UDP header and,
    /// for IPv4, the IP header. Validation refuses anything larger, so it
    /// never reaches the send path.
    #[test]
    fn a_udp_message_must_fit_one_datagram() {
        let v4 = InterfaceConfig::Udp(UdpConfig::unicast("127.0.0.1:9".parse().unwrap()));
        assert!(v4.check_message(&raw_message(65_507)).is_ok());
        let err = v4.check_message(&raw_message(65_508)).unwrap_err();
        assert!(format!("{err:#}").contains("65507"), "{err:#}");

        let v6 = InterfaceConfig::Udp(UdpConfig::unicast("[::1]:9".parse().unwrap()));
        assert!(v6.check_message(&raw_message(65_527)).is_ok());
        assert!(v6.check_message(&raw_message(65_528)).is_err());

        let serial = InterfaceConfig::Serial(SerialConfig::new("COM1"));
        assert!(serial.check_message(&raw_message(70_000)).is_ok());
    }

    #[test]
    fn serial_config_defaults() {
        let c = SerialConfig::new("COM1");
        assert_eq!(c.baud_rate, 9600);
        assert_eq!(c.data_bits, DataBits::Eight);
        assert_eq!(c.parity, Parity::None);
        assert_eq!(c.stop_bits, StopBits::One);
        assert_eq!(c.flow_control, FlowControl::None);
    }

    #[test]
    fn serial_config_round_trip() {
        let c = SerialConfig::new("/dev/ttyUSB0");
        round_trip(&c);
    }

    #[test]
    fn interface_config_serial_tag() {
        let c = InterfaceConfig::Serial(SerialConfig::new("COM3"));
        let json = serde_json::to_string(&c).unwrap();
        assert!(json.contains("\"type\":\"serial\""));
        round_trip(&c);
    }

    #[test]
    fn udp_unicast_round_trip() {
        let c = InterfaceConfig::Udp(UdpConfig::unicast("127.0.0.1:5000".parse().unwrap()));
        let json = serde_json::to_string(&c).unwrap();
        assert!(json.contains("\"type\":\"udp\""));
        assert!(json.contains("\"type\":\"unicast\""));
        round_trip(&c);
    }

    #[test]
    fn udp_broadcast_round_trip() {
        let c = InterfaceConfig::Udp(UdpConfig::broadcast(
            "255.255.255.255:9999".parse().unwrap(),
        ));
        round_trip(&c);
    }

    #[test]
    fn udp_multicast_round_trip() {
        let c = InterfaceConfig::Udp(UdpConfig::multicast("239.1.2.3".parse().unwrap(), 5000));
        round_trip(&c);
    }

    #[test]
    fn udp_multicast_with_interface_and_ttl_round_trip() {
        let c = InterfaceConfig::Udp(UdpConfig::multicast_with(
            "239.1.2.3".parse().unwrap(),
            5000,
            Some("192.168.1.10".parse().unwrap()),
            Some(8),
        ));
        round_trip(&c);
    }

    #[test]
    fn udp_multicast_defaults_interface_and_ttl_to_none() {
        // Old profiles predate the interface / ttl keys; #[serde(default)]
        // means they deserialize to None, not an error.
        let json =
            r#"{"mode":{"type":"multicast","group":"239.1.2.3","port":5000},"local_port":null}"#;
        let cfg: UdpConfig = serde_json::from_str(json).unwrap();
        assert_eq!(
            cfg.mode,
            UdpMode::Multicast {
                group: "239.1.2.3".parse().unwrap(),
                port: 5000,
                interface: None,
                ttl: None,
            }
        );
    }

    #[test]
    fn channel_config_round_trip() {
        let c = ChannelConfig::new(
            InterfaceConfig::Udp(UdpConfig::unicast("127.0.0.1:6000".parse().unwrap())),
            vec![MessageConfig::new(PayloadConfig::raw_hex("AABB"), 500)],
        );
        round_trip(&c);
    }

    #[test]
    fn channel_config_defaults_messages_to_empty() {
        let json = r#"{"interface":{"type":"serial","port":"COM3"}}"#;
        let c: ChannelConfig = serde_json::from_str(json).unwrap();
        assert!(c.messages.is_empty());
        // Older profiles predate the name key — defaults to unnamed.
        assert!(c.name.is_empty());
    }

    #[test]
    fn channel_config_name_round_trips_and_empty_is_omitted() {
        let iface = InterfaceConfig::Serial(SerialConfig::new("COM3"));
        let named = ChannelConfig::named("GPS feed", iface.clone(), vec![]);
        round_trip(&named);
        // Unnamed channels serialize without a name key at all, keeping
        // old-style profiles byte-identical.
        let json = serde_json::to_string(&ChannelConfig::new(iface, vec![])).unwrap();
        assert!(!json.contains("\"name\""), "{json}");
    }

    #[test]
    fn data_bits_default_is_eight() {
        assert_eq!(DataBits::default(), DataBits::Eight);
    }

    #[test]
    fn parity_default_is_none() {
        assert_eq!(Parity::default(), Parity::None);
    }

    #[test]
    fn stop_bits_default_is_one() {
        assert_eq!(StopBits::default(), StopBits::One);
    }

    #[test]
    fn flow_control_default_is_none() {
        assert_eq!(FlowControl::default(), FlowControl::None);
    }
}
