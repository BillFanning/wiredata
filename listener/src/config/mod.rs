//! Profile schema, configuration load/save, validation, and templates.
//!
//! This is `listener-config` (§128). It owns the persisted [`Profile`] schema
//! (§67–§80), load/save, validation (§71), and starting templates (§81–§85). It
//! stores configuration only — never runtime objects (§5.7, §69). Mapping a
//! validated config to live transports is the runtime's job (§128),
//! not config's.

mod legacy;
pub mod limits;
pub mod schema;
pub mod templates;

pub use limits::LimitError;
pub use schema::*;

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::core::ChannelKind;
use crate::record::{is_filesystem_safe, FileRotationPolicy};
use crate::transport::udp::UdpMode;

/// The schema version this build understands (§72.1). Bumped to 2 for the v2.0
/// stream-only schema (extraction/decoder/subsample fields removed — ADR-010), then
/// to 3 when the single `recording` table was split into independent
/// `raw_recording` / `display_recording` (ADR-013) — a clean break, so v1/v2 profiles
/// are refused with a "recreate the profile" error.
pub const CURRENT_VERSION: u32 = 3;

/// A persisted Listener workspace (§67, §72). A complete set of configured
/// Channels plus profile-level defaults.
///
/// Loads strictly (ADR-048): a key the schema does not have is refused, with
/// its line, rather than passing for a default. Missing fields still take
/// their defaults, so an additive change within a schema version still loads
/// older files.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub schema_version: u32,
    pub name: String,
    #[serde(default)]
    pub channels: Vec<ChannelConfig>,
    #[serde(default)]
    pub defaults: DefaultConfig,
    /// Channels that could not load, kept as their settings were read so a
    /// save writes them back unchanged (§71). Not a TOML key of its own: they
    /// are written into `channels`.
    #[serde(skip)]
    pub kept: Vec<KeptChannel>,
}

/// A channel of a profile that could not load, kept with its settings as read
/// and the reason, so it can be repaired in the file or removed, but is never
/// lost by a save (§71).
#[derive(Clone, Debug, PartialEq)]
pub struct KeptChannel {
    pub name: String,
    pub why: String,
    pub settings: toml::Table,
}

impl Profile {
    /// A new, empty profile stamped with the current schema version.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            schema_version: CURRENT_VERSION,
            name: name.into(),
            channels: Vec::new(),
            defaults: DefaultConfig::default(),
            kept: Vec::new(),
        }
    }

    /// Parse a profile from TOML text, enforcing schema-version compatibility
    /// (§72.1). The version is checked first, so a profile from another schema
    /// is refused for that rather than for keys this one does not have.
    ///
    /// Drops the warnings [`from_toml_with_warnings`](Self::from_toml_with_warnings)
    /// returns: use that where there is somewhere to say them.
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        Self::from_toml_with_warnings(text).map(|(profile, _)| profile)
    }

    /// [`from_toml`](Self::from_toml), and what loading had to give up.
    ///
    /// A Channel has one Display View, saved as `display.view`. A profile
    /// saved when it could have several, as a `views` list, still loads: the
    /// first view is kept, and each warning names a view or a `PauseDisplay`
    /// target that had to be dropped. A Channel that names a TCP Listener is
    /// left out, with a warning, since this build cannot receive on one.
    /// Saving writes the current form.
    pub fn from_toml_with_warnings(text: &str) -> Result<(Self, Vec<String>), ConfigError> {
        let mut doc: toml::Table = toml::from_str(text)?;
        match doc.get("schema_version") {
            None => return Err(ConfigError::MissingSchemaVersion),
            Some(toml::Value::Integer(found)) => {
                // Out of range is left to the typed parse, which says so.
                if let Ok(found) = u32::try_from(*found) {
                    check_version(found)?;
                }
            }
            // A wrong type is left to the typed parse, which names it.
            Some(_) => {}
        }
        // A TCP Listener Channel cannot be parsed, so it is taken out first.
        let tcp_warnings = legacy::drop_tcp_channels(&mut doc);
        let first = if tcp_warnings.is_empty() {
            toml::from_str::<Profile>(text)
        } else {
            doc.clone().try_into::<Profile>()
        };
        let (profile, mut warnings) = match first {
            Ok(profile) => (profile, Vec::new()),
            Err(error) => {
                // Only the old shape is rewritten. Any other failure is the
                // file's own, reported with the line it is on.
                let upgraded = legacy::upgrade(&mut doc);
                if !upgraded.changed {
                    // A channel that cannot be read is kept aside, so the
                    // others still load (§71); a problem outside the channels
                    // is the file's own.
                    return match keeping_unreadable_channels(doc) {
                        Some(profile) => {
                            check_version(profile.schema_version)?;
                            Ok((profile, tcp_warnings))
                        }
                        None => Err(error.into()),
                    };
                }
                // Upgraded, a channel can still be unreadable (a key since
                // removed, say), and is kept aside as above.
                let profile = match doc.clone().try_into::<Profile>() {
                    Ok(profile) => profile,
                    Err(error) => match keeping_unreadable_channels(doc) {
                        Some(profile) => profile,
                        None => return Err(error.into()),
                    },
                };
                (profile, upgraded.warnings)
            }
        };
        warnings.splice(0..0, tcp_warnings);
        check_version(profile.schema_version)?;
        Ok((profile, warnings))
    }

    /// Serialize this profile to TOML text. Kept channels are written after
    /// the others, with their settings as they were read.
    pub fn to_toml(&self) -> Result<String, ConfigError> {
        if self.kept.is_empty() {
            return Ok(toml::to_string_pretty(self)?);
        }
        let mut doc = toml::Table::try_from(self)?;
        let channels = doc
            .entry("channels")
            .or_insert_with(|| toml::Value::Array(Vec::new()));
        if let toml::Value::Array(channels) = channels {
            channels.extend(
                self.kept
                    .iter()
                    .map(|kept| toml::Value::Table(kept.settings.clone())),
            );
        }
        Ok(toml::to_string_pretty(&doc)?)
    }

    /// Load a profile from a file (§70). Does not start channels or touch
    /// interfaces — it only reads and validates the schema version.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Self::load_with_warnings(path).map(|(profile, _)| profile)
    }

    /// [`load`](Self::load), and the warnings of
    /// [`from_toml_with_warnings`](Self::from_toml_with_warnings).
    pub fn load_with_warnings(path: &Path) -> Result<(Self, Vec<String>), ConfigError> {
        Self::from_toml_with_warnings(&std::fs::read_to_string(path)?)
    }

    /// Save this profile to a file.
    ///
    /// The write is atomic: the text goes to a temp file beside the target,
    /// which is then renamed over it, so a crash mid-save leaves the previous
    /// profile whole. Each save gets its own temp file, so two saves racing on
    /// one path (the GUI and a CLI) never write into each other's.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let tmp = write_temp_sibling(path, &self.to_toml()?)?;
        if let Err(error) = rename_over(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(error.into());
        }
        Ok(())
    }

    /// This profile's channels as they will run: every profile-level default
    /// written into each channel that leaves that setting unset, so the
    /// channel carries its own explicit value and the `defaults` section is no
    /// longer needed. Order is kept. This is the one place defaults are
    /// resolved; both loaders and [`validate`](Self::validate) use it.
    ///
    /// The inherited settings are:
    /// - `retention`: a channel with no limit set takes the default's whole
    ///   retention. A channel with any limit of its own keeps only its own.
    /// - `display`: a channel whose display is the built-in default takes the
    ///   default's display. A channel cannot ask for the built-in display
    ///   while the profile default says otherwise.
    pub fn into_effective_channels(self) -> Vec<ChannelConfig> {
        let defaults = self.defaults;
        self.channels
            .into_iter()
            .map(|channel| effective_channel(channel, &defaults))
            .collect()
    }

    /// Validate every channel without starting anything (§71): the result of
    /// [`check_channels`](Self::check_channels) for each, by name.
    pub fn validate(&self) -> Vec<(String, Result<(), Vec<ChannelConfigError>>)> {
        self.clone()
            .check_channels()
            .into_iter()
            .map(|result| match result {
                Ok(checked) => (checked.get().name.as_str().to_string(), Ok(())),
                Err(skipped) => (skipped.name, Err(skipped.errors)),
            })
            .collect()
    }

    /// Check every channel as it will run (§71), in order. Each is judged on
    /// its own, so one invalid channel does not stop the others.
    ///
    /// Channel-name **uniqueness** (§6, ADR-014) is a rule across channels, so
    /// it is applied here rather than in [`check_channel`]: a name shared by two
    /// or more channels marks *every* channel carrying it, since the user must
    /// rename to tell them apart. Names compare case-insensitively, matching
    /// the filename collision they guard against.
    pub fn check_channels(self) -> Vec<Result<CheckedChannel, SkippedChannel>> {
        use std::collections::HashMap;
        let mut counts: HashMap<String, usize> = HashMap::new();
        for channel in &self.channels {
            *counts.entry(name_key(channel.name.as_str())).or_insert(0) += 1;
        }
        let defaults = self.defaults;
        let checked = self.channels.into_iter().map(|channel| {
            let name = channel.name.as_str().to_string();
            let duplicated = counts.get(&name_key(&name)).is_some_and(|&n| n > 1);
            // The settings as the profile wrote them, before the defaults, so a
            // channel kept for repair is saved back unchanged. A channel that
            // was read from TOML always serializes back.
            let settings = toml::Table::try_from(&channel).unwrap_or_default();
            match check_channel(channel, &defaults) {
                Ok(checked) if !duplicated => Ok(checked),
                result => {
                    let mut errors = result.err().unwrap_or_default();
                    if duplicated {
                        errors.push(ChannelConfigError::DuplicateChannelName);
                    }
                    Err(SkippedChannel {
                        name,
                        errors,
                        settings,
                    })
                }
            }
        });
        let unreadable = self.kept.into_iter().map(|kept| {
            Err(SkippedChannel {
                name: kept.name,
                errors: vec![ChannelConfigError::Unreadable(kept.why)],
                settings: kept.settings,
            })
        });
        checked.chain(unreadable).collect()
    }
}

/// A channel of a profile that could not be checked, why, and its settings as
/// the profile wrote them (§71).
#[derive(Clone, Debug, PartialEq)]
pub struct SkippedChannel {
    pub name: String,
    pub errors: Vec<ChannelConfigError>,
    pub settings: toml::Table,
}

impl SkippedChannel {
    /// This channel, kept for a save to write back unchanged.
    pub fn into_kept(self) -> KeptChannel {
        KeptChannel {
            why: describe_channel_errors(&self.errors),
            name: self.name,
            settings: self.settings,
        }
    }
}

/// `doc` as a profile with each channel that cannot be read kept aside, or
/// `None` when the problem is outside the channels.
fn keeping_unreadable_channels(mut doc: toml::Table) -> Option<Profile> {
    let channels = match doc.remove("channels") {
        Some(toml::Value::Array(channels)) => channels,
        _ => return None,
    };
    let mut profile: Profile = toml::Value::Table(doc).try_into().ok()?;
    for (index, value) in channels.into_iter().enumerate() {
        let toml::Value::Table(settings) = value else {
            return None;
        };
        match settings.clone().try_into::<ChannelConfig>() {
            Ok(channel) => profile.channels.push(channel),
            Err(error) => profile.kept.push(KeptChannel {
                name: settings
                    .get("name")
                    .and_then(toml::Value::as_str)
                    .map_or_else(|| format!("channel {}", index + 1), str::to_owned),
                why: format!("its settings could not be read: {}", error.message()),
                settings,
            }),
        }
    }
    Some(profile)
}

/// The form in which two channel names count as the same (§6, ADR-014).
/// Lower case is Unicode's, not ASCII's: "Über" and "über" are one file on
/// NTFS and on case-insensitive APFS (LC-14).
pub fn name_key(name: &str) -> String {
    name.to_lowercase()
}

/// An IP address as a profile writes it: IPv4, or IPv6 with or without the
/// brackets a socket address needs (`::`, `[::]`). The one parser for every
/// address field, so the check and the transport build agree.
pub fn parse_ip(text: &str) -> Option<std::net::IpAddr> {
    let text = text.trim();
    let bare = text
        .strip_prefix('[')
        .and_then(|t| t.strip_suffix(']'))
        .unwrap_or(text);
    bare.parse().ok()
}

/// A channel with each profile default written in where the channel leaves
/// that setting unset. See [`Profile::into_effective_channels`].
fn effective_channel(mut channel: ChannelConfig, defaults: &DefaultConfig) -> ChannelConfig {
    if channel.retention.is_unbounded() {
        if let Some(retention) = &defaults.retention {
            channel.retention = retention.clone();
        }
    }
    if channel.display == DisplayConfig::default() {
        if let Some(display) = &defaults.display {
            channel.display = display.clone();
        }
    }
    channel
}

/// Whether a Channel's name must be filesystem-safe (§59, §71). When a
/// recording rotates, the name becomes part of its generated filenames;
/// non-rotating recordings use a fixed destination path and do not constrain
/// it. Either recording can rotate (they are independent — ADR-013), so both
/// count. Whether it records on start does not matter: the Record toggle or a
/// match rule can begin it live.
pub fn name_must_be_filesystem_safe(channel: &ChannelConfig) -> bool {
    channel.raw_recording.file_rotation != FileRotationPolicy::None
        || channel.display_recording.file_rotation != FileRotationPolicy::None
}

/// Whether one channel passes [`check_channel`] (§71), without keeping the
/// checked copy.
pub fn validate_channel(
    channel: &ChannelConfig,
    defaults: &DefaultConfig,
) -> Result<(), Vec<ChannelConfigError>> {
    check_channel(channel.clone(), defaults).map(|_| ())
}

/// A channel that passed every per-channel check of §71, with the profile
/// defaults written in. Only [`check_channel`] makes one, so the runtime, whose
/// entry points take this type, never holds a channel that skipped the check.
/// Rules across channels, such as unique names, are the owner's to apply.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckedChannel(ChannelConfig);

impl CheckedChannel {
    pub fn get(&self) -> &ChannelConfig {
        &self.0
    }

    pub fn into_inner(self) -> ChannelConfig {
        self.0
    }
}

/// Check one channel as it will run (§71): `defaults` written in, then every
/// structural rule and limit. Resource existence (whether a COM port is
/// present) is left to Start. Every problem is returned, not just the first.
pub fn check_channel(
    channel: ChannelConfig,
    defaults: &DefaultConfig,
) -> Result<CheckedChannel, Vec<ChannelConfigError>> {
    let channel = canonical(effective_channel(channel, defaults));
    let errors = channel_errors(&channel);
    if errors.is_empty() {
        Ok(CheckedChannel(channel))
    } else {
        Err(errors)
    }
}

/// `channel` in the one form the runtime keeps: recording destinations
/// without the surrounding whitespace an editor keeps while a path is typed.
fn canonical(mut channel: ChannelConfig) -> ChannelConfig {
    fn trim(path: &mut Option<std::path::PathBuf>) {
        if let Some(text) = path.as_ref().and_then(|p| p.to_str()) {
            let trimmed = text.trim();
            if trimmed.len() != text.len() {
                *path = (!trimmed.is_empty()).then(|| std::path::PathBuf::from(trimmed));
            }
        }
    }
    trim(&mut channel.raw_recording.destination);
    trim(&mut channel.display_recording.destination);
    channel
}

/// Every per-channel problem of `channel`, which already has its defaults.
fn channel_errors(channel: &ChannelConfig) -> Vec<ChannelConfigError> {
    let mut errors = Vec::new();

    // The Channel Kind must match its interface.
    let kind_matches = matches!(
        (channel.kind, &channel.interface),
        (ChannelKind::Serial, InterfaceConfig::Serial(_))
            | (ChannelKind::Udp, InterfaceConfig::Udp(_))
    );
    if !kind_matches {
        errors.push(ChannelConfigError::KindInterfaceMismatch);
    }

    if let InterfaceConfig::Udp(udp) = &channel.interface {
        if udp.mode == UdpMode::Multicast
            && udp
                .multicast_group
                .as_deref()
                .is_none_or(|g| g.trim().is_empty())
        {
            errors.push(ChannelConfigError::MissingMulticastGroup);
        }
        // Not offered for unicast (§15, ADR-047).
        if udp.shared_port && udp.mode == UdpMode::Unicast {
            errors.push(ChannelConfigError::SharedPortUnicast);
        }
        if parse_ip(&udp.bind_address).is_none() {
            errors.push(ChannelConfigError::InvalidAddress {
                field: "bind address",
                value: udp.bind_address.clone(),
            });
        }
        if let Some(group) = udp
            .multicast_group
            .as_deref()
            .filter(|g| !g.trim().is_empty())
        {
            if !parse_ip(group).is_some_and(|ip| ip.is_multicast()) {
                errors.push(ChannelConfigError::InvalidAddress {
                    field: "multicast group",
                    value: group.to_string(),
                });
            }
        }
        // The transport joins a group on an IPv4 interface only.
        if let Some(iface) = udp.multicast_interface.as_deref() {
            if !parse_ip(iface).is_some_and(|ip| ip.is_ipv4()) {
                errors.push(ChannelConfigError::InvalidAddress {
                    field: "multicast interface",
                    value: iface.to_string(),
                });
            }
        }
    }

    if name_must_be_filesystem_safe(channel) && !is_filesystem_safe(channel.name.as_str()) {
        errors.push(ChannelConfigError::InvalidChannelName);
    }

    // Match Rules (§50.2, §165). A `BytePattern` with an empty pattern would match
    // everywhere (an empty needle is always found) — reject it.
    for (position, rule) in channel.match_rules.iter().enumerate() {
        match &rule.condition {
            MatchCondition::BytePattern { pattern } if pattern.is_empty() => {
                errors.push(ChannelConfigError::EmptyMatchPattern { position });
            }
            // An empty set can never fire: a rule that does nothing is a mistake.
            MatchCondition::AnyByte { bytes } if bytes.is_empty() => {
                errors.push(ChannelConfigError::EmptyByteSet { position });
            }
            _ => {}
        }
        for (index, action) in rule.actions.iter().enumerate() {
            if let MatchAction::Mark {
                timestamp:
                    Some(MarkTimestamp {
                        style: MarkTimestampStyle::NmeaZda { talker },
                        ..
                    }),
            } = action
            {
                if let Err(error) = crate::core::validate_zda_talker_id(talker) {
                    errors.push(ChannelConfigError::InvalidZdaTalkerId {
                        position,
                        action: index,
                        error,
                    });
                }
            }
        }
    }

    if let Some(size) = channel.display.view.font_size {
        if !limits::FONT_SIZE.contains(&size) {
            errors.push(ChannelConfigError::Limit(LimitError::FontSize {
                found: size.to_string(),
            }));
        }
    }

    // Retention must be bounded (§80).
    if channel.retention.is_unbounded() {
        errors.push(ChannelConfigError::UnboundedRetention);
    }

    // Limits (ADR-048, §71): the runtime refuses the same values at Start.
    let limits = channel
        .retention
        .limit_errors()
        .into_iter()
        .chain(limits::match_rule_errors(&channel.match_rules))
        .chain(limits::size_cap_error(
            "raw",
            channel.raw_recording.size_cap,
        ))
        .chain(limits::size_cap_error(
            "display",
            channel.display_recording.size_cap,
        ));
    errors.extend(limits.map(ChannelConfigError::Limit));
    errors
}

/// How long a save keeps retrying the rename over the profile. On Windows,
/// another program can hold a file it has just seen written: a virus scanner
/// or the search indexer opens it shared for reading only, and Windows then
/// refuses to replace it ("access denied") until it lets go, usually within
/// milliseconds. A refusal that lasts, such as a read-only profile, still
/// fails after this long.
const RENAME_PATIENCE: std::time::Duration = std::time::Duration::from_millis(500);

/// Rename `tmp` over `path`, waiting out another program's brief hold on
/// `path` (see [`RENAME_PATIENCE`]).
fn rename_over(tmp: &Path, path: &Path) -> std::io::Result<()> {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + RENAME_PATIENCE;
    let mut pause = Duration::from_millis(5);
    loop {
        match std::fs::rename(tmp, path) {
            Err(error) if held_by_another(&error) && Instant::now() + pause < deadline => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(100));
            }
            done => return done,
        }
    }
}

/// Whether a rename failed because another program holds the target:
/// Windows' access denied (5) or sharing violation (32). Elsewhere a rename
/// replaces an open file, so nothing is retried.
fn held_by_another(error: &std::io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32))
}

/// Write `text` to a new temp file beside `path` and return its path.
///
/// The process id and a per-process counter make the name unique, and
/// `create_new` refuses a name that is already taken rather than writing into
/// another save's file.
fn write_temp_sibling(path: &Path, text: &str) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut name = path.as_os_str().to_owned();
    name.push(format!(
        ".{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = std::path::PathBuf::from(name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    if let Err(error) = file.write_all(text.as_bytes()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(tmp)
}

/// Errors from loading or saving a profile (§72.1).
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("config I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("profile parse error: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("profile serialize error: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("profile schema version {found} is newer than this build supports ({supported})")]
    SchemaTooNew { found: u32, supported: u32 },
    #[error("profile schema version {found} is older than {supported} and has no migration")]
    SchemaTooOld { found: u32, supported: u32 },
    /// A profile that does not say its schema is not taken to be current
    /// (ADR-048).
    #[error("the profile has no schema_version: add `schema_version = {CURRENT_VERSION}`")]
    MissingSchemaVersion,
}

/// Schema-version compatibility (§72.1): equal loads; newer is refused;
/// older is refused (no migration exists for the v1 series yet).
fn check_version(found: u32) -> Result<(), ConfigError> {
    use std::cmp::Ordering::*;
    match found.cmp(&CURRENT_VERSION) {
        Equal => Ok(()),
        Greater => Err(ConfigError::SchemaTooNew {
            found,
            supported: CURRENT_VERSION,
        }),
        Less => Err(ConfigError::SchemaTooOld {
            found,
            supported: CURRENT_VERSION,
        }),
    }
}

/// A structural problem in one channel's configuration (§71).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChannelConfigError {
    #[error("channel kind does not match its interface configuration")]
    KindInterfaceMismatch,
    #[error("multicast UDP requires a multicast group address")]
    MissingMulticastGroup,
    #[error(
        "a shared port is offered for broadcast and multicast only: in unicast the OS \
         delivers each datagram to only one of the programs sharing the port"
    )]
    SharedPortUnicast,
    #[error("retention is unbounded: set a limit on the channel or in defaults")]
    UnboundedRetention,
    #[error(
        "channel name can't be used in a file name, and rotating recordings name their files \
         after it"
    )]
    InvalidChannelName,
    #[error("another channel has this name; names must be unique")]
    DuplicateChannelName,
    /// `position` is the rule's place in the channel's list, from 0.
    #[error("a match rule's byte pattern is empty; it would match at every byte")]
    EmptyMatchPattern { position: usize },
    #[error("a match rule's byte set is empty; it would never match")]
    EmptyByteSet { position: usize },
    #[error("the {field} \"{value}\" is not a valid address here")]
    InvalidAddress { field: &'static str, value: String },
    /// The channel's TOML could not be read as a channel at all.
    #[error("{0}")]
    Unreadable(String),
    /// `action` is the Mark's place in the rule's actions, from 0.
    #[error("invalid NMEA ZDA Mark talker ID: {error}")]
    InvalidZdaTalkerId {
        position: usize,
        action: usize,
        error: crate::core::ZdaTalkerIdError,
    },
    /// A setting outside its limit (ADR-048, §71).
    #[error(transparent)]
    Limit(LimitError),
}

/// A setting a [`ChannelConfigError`] is about, for the window to outline
/// (ADR-103).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigField {
    Name,
    BindAddress,
    MulticastGroup,
    MulticastInterface,
    SharedPort,
    Retention,
    FontSize,
    RawSizeCap,
    DisplaySizeCap,
    /// A part of the match rule at this place in the channel's list, from 0.
    Rule(usize, RulePart),
}

/// A part of a match rule. A Mark's settings carry the action's place in the
/// rule's actions, from 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RulePart {
    Name,
    Pattern,
    ByteSet,
    Quiet,
    Actions,
    ZdaTalker { action: usize },
    Separator { action: usize },
}

impl ChannelConfigError {
    /// The settings this problem is about; none for one about the channel as
    /// a whole. Two overlapping rules name both patterns.
    pub fn fields(&self) -> Vec<ConfigField> {
        use ConfigField as F;
        match self {
            Self::KindInterfaceMismatch | Self::Unreadable(_) => vec![],
            Self::MissingMulticastGroup => vec![F::MulticastGroup],
            Self::SharedPortUnicast => vec![F::SharedPort],
            Self::UnboundedRetention => vec![F::Retention],
            Self::InvalidChannelName | Self::DuplicateChannelName => vec![F::Name],
            Self::EmptyMatchPattern { position } => vec![F::Rule(*position, RulePart::Pattern)],
            Self::EmptyByteSet { position } => vec![F::Rule(*position, RulePart::ByteSet)],
            Self::InvalidAddress { field, .. } => match *field {
                "bind address" => vec![F::BindAddress],
                "multicast group" => vec![F::MulticastGroup],
                "multicast interface" => vec![F::MulticastInterface],
                _ => vec![],
            },
            Self::InvalidZdaTalkerId {
                position, action, ..
            } => vec![F::Rule(*position, RulePart::ZdaTalker { action: *action })],
            Self::Limit(limit) => limit.fields(),
        }
    }
}

impl LimitError {
    /// The settings this limit is about; none for a count of the channel's
    /// rules, or a queue's capacity.
    pub fn fields(&self) -> Vec<ConfigField> {
        use ConfigField as F;
        let part = |position: &usize, part| vec![F::Rule(*position, part)];
        match self {
            Self::Scrollback { .. } | Self::Diagnostics { .. } => vec![F::Retention],
            Self::MatchRules { .. } | Self::Capacity { .. } => vec![],
            Self::MatchPattern { position, .. } => part(position, RulePart::Pattern),
            Self::MatchActions { position, .. } => part(position, RulePart::Actions),
            Self::MatchByteSet { position, .. } => part(position, RulePart::ByteSet),
            Self::MarkSeparator {
                position, action, ..
            } => part(position, RulePart::Separator { action: *action }),
            Self::RuleName { position, .. } => part(position, RulePart::Name),
            Self::IdleTimeout { position, .. } => part(position, RulePart::Quiet),
            Self::FontSize { .. } => vec![F::FontSize],
            Self::TriggerOverlap {
                stop_position,
                begin_position,
                ..
            } => vec![
                F::Rule(*stop_position, RulePart::Pattern),
                F::Rule(*begin_position, RulePart::Pattern),
            ],
            Self::SizeCap { recording, .. } => match *recording {
                "raw" => vec![F::RawSizeCap],
                _ => vec![F::DisplaySizeCap],
            },
        }
    }
}

/// A Channel's problems as one line for a person to read: each message, joined
/// with "; ". The CLI and GUI print it when they skip a Channel (§71).
pub fn describe_channel_errors(errors: &[ChannelConfigError]) -> String {
    errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every problem either names the settings it is about, which the window
    /// outlines, or is on the short list of problems with none, which only
    /// the refusal gives (ADR-103). A new variant does not compile until
    /// [`ChannelConfigError::fields`] or [`LimitError::fields`] decides which.
    #[test]
    fn every_problem_names_its_settings_or_has_none() {
        use ConfigField as F;
        use RulePart as P;
        let limit = |error| ChannelConfigError::Limit(error);
        let rule = || "r".to_owned();
        let cases: Vec<(ChannelConfigError, Vec<ConfigField>)> = vec![
            (ChannelConfigError::KindInterfaceMismatch, vec![]),
            (
                ChannelConfigError::MissingMulticastGroup,
                vec![F::MulticastGroup],
            ),
            (ChannelConfigError::SharedPortUnicast, vec![F::SharedPort]),
            (ChannelConfigError::UnboundedRetention, vec![F::Retention]),
            (ChannelConfigError::InvalidChannelName, vec![F::Name]),
            (ChannelConfigError::DuplicateChannelName, vec![F::Name]),
            (
                ChannelConfigError::EmptyMatchPattern { position: 2 },
                vec![F::Rule(2, P::Pattern)],
            ),
            (
                ChannelConfigError::EmptyByteSet { position: 2 },
                vec![F::Rule(2, P::ByteSet)],
            ),
            (
                ChannelConfigError::InvalidAddress {
                    field: "bind address",
                    value: "x".to_owned(),
                },
                vec![F::BindAddress],
            ),
            (
                ChannelConfigError::InvalidAddress {
                    field: "multicast group",
                    value: "x".to_owned(),
                },
                vec![F::MulticastGroup],
            ),
            (
                ChannelConfigError::InvalidAddress {
                    field: "multicast interface",
                    value: "x".to_owned(),
                },
                vec![F::MulticastInterface],
            ),
            (ChannelConfigError::Unreadable("x".to_owned()), vec![]),
            (
                ChannelConfigError::InvalidZdaTalkerId {
                    position: 2,
                    action: 1,
                    error: crate::core::ZdaTalkerIdError::Empty,
                },
                vec![F::Rule(2, P::ZdaTalker { action: 1 })],
            ),
            (
                limit(LimitError::Scrollback { found: 0 }),
                vec![F::Retention],
            ),
            (
                limit(LimitError::Diagnostics {
                    severity: "event",
                    found: 0,
                }),
                vec![F::Retention],
            ),
            (
                limit(LimitError::MatchPattern {
                    rule: rule(),
                    position: 2,
                    found: 0,
                }),
                vec![F::Rule(2, P::Pattern)],
            ),
            (limit(LimitError::MatchRules { found: 0 }), vec![]),
            (
                limit(LimitError::MatchActions {
                    rule: rule(),
                    position: 2,
                    found: 0,
                }),
                vec![F::Rule(2, P::Actions)],
            ),
            (
                limit(LimitError::MatchByteSet {
                    rule: rule(),
                    position: 2,
                    found: 0,
                }),
                vec![F::Rule(2, P::ByteSet)],
            ),
            (
                limit(LimitError::MarkSeparator {
                    rule: rule(),
                    position: 2,
                    action: 1,
                    found: 0,
                }),
                vec![F::Rule(2, P::Separator { action: 1 })],
            ),
            (
                limit(LimitError::RuleName {
                    position: 2,
                    found: 0,
                }),
                vec![F::Rule(2, P::Name)],
            ),
            (
                limit(LimitError::IdleTimeout {
                    rule: rule(),
                    position: 2,
                    found: 0,
                }),
                vec![F::Rule(2, P::Quiet)],
            ),
            (
                limit(LimitError::FontSize {
                    found: "99".to_owned(),
                }),
                vec![F::FontSize],
            ),
            (
                limit(LimitError::TriggerOverlap {
                    stop: rule(),
                    begin: rule(),
                    stop_position: 3,
                    begin_position: 1,
                }),
                vec![F::Rule(3, P::Pattern), F::Rule(1, P::Pattern)],
            ),
            (
                limit(LimitError::SizeCap {
                    recording: "raw",
                    found: 0,
                }),
                vec![F::RawSizeCap],
            ),
            (
                limit(LimitError::SizeCap {
                    recording: "display",
                    found: 0,
                }),
                vec![F::DisplaySizeCap],
            ),
            (
                limit(LimitError::Capacity {
                    what: "x",
                    found: 0,
                    max: 1,
                }),
                vec![],
            ),
        ];
        for (error, fields) in cases {
            assert_eq!(error.fields(), fields, "{error}");
        }
    }

    /// Temp files a save left beside `path`.
    fn temp_siblings(path: &Path) -> Vec<std::path::PathBuf> {
        let prefix = format!("{}.", path.file_name().unwrap().to_string_lossy());
        std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|p| {
                let name = p.file_name().unwrap().to_string_lossy();
                name.starts_with(&prefix) && name.ends_with(".tmp")
            })
            .collect()
    }

    /// Saves racing on one path — say the GUI and a CLI saving the same
    /// profile — each succeed, and the file ends up holding one whole profile.
    #[test]
    fn concurrent_saves_to_one_path_each_land_whole() {
        let path = std::env::temp_dir().join(format!(
            "listener_concurrent_save_{}.toml",
            std::process::id()
        ));
        let writers: Vec<_> = (0..8)
            .map(|n| {
                let path = path.clone();
                std::thread::spawn(move || {
                    // Different lengths, so a torn write would not parse.
                    let mut profile = Profile::new(format!("writer {n}"));
                    profile.channels = vec![templates::udp_template(); n];
                    for _ in 0..25 {
                        profile.save(&path).unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }

        let loaded = Profile::load(&path).unwrap();
        assert!(loaded.name.starts_with("writer "));
        assert_eq!(temp_siblings(&path), Vec::<std::path::PathBuf>::new());
        let _ = std::fs::remove_file(&path);
    }

    /// Hold `path` open as a virus scanner or search indexer does: shared
    /// for reading only, so Windows refuses a rename over it.
    #[cfg(windows)]
    fn hold_open(path: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x1;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .unwrap()
    }

    /// A save outlasts another program holding the profile open briefly.
    #[cfg(windows)]
    #[test]
    fn a_save_waits_out_a_brief_hold_on_the_profile() {
        let path =
            std::env::temp_dir().join(format!("listener_held_save_{}.toml", std::process::id()));
        Profile::new("before").save(&path).unwrap();
        let held = hold_open(&path);
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            drop(held);
        });
        Profile::new("after").save(&path).unwrap();
        release.join().unwrap();
        assert_eq!(Profile::load(&path).unwrap().name, "after");
        assert_eq!(temp_siblings(&path), Vec::<std::path::PathBuf>::new());
        let _ = std::fs::remove_file(&path);
    }

    /// A hold that lasts still fails the save, within a bounded wait, and
    /// leaves no temp file behind.
    #[cfg(windows)]
    #[test]
    fn a_save_gives_up_on_a_lasting_hold() {
        let path =
            std::env::temp_dir().join(format!("listener_stuck_save_{}.toml", std::process::id()));
        Profile::new("before").save(&path).unwrap();
        let held = hold_open(&path);
        let started = std::time::Instant::now();
        assert!(Profile::new("after").save(&path).is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        drop(held);
        assert_eq!(temp_siblings(&path), Vec::<std::path::PathBuf>::new());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn empty_byte_pattern_match_rule_is_rejected() {
        let mut channel = templates::udp_template();
        channel.match_rules = vec![MatchRule {
            name: "everything".to_string(),
            condition: MatchCondition::BytePattern { pattern: vec![] },
            actions: vec![MatchAction::Mark { timestamp: None }],
            enabled: true,
        }];
        let errs = validate_channel(&channel, &DefaultConfig::default()).unwrap_err();
        assert!(errs.contains(&ChannelConfigError::EmptyMatchPattern { position: 0 }));

        // A non-empty pattern validates.
        channel.match_rules[0].condition = MatchCondition::BytePattern {
            pattern: b"GGA".to_vec(),
        };
        assert!(validate_channel(&channel, &DefaultConfig::default()).is_ok());
    }

    /// An empty byte set can never fire, so a profile holding one is refused
    /// as an empty pattern is.
    #[test]
    fn an_empty_byte_set_is_refused() {
        let mut channel = templates::udp_template();
        channel.match_rules = vec![MatchRule {
            name: "nothing".to_string(),
            condition: MatchCondition::AnyByte { bytes: vec![] },
            actions: vec![MatchAction::Mark { timestamp: None }],
            enabled: true,
        }];
        let errs = validate_channel(&channel, &DefaultConfig::default()).unwrap_err();
        assert!(errs.contains(&ChannelConfigError::EmptyByteSet { position: 0 }));

        channel.match_rules[0].condition = MatchCondition::AnyByte { bytes: vec![0x1B] };
        assert!(validate_channel(&channel, &DefaultConfig::default()).is_ok());
    }

    #[test]
    fn match_rules_round_trip_through_toml() {
        let mut profile = Profile::new("rules");
        let mut channel = templates::serial_template();
        channel.match_rules = vec![
            MatchRule {
                name: "GGA mark".to_string(),
                condition: MatchCondition::BytePattern {
                    pattern: b"$GPGGA".to_vec(),
                },
                // A timestamped Mark with a separator, so the full MarkTimestamp
                // shape (incl. the additive `separator`) round-trips (§72.1).
                actions: vec![MatchAction::Mark {
                    timestamp: Some(MarkTimestamp {
                        position: MarkPosition::After,
                        style: MarkTimestampStyle::Plain {},
                        format: crate::core::TimestampConfig {
                            include_date: false,
                            include_millis: true,
                            include_timezone: false,
                        },
                        separator: ", ".to_string(),
                    }),
                }],
                enabled: true,
            },
            MatchRule {
                name: "go quiet".to_string(),
                condition: MatchCondition::Idle { timeout_ms: 5_000 },
                actions: vec![
                    MatchAction::Notify {
                        severity: crate::diagnostics::DiagnosticSeverity::Warning,
                    },
                    MatchAction::Record {
                        target: RecordTarget::Both,
                        control: RecordControl::Begin,
                    },
                    MatchAction::PauseDisplay {},
                ],
                enabled: false,
            },
            MatchRule {
                name: "noise".to_string(),
                condition: MatchCondition::AnyByte {
                    bytes: vec![0x00, 0x1B, 0x7F],
                },
                actions: vec![MatchAction::Notify {
                    severity: crate::diagnostics::DiagnosticSeverity::Warning,
                }],
                enabled: true,
            },
        ];
        profile.channels = vec![channel];
        let toml = profile.to_toml().expect("serialize");
        let parsed = Profile::from_toml(&toml).expect("round trip");
        assert_eq!(parsed, profile);
    }

    #[test]
    fn a_shared_port_is_offered_for_broadcast_and_multicast_only() {
        let old: UdpConfig =
            toml::from_str("bind_address = '0.0.0.0'\nport = 9000\nmode = 'Broadcast'\n").unwrap();
        assert!(!old.shared_port, "off by default");

        let mut channel = templates::udp_template();
        let InterfaceConfig::Udp(udp) = &mut channel.interface else {
            unreachable!("the UDP template is UDP")
        };
        udp.port = 9000;
        udp.shared_port = true;
        udp.mode = UdpMode::Broadcast;
        assert_eq!(
            validate_channel(&channel, &DefaultConfig::default()),
            Ok(())
        );

        let InterfaceConfig::Udp(udp) = &mut channel.interface else {
            unreachable!("the UDP template is UDP")
        };
        udp.mode = UdpMode::Unicast;
        assert_eq!(
            validate_channel(&channel, &DefaultConfig::default()),
            Err(vec![ChannelConfigError::SharedPortUnicast])
        );
    }

    /// Reconnect is on unless a profile turns it off (ADR-081): in a new
    /// channel, and in a profile that leaves out the table or its key.
    #[test]
    fn reconnect_is_on_unless_turned_off() {
        use crate::config::ReconnectPolicy;
        assert!(templates::udp_template().reconnect.enabled, "a new channel");
        assert!(
            templates::serial_template().reconnect.enabled,
            "a new channel"
        );
        assert!(ReconnectPolicy::default().enabled, "the table left out");
        let parse = |text: &str| toml::from_str::<ReconnectPolicy>(text).unwrap().enabled;
        assert!(parse(""), "the key left out");
        assert!(!parse("enabled = false"), "turned off");
    }

    #[test]
    fn mark_timestamp_without_style_defaults_to_plain() {
        let timestamp: MarkTimestamp = toml::from_str("separator = ' '").unwrap();
        assert_eq!(timestamp.style, MarkTimestampStyle::Plain {});
    }

    #[test]
    fn zda_mark_style_round_trips_and_defaults_its_talker() {
        let timestamp = MarkTimestamp {
            position: MarkPosition::After,
            style: MarkTimestampStyle::NmeaZda {
                talker: "RECEIVER_A".to_string(),
            },
            format: crate::core::TimestampConfig {
                include_millis: true,
                ..Default::default()
            },
            separator: "\r\n".to_string(),
        };
        let text = toml::to_string(&timestamp).unwrap();
        assert_eq!(toml::from_str::<MarkTimestamp>(&text).unwrap(), timestamp);

        let defaulted: MarkTimestamp = toml::from_str("[style]\nkind = 'nmea_zda'").unwrap();
        assert_eq!(
            defaulted.style,
            MarkTimestampStyle::NmeaZda {
                talker: "GP".to_string()
            }
        );
    }

    #[test]
    fn channel_validation_accepts_long_zda_talkers_and_rejects_unsafe_ones() {
        let mut channel = templates::udp_template();
        channel.match_rules.push(MatchRule {
            name: "zda".to_string(),
            condition: MatchCondition::BytePattern {
                pattern: b"$GP".to_vec(),
            },
            actions: vec![MatchAction::Mark {
                timestamp: Some(MarkTimestamp {
                    style: MarkTimestampStyle::NmeaZda {
                        talker: "CUSTOM_RECEIVER".to_string(),
                    },
                    ..Default::default()
                }),
            }],
            enabled: true,
        });
        assert!(validate_channel(&channel, &DefaultConfig::default()).is_ok());

        let MatchAction::Mark {
            timestamp: Some(timestamp),
        } = &mut channel.match_rules[0].actions[0]
        else {
            panic!("test rule must contain a timestamped Mark");
        };
        timestamp.style = MarkTimestampStyle::NmeaZda {
            talker: "BAD,ID".to_string(),
        };
        let errors = validate_channel(&channel, &DefaultConfig::default()).unwrap_err();
        assert!(errors.iter().any(|error| matches!(
            error,
            ChannelConfigError::InvalidZdaTalkerId {
                error: crate::core::ZdaTalkerIdError::InvalidCharacter(','),
                ..
            }
        )));
    }

    #[test]
    fn recording_defaults_arm_a_new_channel() {
        // New channels are ready to record once asked: a writable home-area
        // destination, Hourly rotation, Append on-exists — both taps (ADR-013).
        // Recording itself stays off until the user enables it.
        use crate::record::{FileRotationPolicy, OverwritePolicy};
        let raw = RawRecordingConfig::default();
        assert!(raw.destination.is_some(), "a writable default destination");
        assert_eq!(raw.overwrite_policy, OverwritePolicy::AppendIfExists);
        assert_eq!(raw.file_rotation, FileRotationPolicy::Hourly);
        assert!(!raw.enabled);

        let disp = DisplayRecordingConfig::default();
        assert_eq!(disp.destination, raw.destination, "shared default folder");
        assert_eq!(disp.overwrite_policy, OverwritePolicy::AppendIfExists);
        assert_eq!(disp.file_rotation, FileRotationPolicy::Hourly);
        assert!(!disp.enabled);
    }

    #[test]
    fn a_display_recording_saved_without_mark_gaps_loads_with_it_on() {
        // A profile from before the option existed gets the gap lines; one that
        // turns them off keeps that choice through a save and a load.
        let old: DisplayRecordingConfig = toml::from_str("enabled = true\n").unwrap();
        assert!(old.mark_gaps);
        assert!(DisplayRecordingConfig::default().mark_gaps);

        let off = DisplayRecordingConfig {
            mark_gaps: false,
            ..DisplayRecordingConfig::default()
        };
        let text = toml::to_string(&off).unwrap();
        assert!(
            !toml::from_str::<DisplayRecordingConfig>(&text)
                .unwrap()
                .mark_gaps
        );
    }

    fn udp_with(edit: impl FnOnce(&mut schema::UdpConfig)) -> ChannelConfig {
        let mut channel = templates::udp_template();
        if let InterfaceConfig::Udp(udp) = &mut channel.interface {
            edit(udp);
        }
        channel
    }

    fn errors_of(channel: ChannelConfig) -> Vec<ChannelConfigError> {
        check_channel(channel, &DefaultConfig::default())
            .err()
            .unwrap_or_default()
    }

    /// LC-5: every marker line and Notify line copies the rule's name, so a
    /// name without a limit unbounds the work of one read.
    #[test]
    fn a_rule_name_past_its_limit_is_refused() {
        let mut channel = templates::udp_template();
        channel.match_rules.push(MatchRule {
            name: "n".repeat(limits::MAX_RULE_NAME_BYTES + 1),
            condition: MatchCondition::BytePattern {
                pattern: b"$".to_vec(),
            },
            actions: Vec::new(),
            enabled: true,
        });
        let errors = errors_of(channel);
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ChannelConfigError::Limit(LimitError::RuleName { .. }))),
            "{errors:?}"
        );
    }

    /// LC-10: at 0 every read is its own quiet episode.
    #[test]
    fn a_quiet_rule_needs_a_timeout_from_a_tenth_of_a_second_to_a_day() {
        for (timeout_ms, ok) in [(0, false), (99, false), (100, true), (86_400_001, false)] {
            let mut channel = templates::udp_template();
            channel.match_rules.push(MatchRule {
                name: "quiet".into(),
                condition: MatchCondition::Idle { timeout_ms },
                actions: Vec::new(),
                enabled: true,
            });
            assert_eq!(errors_of(channel).is_empty(), ok, "{timeout_ms} ms");
        }
    }

    /// LP-3: "nan" parses as an f32 and was saved into the profile.
    #[test]
    fn a_font_size_must_be_a_real_size() {
        for (size, ok) in [
            (f32::NAN, false),
            (f32::INFINITY, false),
            (5.0, false),
            (13.0, true),
        ] {
            let mut channel = templates::udp_template();
            channel.display.view.font_size = Some(size);
            assert_eq!(errors_of(channel).is_empty(), ok, "{size}");
        }
    }

    /// LC-10, LR-9: addresses are parsed by one parser, which takes IPv6 with
    /// or without brackets; a multicast group must be one.
    #[test]
    fn addresses_are_checked_by_the_parser_the_transport_uses() {
        for bind in ["0.0.0.0", "::", "[::]", "fe80::1"] {
            assert!(
                errors_of(udp_with(|u| u.bind_address = bind.into())).is_empty(),
                "{bind}"
            );
        }
        assert!(!errors_of(udp_with(|u| u.bind_address = "localhost".into())).is_empty());
        let group = |g: &str| {
            udp_with(|u| {
                u.mode = UdpMode::Multicast;
                u.multicast_group = Some(g.into());
            })
        };
        assert!(errors_of(group("239.1.2.3")).is_empty());
        assert!(
            !errors_of(group("192.168.1.5")).is_empty(),
            "not a multicast group"
        );
        assert!(!errors_of(udp_with(|u| u.multicast_interface = Some("::1".into()))).is_empty());
    }

    /// Generated checked profiles survive a save and a load.
    mod generated {
        use super::*;
        use proptest::prelude::*;

        fn rule() -> impl Strategy<Value = MatchRule> {
            (
                "[a-z ]{0,12}",
                prop_oneof![
                    proptest::collection::vec(any::<u8>(), 1..8)
                        .prop_map(|pattern| MatchCondition::BytePattern { pattern }),
                    proptest::collection::vec(any::<u8>(), 1..6)
                        .prop_map(|bytes| MatchCondition::AnyByte { bytes }),
                    limits::IDLE_TIMEOUT_MS
                        .prop_map(|timeout_ms| MatchCondition::Idle { timeout_ms }),
                ],
                any::<bool>(),
            )
                .prop_map(|(name, condition, enabled)| MatchRule {
                    name,
                    condition,
                    actions: Vec::new(),
                    enabled,
                })
        }

        fn channel() -> impl Strategy<Value = ChannelConfig> {
            (
                any::<bool>(),
                "[A-Za-z][A-Za-z0-9_]{0,10}",
                1u16..,
                proptest::collection::vec(rule(), 0..4),
                proptest::option::of(1usize..=limits::MAX_SCROLLBACK_BYTES),
                proptest::option::of(limits::FONT_SIZE),
            )
                .prop_map(|(serial, name, port, rules, bytes, font)| {
                    let mut channel = if serial {
                        templates::serial_template()
                    } else {
                        templates::udp_template()
                    };
                    channel.name = crate::core::ChannelName::new(&name);
                    if let InterfaceConfig::Udp(udp) = &mut channel.interface {
                        udp.port = port;
                    }
                    channel.match_rules = rules;
                    if bytes.is_some() {
                        channel.retention.byte_limit = bytes;
                    }
                    channel.display.view.font_size = font;
                    channel
                })
        }

        proptest! {
            /// What a profile means survives a save and a load: the same
            /// channels pass the check, unchanged. (The TOML text is not kept:
            /// saving writes its own canonical form.)
            #[test]
            fn a_checked_profile_round_trips(channels in proptest::collection::vec(channel(), 0..4)) {
                let mut profile = Profile::new("generated");
                profile.channels = channels;
                let checked: Vec<CheckedChannel> =
                    profile.clone().check_channels().into_iter().filter_map(Result::ok).collect();
                profile.channels = checked.iter().map(|c| c.get().clone()).collect();
                let again = Profile::from_toml(&profile.to_toml().unwrap()).unwrap();
                let reloaded: Vec<CheckedChannel> =
                    again.check_channels().into_iter().filter_map(Result::ok).collect();
                prop_assert_eq!(reloaded, checked);
            }
        }
    }

    /// A channel that cannot be read no longer fails the whole profile: the
    /// others load, and a save writes it back as it was read.
    #[test]
    fn an_unreadable_channel_is_kept_and_saved_back() {
        let mut profile = Profile::new("kept");
        profile.channels = vec![templates::udp_template()];
        let mut text = profile.to_toml().unwrap();
        text.push_str("\n[[channels]]\nname = \"Broken\"\nkind = \"Udp\"\nno_such_key = 1\n");
        let loaded = Profile::from_toml(&text).unwrap();
        assert_eq!(loaded.channels.len(), 1);
        assert_eq!(loaded.kept.len(), 1);
        assert_eq!(loaded.kept[0].name, "Broken");

        let saved = loaded.to_toml().unwrap();
        let again = Profile::from_toml(&saved).unwrap();
        assert_eq!(again.kept[0].settings, loaded.kept[0].settings);
        let results = again.check_channels();
        assert!(results[0].is_ok());
        assert!(matches!(
            &results[1],
            Err(skipped) if skipped.name == "Broken"
        ));
    }

    /// A channel that reads but fails its check keeps its settings as the
    /// profile wrote them, for a save to write back.
    #[test]
    fn a_channel_that_fails_its_check_keeps_its_settings() {
        let mut bad = templates::udp_template();
        bad.retention = RetentionConfig::default();
        let mut profile = Profile::new("kept");
        profile.channels = vec![bad.clone()];
        let skipped = profile.check_channels().remove(0).unwrap_err();
        let kept = skipped.into_kept();
        assert_eq!(kept.settings, toml::Table::try_from(&bad).unwrap());
        assert!(kept.why.contains("retention"), "{}", kept.why);
    }

    /// LP-2: the editor stores a destination as typed; the check keeps it
    /// without the surrounding whitespace, and a space inside it survives.
    #[test]
    fn a_recording_destination_is_kept_trimmed() {
        let mut channel = templates::udp_template();
        channel.raw_recording.destination = Some(" C:\\My Logs\\gps.raw ".into());
        let checked = check_channel(channel, &DefaultConfig::default()).unwrap();
        assert_eq!(
            checked.get().raw_recording.destination,
            Some("C:\\My Logs\\gps.raw".into())
        );
    }

    /// LC-14: names fold Unicode case, as NTFS and case-insensitive APFS do.
    #[test]
    fn names_differing_only_in_unicode_case_are_duplicates() {
        let mut profile = Profile::new("names");
        let mut a = templates::udp_template();
        a.name = crate::core::ChannelName::new("Über");
        let mut b = templates::udp_template();
        b.name = crate::core::ChannelName::new("über");
        profile.channels = vec![a, b];
        assert!(profile.validate().iter().all(|(_, result)| result.is_err()));
    }

    #[test]
    fn templates_are_valid() {
        let mut profile = Profile::new("templates");
        profile.channels = vec![templates::serial_template(), templates::udp_template()];
        for (name, result) in profile.validate() {
            assert!(result.is_ok(), "{name} should be valid: {result:?}");
        }
    }

    #[test]
    fn newer_schema_version_is_refused() {
        let toml = format!("schema_version = {}\nname = \"x\"\n", CURRENT_VERSION + 1);
        assert!(matches!(
            Profile::from_toml(&toml),
            Err(ConfigError::SchemaTooNew { .. })
        ));
    }

    #[test]
    fn older_schema_version_is_refused() {
        let toml = "schema_version = 0\nname = \"x\"\n";
        assert!(matches!(
            Profile::from_toml(toml),
            Err(ConfigError::SchemaTooOld { .. })
        ));
    }

    /// A profile as an older build saved it: one UDP Channel with `display`
    /// lines and `rules` appended.
    fn old_profile(display: &str, rules: &str) -> String {
        format!(
            r#"schema_version = 3
name = "old"

[[channels]]
name = "GPS"
kind = "Udp"

[channels.interface]
type = "Udp"
bind_address = "0.0.0.0"
port = 10110
mode = "Unicast"

{display}

[channels.retention]
byte_limit = 65536

{rules}
"#
        )
    }

    const HEX_VIEW: &str = r#"
[[channels.display.views]]
mode = "Hex"
encoding = "Ascii"
character_rendering = "Token"
font_size = 15.0
"#;

    fn hex_view() -> DisplayViewConfig {
        DisplayViewConfig {
            mode: crate::display::DisplayMode::Hex,
            encoding: crate::display::DisplayEncoding::Ascii,
            character_rendering: crate::display::CharacterRendering::Token,
            font_size: Some(15.0),
            ..DisplayViewConfig::default()
        }
    }

    #[test]
    fn an_old_profile_with_one_view_loads_with_the_same_view_and_no_warning() {
        let rules = r#"
[[channels.match_rules]]
name = "freeze"
condition = { kind = "Idle", timeout_ms = 1000 }
actions = [{ kind = "PauseDisplay", view = 0 }, { kind = "Notify", severity = "Event" }]
"#;
        let (profile, warnings) =
            Profile::from_toml_with_warnings(&old_profile(HEX_VIEW, rules)).unwrap();
        assert_eq!(warnings, Vec::<String>::new());
        let channel = &profile.channels[0];
        assert_eq!(channel.display.view, hex_view());
        assert_eq!(
            channel.match_rules[0].actions[0],
            MatchAction::PauseDisplay {}
        );
        assert_eq!(channel.match_rules[0].actions.len(), 2);
    }

    #[test]
    fn an_old_profile_with_several_views_keeps_the_first_and_warns() {
        let views = format!(
            "{HEX_VIEW}\n[[channels.display.views]]\nmode = \"Raw\"\nencoding = \"Utf8\"\n\
             character_rendering = \"Native\"\n\n\
             [[channels.display.views]]\nmode = \"Rendered\"\nencoding = \"Utf8\"\n\
             character_rendering = \"Glyph\"\n"
        );
        let (profile, warnings) =
            Profile::from_toml_with_warnings(&old_profile(&views, "")).unwrap();
        assert_eq!(profile.channels[0].display.view, hex_view());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("channel \"GPS\""), "{warnings:?}");
        assert!(warnings[0].contains("had 3 display views"), "{warnings:?}");
        assert!(warnings[0].contains("other 2 dropped"), "{warnings:?}");
    }

    /// An old-shape profile goes through the upgrade; a channel still unreadable
    /// after it (here a removed key, ADR-090) is kept for repair like any
    /// other (ADR-088), rather than failing the whole load.
    #[test]
    fn an_old_profile_keeps_a_channel_still_unreadable_after_the_upgrade() {
        let view = format!("{HEX_VIEW}wrapping = true\n");
        let (profile, _) = Profile::from_toml_with_warnings(&old_profile(&view, ""))
            .expect("the profile loads, keeping the channel aside");
        assert!(profile.channels.is_empty());
        assert_eq!(profile.kept.len(), 1);
    }

    #[test]
    fn an_old_profile_with_an_empty_view_list_takes_the_default_view() {
        let (profile, warnings) =
            Profile::from_toml_with_warnings(&old_profile("[channels.display]\nviews = []", ""))
                .unwrap();
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(profile.channels[0].display, DisplayConfig::default());
        assert_eq!(
            profile.channels[0].display.view,
            DisplayViewConfig::default()
        );
    }

    #[test]
    fn an_old_pause_action_naming_a_later_view_is_removed_with_a_warning() {
        let rules = r#"
[[channels.match_rules]]
name = "freeze"
condition = { kind = "Idle", timeout_ms = 1000 }
actions = [{ kind = "PauseDisplay", view = 1 }, { kind = "Notify", severity = "Event" }]
"#;
        let (profile, warnings) =
            Profile::from_toml_with_warnings(&old_profile(HEX_VIEW, rules)).unwrap();
        assert_eq!(profile.channels[0].match_rules[0].actions.len(), 1);
        assert!(matches!(
            profile.channels[0].match_rules[0].actions[0],
            MatchAction::Notify { .. }
        ));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("rule \"freeze\""), "{warnings:?}");
        assert!(warnings[0].contains("display view 1"), "{warnings:?}");
    }

    #[test]
    fn an_old_profile_saves_in_the_new_form_and_that_loads_to_the_same_profile() {
        let (old, _) = Profile::from_toml_with_warnings(&old_profile(HEX_VIEW, "")).unwrap();
        let saved = old.to_toml().unwrap();
        assert!(saved.contains("[channels.display.view]"), "{saved}");
        assert!(!saved.contains("views"), "{saved}");
        let (reloaded, warnings) = Profile::from_toml_with_warnings(&saved).unwrap();
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(reloaded, old);
    }

    #[test]
    fn the_new_form_round_trips() {
        let mut channel = templates::udp_template();
        channel.display.view = hex_view();
        channel.display.view.hex_grouping = HexGrouping {
            bytes_per_group: 4,
            groups_per_line: 2,
        };
        let mut profile = Profile::new("new");
        profile.channels = vec![channel];
        let (loaded, warnings) =
            Profile::from_toml_with_warnings(&profile.to_toml().unwrap()).unwrap();
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(loaded, profile);
    }

    #[test]
    fn an_old_profile_default_display_is_upgraded_too() {
        let text =
            "schema_version = 3\nname = \"d\"\n\n[[defaults.display.views]]\nmode = \"Hex\"\n\
             encoding = \"Ascii\"\ncharacter_rendering = \"Token\"\n\
             font_size = 15.0\n\n[[defaults.display.views]]\nmode = \"Raw\"\n\
             encoding = \"Utf8\"\ncharacter_rendering = \"Native\"\n";
        let (profile, warnings) = Profile::from_toml_with_warnings(text).unwrap();
        assert_eq!(profile.defaults.display.unwrap().view, hex_view());
        assert!(
            warnings[0].contains("the profile's defaults"),
            "{warnings:?}"
        );
    }

    /// The upgrade rewrites only the old shape: a misspelled key in a channel
    /// is still the channel's own fault, kept aside with the key named, as in
    /// a current-shape profile (ADR-088).
    #[test]
    fn an_old_profile_with_a_misspelled_key_keeps_that_channel_aside() {
        let text = old_profile(HEX_VIEW, "").replace("byte_limit", "byte_limt");
        let profile = Profile::from_toml(&text).expect("the profile loads");
        assert!(profile.channels.is_empty());
        assert_eq!(profile.kept.len(), 1);
        assert!(
            profile.kept[0].why.contains("byte_limt"),
            "{}",
            profile.kept[0].why
        );
    }

    #[test]
    fn missing_additive_fields_default_in() {
        // Only the required fields are present; everything else defaults (§72.1).
        let toml = "schema_version = 3\nname = \"minimal\"\n";
        let profile = Profile::from_toml(toml).expect("defaults fill in");
        assert_eq!(profile.schema_version, CURRENT_VERSION);
        assert!(profile.channels.is_empty());
        assert_eq!(profile.defaults, DefaultConfig::default());
    }

    /// ADR-048: a profile without `schema_version` is not taken to be current.
    #[test]
    fn a_missing_schema_version_is_refused() {
        let err = Profile::from_toml("name = \"x\"\n").unwrap_err();
        assert!(matches!(err, ConfigError::MissingSchemaVersion));
        assert_eq!(
            err.to_string(),
            "the profile has no schema_version: add `schema_version = 3`"
        );
    }

    /// A profile that uses every profile type, so a misspelled key can be put
    /// in each.
    fn every_type() -> Profile {
        use crate::core::ChannelName;
        use crate::diagnostics::DiagnosticSeverity;

        let mut udp = templates::udp_template();
        udp.name = ChannelName::new("udp");
        udp.match_rules = vec![
            MatchRule {
                name: "gga".to_owned(),
                condition: MatchCondition::BytePattern {
                    pattern: b"$GPGGA".to_vec(),
                },
                actions: vec![
                    MatchAction::Record {
                        target: RecordTarget::Raw,
                        control: RecordControl::Begin,
                    },
                    MatchAction::Mark {
                        timestamp: Some(MarkTimestamp {
                            style: MarkTimestampStyle::NmeaZda {
                                talker: "GP".to_owned(),
                            },
                            ..MarkTimestamp::default()
                        }),
                    },
                    MatchAction::Notify {
                        severity: DiagnosticSeverity::Warning,
                    },
                    MatchAction::PauseDisplay {},
                    MatchAction::Mark {
                        timestamp: Some(MarkTimestamp::default()),
                    },
                ],
                enabled: true,
            },
            MatchRule {
                name: "quiet".to_owned(),
                condition: MatchCondition::Idle { timeout_ms: 1_000 },
                actions: Vec::new(),
                enabled: true,
            },
        ];
        let mut serial = templates::serial_template();
        serial.name = ChannelName::new("serial");

        let mut profile = Profile::new("every type");
        profile.channels = vec![udp, serial];
        profile.defaults = DefaultConfig {
            display: Some(DisplayConfig::default()),
            retention: Some(RetentionConfig::with_byte_limit(1_000)),
        };
        profile
    }

    /// ADR-048: an unknown key is refused in every profile type, and the
    /// message names it and its line. Serde's deny-unknown-fields support is
    /// partial for internally tagged enums, so each type is tried, not one.
    #[test]
    fn a_misspelled_key_is_refused_wherever_it_is() {
        let text = every_type().to_toml().unwrap();
        Profile::from_toml(&text).expect("the profile without a misspelling loads");
        let doc: toml::Value = toml::from_str(&text).unwrap();

        // (where, the type found there)
        let cases = [
            ("", "Profile"),
            ("channels.0", "ChannelConfig"),
            ("channels.0.interface", "UdpConfig"),
            ("channels.1.interface", "SerialConfig"),
            ("channels.0.reconnect", "ReconnectPolicy"),
            ("channels.0.display", "DisplayConfig"),
            ("channels.0.display.view", "DisplayViewConfig"),
            ("channels.0.display.view.hex_grouping", "HexGrouping"),
            ("channels.0.raw_recording", "RawRecordingConfig"),
            ("channels.0.display_recording", "DisplayRecordingConfig"),
            ("channels.0.retention", "RetentionConfig"),
            ("channels.0.match_rules.0", "MatchRule"),
            (
                "channels.0.match_rules.0.condition",
                "MatchCondition::BytePattern",
            ),
            ("channels.0.match_rules.1.condition", "MatchCondition::Idle"),
            ("channels.0.match_rules.0.actions.0", "MatchAction::Record"),
            ("channels.0.match_rules.0.actions.1", "MatchAction::Mark"),
            (
                "channels.0.match_rules.0.actions.1.timestamp",
                "MarkTimestamp",
            ),
            (
                "channels.0.match_rules.0.actions.1.timestamp.style",
                "MarkTimestampStyle::NmeaZda",
            ),
            (
                "channels.0.match_rules.0.actions.1.timestamp.format",
                "TimestampConfig",
            ),
            ("channels.0.match_rules.0.actions.2", "MatchAction::Notify"),
            (
                "channels.0.match_rules.0.actions.3",
                "MatchAction::PauseDisplay",
            ),
            (
                "channels.0.match_rules.0.actions.4.timestamp.style",
                "MarkTimestampStyle::Plain",
            ),
            ("defaults", "DefaultConfig"),
            ("defaults.display", "DisplayConfig in defaults"),
            ("defaults.retention", "RetentionConfig in defaults"),
        ];
        for (path, kind) in cases {
            let mut misspelled = doc.clone();
            let mut table = &mut misspelled;
            for step in path.split('.').filter(|step| !step.is_empty()) {
                table = match step.parse::<usize>() {
                    Ok(index) => &mut table[index],
                    Err(_) => &mut table[step],
                };
            }
            table
                .as_table_mut()
                .unwrap_or_else(|| panic!("{kind}: {path} is not a table"))
                .insert("misspelled_key".to_owned(), toml::Value::Integer(1));
            let text = toml::to_string(&misspelled).unwrap();
            // Inside a channel, the key keeps that channel from loading and
            // the reason names it; the others still load (§71). Anywhere
            // else it is the file's own problem, refused with its line.
            if path.starts_with("channels.") {
                let profile = Profile::from_toml(&text)
                    .unwrap_or_else(|e| panic!("{kind}: the other channels load: {e}"));
                assert_eq!(profile.kept.len(), 1, "{kind}: the channel is kept");
                assert!(
                    profile.kept[0]
                        .why
                        .contains("unknown field `misspelled_key`"),
                    "{kind}: {}",
                    profile.kept[0].why
                );
                continue;
            }
            let err = Profile::from_toml(&text)
                .expect_err(&format!("{kind} accepted an unknown key"))
                .to_string();
            assert!(
                err.contains("unknown field `misspelled_key`"),
                "{kind}: {err}"
            );
            assert!(err.contains(" at line "), "{kind}: no line in {err}");
        }
    }

    /// ADR-048, §71: a profile holding a value past a limit names it.
    #[test]
    fn a_setting_past_its_limit_is_rejected_with_the_limit() {
        let mut channel = templates::udp_template();
        channel.retention.byte_limit = Some(limits::MAX_SCROLLBACK_BYTES + 1);
        channel.raw_recording.size_cap = Some(1024);
        channel.match_rules = vec![MatchRule {
            name: "long".to_owned(),
            condition: MatchCondition::BytePattern {
                pattern: vec![b'x'; limits::MAX_MATCH_PATTERN_BYTES + 1],
            },
            actions: Vec::new(),
            enabled: true,
        }];
        let errors = validate_channel(&channel, &DefaultConfig::default()).unwrap_err();
        let limits: Vec<&LimitError> = errors
            .iter()
            .filter_map(|error| match error {
                ChannelConfigError::Limit(limit) => Some(limit),
                _ => None,
            })
            .collect();
        assert!(
            matches!(limits[0], LimitError::Scrollback { .. }),
            "{errors:?}"
        );
        assert!(
            matches!(limits[1], LimitError::MatchPattern { .. }),
            "{errors:?}"
        );
        assert!(
            matches!(limits[2], LimitError::SizeCap { .. }),
            "{errors:?}"
        );
        assert_eq!(limits.len(), 3, "{errors:?}");
        // The message is the limit's own: it says what to change.
        assert_eq!(
            ChannelConfigError::Limit(limits[0].clone()).to_string(),
            limits[0].to_string()
        );
    }

    #[test]
    fn channel_errors_read_as_their_messages() {
        let errors = vec![
            ChannelConfigError::DuplicateChannelName,
            ChannelConfigError::Limit(LimitError::Diagnostics {
                severity: "event",
                found: 2_001,
            }),
        ];
        assert_eq!(
            describe_channel_errors(&errors),
            "another channel has this name; names must be unique; \
             event retention of 2001 is over the limit of 2000"
        );
    }

    /// §59, §71: a rotating recording names its files after the Channel, and
    /// it can begin live, so the name is checked whether or not it records on
    /// start. A recording that does not rotate writes to a fixed path.
    #[test]
    fn a_channel_name_is_checked_as_a_filename_whenever_rotation_is_configured() {
        use crate::core::ChannelName;
        let unsafe_name = |raw: FileRotationPolicy, display: FileRotationPolicy| {
            let mut channel = templates::udp_template();
            channel.name = ChannelName::new("GPS/feed");
            channel.raw_recording.enabled = false;
            channel.raw_recording.file_rotation = raw;
            channel.display_recording.enabled = false;
            channel.display_recording.file_rotation = display;
            validate_channel(&channel, &DefaultConfig::default())
        };
        for (raw, display) in [
            (FileRotationPolicy::Hourly, FileRotationPolicy::None),
            (FileRotationPolicy::None, FileRotationPolicy::Daily),
        ] {
            assert_eq!(
                unsafe_name(raw, display),
                Err(vec![ChannelConfigError::InvalidChannelName]),
                "{raw:?} / {display:?}"
            );
        }
        assert_eq!(
            unsafe_name(FileRotationPolicy::None, FileRotationPolicy::None),
            Ok(())
        );
    }

    #[test]
    fn unbounded_retention_is_rejected() {
        let mut channel = templates::udp_template();
        channel.retention = RetentionConfig::default(); // all None
        let err = validate_channel(&channel, &DefaultConfig::default()).unwrap_err();
        assert!(err.contains(&ChannelConfigError::UnboundedRetention));
    }

    #[test]
    fn profile_default_retention_satisfies_a_channel_without_one() {
        let mut channel = templates::udp_template();
        channel.retention = RetentionConfig::default(); // all None
        let defaults = DefaultConfig {
            retention: Some(RetentionConfig::with_byte_limit(500)),
            ..DefaultConfig::default()
        };
        assert!(validate_channel(&channel, &defaults).is_ok());
    }

    #[test]
    fn duplicate_channel_names_are_rejected_for_every_carrier() {
        // Two channels share a name (case-insensitively) → both are flagged; the third,
        // uniquely named, stays valid. Uniqueness is a workspace rule (§6, ADR-014).
        let mut profile = Profile::new("dupes");
        use crate::core::ChannelName;
        let mut a = templates::udp_template();
        a.name = ChannelName::new("Feed");
        let mut b = templates::udp_template();
        b.name = ChannelName::new("feed"); // same name, different case
        let mut c = templates::udp_template();
        c.name = ChannelName::new("Other");
        profile.channels = vec![a, b, c];

        let results = profile.validate();
        let dup = |name: &str| {
            results
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, r)| {
                    r.as_ref()
                        .err()
                        .is_some_and(|e| e.contains(&ChannelConfigError::DuplicateChannelName))
                })
                .unwrap()
        };
        assert!(dup("Feed"), "both duplicate carriers are flagged");
        assert!(dup("feed"), "both duplicate carriers are flagged");
        assert!(!dup("Other"), "the unique name stays valid");
    }

    #[test]
    fn kind_interface_mismatch_is_caught() {
        let mut channel = templates::udp_template();
        channel.kind = ChannelKind::Serial; // interface is still UDP
        let err = validate_channel(&channel, &DefaultConfig::default()).unwrap_err();
        assert!(err.contains(&ChannelConfigError::KindInterfaceMismatch));
    }

    #[test]
    fn a_channel_of_a_tcp_kind_is_left_out_with_a_warning() {
        let text = "schema_version = 3
name = \"p\"
                    [[channels]]
kind = \"TcpConnection\"
name = \"conn\"
                    [channels.interface]
type = \"Udp\"
bind_address = \"0.0.0.0\"
                    port = 1
mode = \"Unicast\"
";
        let (profile, warnings) = Profile::from_toml_with_warnings(text).unwrap();
        assert!(profile.channels.is_empty());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("conn"), "{warnings:?}");
    }

    fn profile_with_defaults(channels: Vec<ChannelConfig>) -> Profile {
        let mut profile = Profile::new("defaults");
        profile.channels = channels;
        profile.defaults = DefaultConfig {
            display: Some(DisplayConfig { view: hex_view() }),
            retention: Some(RetentionConfig::with_byte_limit(4_096)),
        };
        profile
    }

    fn unset_channel(name: &str) -> ChannelConfig {
        let mut channel = templates::udp_template();
        channel.name = crate::core::ChannelName::new(name);
        channel.retention = RetentionConfig::default();
        channel.display = DisplayConfig::default();
        channel
    }

    #[test]
    fn effective_channels_carry_the_profile_defaults_they_leave_unset() {
        let channels = profile_with_defaults(vec![unset_channel("A")]).into_effective_channels();
        assert_eq!(channels[0].retention.byte_limit, Some(4_096));
        assert_eq!(channels[0].display.view, hex_view());
    }

    #[test]
    fn effective_channels_keep_the_values_they_set_themselves() {
        let mut own = unset_channel("Own");
        own.retention = RetentionConfig {
            event_limit: Some(7),
            ..RetentionConfig::default()
        };
        let mut view = hex_view();
        view.font_size = Some(30.0);
        own.display = DisplayConfig { view: view.clone() };
        let channels = profile_with_defaults(vec![own]).into_effective_channels();
        assert_eq!(channels[0].retention.byte_limit, None);
        assert_eq!(channels[0].retention.event_limit, Some(7));
        assert_eq!(channels[0].display.view, view);
    }

    #[test]
    fn effective_channels_keep_their_order_and_everything_else() {
        let profile = profile_with_defaults(vec![unset_channel("A"), unset_channel("B")]);
        let before = profile.channels.clone();
        let channels = profile.into_effective_channels();
        assert_eq!(channels.len(), 2);
        for (after, before) in channels.iter().zip(&before) {
            assert_eq!(after.name, before.name);
            assert_eq!(after.interface, before.interface);
            assert_eq!(after.match_rules, before.match_rules);
        }
    }

    #[test]
    fn validation_judges_the_effective_channel() {
        let mut profile = profile_with_defaults(vec![unset_channel("A")]);
        assert!(profile.validate()[0].1.is_ok());
        profile.defaults.retention = None;
        assert!(profile.validate()[0].1.is_err());
    }

    #[test]
    fn effective_settings_survive_a_save_with_empty_defaults() {
        let effective = profile_with_defaults(vec![unset_channel("A")]).into_effective_channels();
        // What a GUI Save writes: the channels as registered, empty defaults.
        let mut saved = Profile::new("saved");
        saved.channels = effective.clone();
        let reloaded = Profile::from_toml(&saved.to_toml().unwrap()).unwrap();
        assert_eq!(reloaded.defaults, DefaultConfig::default());
        assert!(reloaded.validate()[0].1.is_ok());
        assert_eq!(reloaded.into_effective_channels(), effective);
    }
}
