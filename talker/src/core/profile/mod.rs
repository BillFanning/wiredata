use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::core::channel::ChannelConfig;
use crate::core::logging::LoggingConfig;

/// Current profile schema version.
///
/// Schema 3 renamed the stored CRC-16/KERMIT algorithm (ADR-057). Like the
/// move to 2, it is a clean break: nothing was deployed, so older profiles are
/// refused at load time with a "recreate the profile" message, not migrated
/// (ADR-013).
pub const CURRENT_VERSION: u32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    /// Schema version. A profile whose version differs from
    /// [`CURRENT_VERSION`] is rejected at load time.
    #[serde(default = "current_version")]
    pub version: u32,
    /// In-memory display name. **Not serialized** — the file root is
    /// the authoritative name, so the GUI overlays this from
    /// `path.file_stem()` on load and save. A `name` key in a file is
    /// refused like any other unknown key (ADR-062).
    #[serde(skip)]
    pub name: String,
    /// The channels defined by this profile. Each channel has one interface
    /// and its own list of messages.
    #[serde(default)]
    pub channels: Vec<ChannelConfig>,
    #[serde(default)]
    pub logging: LoggingConfig,
}

fn current_version() -> u32 {
    CURRENT_VERSION
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            version: CURRENT_VERSION,
            name: String::new(),
            channels: vec![],
            logging: LoggingConfig::default(),
        }
    }
}

impl Profile {
    /// Construct a new profile with the given in-memory display name.
    /// The name is **not** persisted to TOML — see [`Profile::name`].
    /// Useful mostly for tests and quick in-memory construction; the
    /// GUI overrides the name from the file root on load and save.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    /// Load a profile from a TOML file.
    ///
    /// A profile whose version is newer than [`CURRENT_VERSION`] is rejected,
    /// and so is an older one — earlier schemas are not migrated. So is one
    /// with no `version`, or with a key the schema does not have (ADR-062):
    /// a misspelled key must not pass for a default.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let content =
            std::fs::read_to_string(path).with_context(|| format!("reading profile {:?}", path))?;

        // Parse to a raw Value first so the version can be inspected before
        // deserializing the typed struct.
        let doc: toml::Value =
            toml::from_str(&content).with_context(|| format!("parsing profile {:?}", path))?;

        let version = extract_version(&doc)?;
        if version > CURRENT_VERSION {
            anyhow::bail!(
                "profile version {version} is newer than this binary supports ({CURRENT_VERSION})"
            );
        }
        if version < CURRENT_VERSION {
            anyhow::bail!(
                "profile schema v{version} is not supported; it predates the current \
                 v{CURRENT_VERSION} schema — recreate the profile"
            );
        }

        // From the text, not the parsed value, so an unknown key is reported
        // with its line.
        let profile: Self = toml::from_str(&content)
            .with_context(|| format!("deserializing profile {:?}", path))?;

        Ok(profile)
    }

    /// Check that every channel can run: its interface's settings, its
    /// messages, and that it has at least one ([`ChannelConfig::problems`]).
    ///
    /// Cheap preflight: run it after load to surface every problem before any
    /// interface is opened or any thread spawned. Each line names its
    /// channel 1-based, as the GUI does.
    pub fn validate(&self) -> anyhow::Result<()> {
        let problems: Vec<String> = self
            .channels
            .iter()
            .enumerate()
            .flat_map(|(i, channel)| {
                crate::core::channel::describe_problems(i, &channel.name, &channel.problems())
            })
            .collect();
        anyhow::ensure!(problems.is_empty(), "{}", problems.join("\n"));
        Ok(())
    }

    /// Serialize this profile to a TOML file, creating parent directories as
    /// needed.
    ///
    /// The write is atomic: content goes to a sibling temp file which is
    /// renamed over the target, so a crash mid-save can never leave a
    /// truncated profile — the previous file survives intact until the
    /// rename replaces it whole. Each save gets its own temp file, so two
    /// saves racing on one path (the GUI and a CLI) never write into each
    /// other's.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating directory {:?}", parent))?;
        }
        let content = toml::to_string(self).context("serializing profile to TOML")?;
        let tmp = write_temp_sibling(path, &content)
            .with_context(|| format!("writing a profile temp file beside {:?}", path))?;
        if let Err(e) = rename_over(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(anyhow::Error::new(e)
                .context(format!("moving saved profile into place at {:?}", path)));
        }
        Ok(())
    }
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

/// Write `content` to a new temp file beside `path` and return its path.
///
/// The process id and a per-process counter make the name unique, and
/// `create_new` refuses a name that is already taken rather than writing into
/// another save's file.
fn write_temp_sibling(path: &Path, content: &str) -> std::io::Result<PathBuf> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut name = path.as_os_str().to_owned();
    name.push(format!(
        ".{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = PathBuf::from(name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    if let Err(e) = file.write_all(content.as_bytes()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(tmp)
}

/// The OS-specific directory where profiles are stored by default.
///
/// Returns `None` if the platform config directory cannot be determined.
pub fn default_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("talker").join("profiles"))
}

fn extract_version(doc: &toml::Value) -> anyhow::Result<u32> {
    match doc.get("version") {
        None => anyhow::bail!("the profile has no version: add `version = {CURRENT_VERSION}`"),
        Some(toml::Value::Integer(v)) => {
            u32::try_from(*v).context("profile version field is out of range")
        }
        Some(other) => {
            anyhow::bail!("profile version field has wrong type: {other:?}")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::*;
    use crate::core::channel::{ChannelConfig, InterfaceConfig, UdpConfig};
    use crate::core::message::{MessageConfig, PayloadConfig};
    use crate::core::timing::CadenceAlignment;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("talker_profile_test_{name}.toml"))
    }

    // ── defaults ─────────────────────────────────────────────────────────────

    #[test]
    fn default_profile_has_current_version() {
        assert_eq!(Profile::default().version, CURRENT_VERSION);
    }

    #[test]
    fn default_profile_has_no_channels() {
        assert!(Profile::default().channels.is_empty());
    }

    #[test]
    fn new_sets_name() {
        let p = Profile::new("my-profile");
        assert_eq!(p.name, "my-profile");
        assert_eq!(p.version, CURRENT_VERSION);
    }

    // ── validate ──────────────────────────────────────────────────────────────

    #[test]
    fn validate_passes_a_good_profile_and_labels_a_bad_message() {
        let iface = InterfaceConfig::Udp(UdpConfig::unicast(
            "127.0.0.1:4000".parse::<SocketAddr>().unwrap(),
        ));
        let mut p = Profile::new("v");
        p.channels = vec![
            ChannelConfig::new(
                iface.clone(),
                vec![MessageConfig::new(PayloadConfig::raw_hex("AABB"), 100)],
            ),
            ChannelConfig::new(
                iface,
                vec![MessageConfig::new(PayloadConfig::raw_hex("XYZ"), 100)],
            ),
        ];
        let err = p.validate().unwrap_err();
        // 1-based labels pointing at the offending message.
        assert!(
            format!("{err:#}").contains("channel 2: message 1"),
            "{err:#}"
        );
        p.channels.pop();
        assert!(p.validate().is_ok());
    }

    // ── save / load round-trip ────────────────────────────────────────────────

    #[test]
    fn round_trip_empty_profile() {
        let path = temp_path("empty");
        let original = Profile::new("empty");
        original.save(&path).unwrap();
        let loaded = Profile::load(&path).unwrap();
        // `name` isn't serialized — GUI overlays it from the file stem.
        // At the library level, a fresh load always returns name = "".
        assert_eq!(loaded.name, "");
        assert_eq!(loaded.version, CURRENT_VERSION);
        assert!(loaded.channels.is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn round_trip_with_channels() {
        let path = temp_path("full");
        let addr: SocketAddr = "10.0.0.1:5000".parse().unwrap();
        let mut profile = Profile::new("full");
        let mut aligned = ChannelConfig::new(
            InterfaceConfig::Udp(UdpConfig::broadcast(addr)),
            vec![MessageConfig::new(PayloadConfig::raw_hex("AABB"), 500)],
        );
        aligned.cadence_alignment = CadenceAlignment::UtcPhase;
        profile.channels.push(aligned);
        profile.channels.push(ChannelConfig::new(
            InterfaceConfig::Udp(UdpConfig::unicast(addr)),
            vec![MessageConfig::new(
                PayloadConfig::nmea("GP", "GGA", vec![]),
                1000,
            )],
        ));

        profile.save(&path).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            saved.matches("cadence_alignment = \"utc_phase\"").count(),
            1
        );
        let loaded = Profile::load(&path).unwrap();

        // `name` deliberately isn't round-tripped (see comment above).
        assert_eq!(loaded.channels.len(), 2);
        assert_eq!(loaded.channels[0].messages.len(), 1);
        assert_eq!(loaded.channels[1].messages.len(), 1);
        assert_eq!(
            loaded.channels[0].cadence_alignment,
            CadenceAlignment::UtcPhase
        );
        assert_eq!(
            loaded.channels[1].cadence_alignment,
            CadenceAlignment::Immediate
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn name_is_not_written_to_toml() {
        let path = temp_path("named");
        Profile::new("should-not-appear").save(&path).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            !content.contains("name"),
            "saved TOML still contains a `name` field: {content}"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// Temp files a save left beside `path`.
    fn temp_siblings(path: &Path) -> Vec<PathBuf> {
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

    #[test]
    fn save_replaces_existing_file_and_leaves_no_temp() {
        let path = temp_path("atomic");
        std::fs::write(&path, "version = 2\n# old content\n").unwrap();
        Profile::new("atomic").save(&path).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(!content.contains("old content"));
        assert_eq!(temp_siblings(&path), Vec::<PathBuf>::new());
        let _ = std::fs::remove_file(&path);
    }

    /// Saves racing on one path — say the GUI and a CLI saving the same
    /// profile — each succeed, and the file ends up holding one whole profile.
    #[test]
    fn concurrent_saves_to_one_path_each_land_whole() {
        let path = temp_path(&format!("concurrent_{}", std::process::id()));
        let writers: Vec<_> = (0..8)
            .map(|n| {
                let path = path.clone();
                std::thread::spawn(move || {
                    // Different lengths, so a torn write would not parse.
                    let iface = InterfaceConfig::Udp(UdpConfig::unicast(
                        "127.0.0.1:4000".parse::<SocketAddr>().unwrap(),
                    ));
                    let channel = ChannelConfig::new(
                        iface,
                        vec![MessageConfig::new(PayloadConfig::raw_hex("AABB"), 100)],
                    );
                    let mut profile = Profile::new("racing");
                    profile.channels = vec![channel; n];
                    for _ in 0..25 {
                        profile.save(&path).unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }

        Profile::load(&path).unwrap();
        assert_eq!(temp_siblings(&path), Vec::<PathBuf>::new());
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
        let path = temp_path(&format!("held_{}", std::process::id()));
        Profile::new("before").save(&path).unwrap();
        let held = hold_open(&path);
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            drop(held);
        });
        let mut profile = Profile::new("after");
        profile.channels = vec![ChannelConfig::new(
            InterfaceConfig::Udp(UdpConfig::unicast("127.0.0.1:4000".parse().unwrap())),
            vec![MessageConfig::new(PayloadConfig::raw_hex("AABB"), 100)],
        )];
        profile.save(&path).unwrap();
        release.join().unwrap();
        assert_eq!(Profile::load(&path).unwrap().channels.len(), 1);
        assert_eq!(temp_siblings(&path), Vec::<PathBuf>::new());
        let _ = std::fs::remove_file(&path);
    }

    /// A hold that lasts still fails the save, within a bounded wait, and
    /// leaves no temp file behind.
    #[cfg(windows)]
    #[test]
    fn a_save_gives_up_on_a_lasting_hold() {
        let path = temp_path(&format!("stuck_{}", std::process::id()));
        Profile::new("before").save(&path).unwrap();
        let held = hold_open(&path);
        let started = std::time::Instant::now();
        assert!(Profile::new("after").save(&path).is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        drop(held);
        assert_eq!(temp_siblings(&path), Vec::<PathBuf>::new());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn save_creates_parent_directories() {
        let path = std::env::temp_dir()
            .join("talker_profile_test_subdir")
            .join("nested")
            .join("profile.toml");
        Profile::new("nested").save(&path).unwrap();
        assert!(path.exists());
        let _ = std::fs::remove_file(&path);
    }

    // ── version checks ────────────────────────────────────────────────────────

    #[test]
    fn load_rejects_future_version() {
        let path = temp_path("future");
        let content = format!("version = {}\nname = \"future\"\n", CURRENT_VERSION + 1);
        std::fs::write(&path, content).unwrap();
        let err = Profile::load(&path).unwrap_err();
        assert!(err.to_string().contains("newer than this binary supports"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_rejects_v1_profile() {
        let path = temp_path("v1");
        std::fs::write(&path, "version = 1\nname = \"old\"\n").unwrap();
        let err = Profile::load(&path).unwrap_err();
        assert!(err.to_string().contains("not supported"));
        let _ = std::fs::remove_file(&path);
    }

    /// Schema 3 renamed a stored checksum name (ADR-057), so a version-2 file is
    /// refused rather than read with a name that no longer exists.
    #[test]
    fn load_rejects_v2_profile() {
        let path = temp_path("v2");
        std::fs::write(&path, "version = 2\n").unwrap();
        let err = Profile::load(&path).unwrap_err();
        assert!(err.to_string().contains("recreate the profile"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    /// ADR-062: a file without `version` is not taken to be current.
    #[test]
    fn load_refuses_a_missing_version() {
        let path = temp_path("noversion");
        std::fs::write(&path, "[logging]\nlevel = \"info\"\n").unwrap();
        let err = Profile::load(&path).unwrap_err();
        assert!(format!("{err:#}").contains("add `version = 3`"), "{err:#}");
        let _ = std::fs::remove_file(&path);
    }

    /// Every profile type in use, each once, so a misspelled key can be put
    /// in each of them.
    const EVERY_TYPE: &str = r#"version = 3

[[channels]]
name = "serial"
[channels.interface]
type = "serial"
port = "COM9"
[[channels.messages]]
interval_ms = 100
[channels.messages.payload]
type = "utf8"
text = "utf8 text"

[[channels]]
name = "udp"
[channels.interface]
type = "udp"
local_port = 5000
[channels.interface.mode]
type = "multicast"
group = "239.0.0.1"
port = 6000
[[channels.messages]]
interval_ms = 200
[channels.messages.payload]
type = "utf16"
text = "utf16 text"
[[channels.messages]]
interval_ms = 300
[channels.messages.payload]
type = "ascii"
text = "ascii text"

[[channels]]
name = "udp unicast"
[channels.interface]
type = "udp"
[channels.interface.mode]
type = "unicast"
destination = "127.0.0.1:4000"
[[channels.messages]]
interval_ms = 400
[channels.messages.payload]
type = "nmea"
talker = "GP"
sentence_type = "GGA"
[channels.messages.timestamp]
include_millis = true
[channels.messages.checksum]
algorithm = "crc8"
[[channels.messages]]
interval_ms = 500
[channels.messages.payload]
type = "raw_hex"
data = "AA"

[logging]
level = "info"
[logging.file]
directory = "logs"
"#;

    /// ADR-073: talker has no TCP client, and a profile that names one is
    /// refused, with an error that names it, rather than loaded without it.
    #[test]
    fn a_profile_naming_a_tcp_client_is_refused() {
        let path = temp_path(&format!("tcp_{}", std::process::id()));
        std::fs::write(
            &path,
            "version = 3\n\n[[channels]]\nname = \"tcp\"\n[channels.interface]\n\
             type = \"tcp_client\"\naddress = \"127.0.0.1:4000\"\n",
        )
        .unwrap();
        let error = format!("{:#}", Profile::load(&path).unwrap_err());
        let _ = std::fs::remove_file(&path);
        assert!(error.contains("tcp_client"), "{error}");
    }

    /// ADR-062: an unknown key is refused in every profile type, and the
    /// message names it and its line. Serde's deny-unknown-fields support is
    /// partial for internally tagged enums, so each type is tried, not one.
    #[test]
    fn a_misspelled_key_is_refused_wherever_it_is() {
        let path = temp_path(&format!("strict_{}", std::process::id()));
        std::fs::write(&path, EVERY_TYPE).unwrap();
        Profile::load(&path).expect("the profile without a misspelling loads");

        // (type, the line the misspelling follows, the misspelled key)
        let cases = [
            ("Profile", "version = 3", "verison"),
            ("ChannelConfig", "name = \"serial\"", "nmae"),
            ("SerialConfig", "port = \"COM9\"", "baud"),
            ("UdpConfig", "local_port = 5000", "local_prot"),
            ("UdpMode", "port = 6000", "tll"),
            ("MessageConfig", "interval_ms = 100", "interval"),
            ("PayloadConfig::Utf8", "text = \"utf8 text\"", "txt"),
            ("PayloadConfig::Utf16", "text = \"utf16 text\"", "byteorder"),
            ("PayloadConfig::Ascii", "text = \"ascii text\"", "codepage"),
            ("PayloadConfig::Nmea", "sentence_type = \"GGA\"", "feilds"),
            ("PayloadConfig::RawHex", "data = \"AA\"", "dat"),
            ("TimestampConfig", "include_millis = true", "include_ms"),
            ("ChecksumConfig", "algorithm = \"crc8\"", "algoritm"),
            ("LoggingConfig", "level = \"info\"", "stdot"),
            ("FileLogConfig", "directory = \"logs\"", "prefx"),
        ];
        for (kind, after, key) in cases {
            let line = format!("{after}\n");
            assert_eq!(
                EVERY_TYPE.matches(&line).count(),
                1,
                "{kind}: anchor {after:?}"
            );
            std::fs::write(
                &path,
                EVERY_TYPE.replacen(&line, &format!("{line}{key} = 1\n"), 1),
            )
            .unwrap();
            let err = format!("{:#}", Profile::load(&path).unwrap_err());
            assert!(
                err.contains(&format!("unknown field `{key}`")),
                "{kind} did not refuse `{key}`: {err}"
            );
            assert!(err.contains(" at line "), "{kind}: no line in {err}");
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_nonexistent_file_returns_error() {
        let err = Profile::load(Path::new("/no/such/profile.toml")).unwrap_err();
        assert!(err.to_string().contains("reading profile"));
    }

    #[test]
    fn load_invalid_toml_returns_error() {
        let path = temp_path("bad_toml");
        std::fs::write(&path, "this is not toml ][").unwrap();
        let err = Profile::load(&path).unwrap_err();
        assert!(err.to_string().contains("parsing profile"));
        let _ = std::fs::remove_file(&path);
    }

    /// The sample profile shipped with the crate must stay valid.
    #[test]
    fn sample_profile_toml_loads() {
        let path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/profiles/profile.example.toml"
        ));
        let profile = Profile::load(path).expect("profile.example.toml should load");
        assert_eq!(profile.version, CURRENT_VERSION);
        assert!(!profile.channels.is_empty());

        // The spec points readers here, so a misspelled key must not pass for a
        // default: everything the file says has to survive a round trip through
        // the profile types.
        fn contained(written: &toml::Value, read_back: &toml::Value) -> bool {
            match (written, read_back) {
                (toml::Value::Table(w), toml::Value::Table(r)) => w
                    .iter()
                    .all(|(key, value)| r.get(key).is_some_and(|back| contained(value, back))),
                (toml::Value::Array(w), toml::Value::Array(r)) => {
                    w.len() == r.len() && w.iter().zip(r).all(|(a, b)| contained(a, b))
                }
                _ => written == read_back,
            }
        }
        let written: toml::Value = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let read_back = toml::Value::try_from(&profile).unwrap();
        assert!(
            contained(&written, &read_back),
            "profile.example.toml holds a key or value the profile types drop"
        );
    }

    // ── default_dir ───────────────────────────────────────────────────────────

    #[test]
    fn default_dir_ends_with_talker_profiles() {
        if let Some(dir) = default_dir() {
            assert!(dir.ends_with("talker/profiles") || dir.ends_with("talker\\profiles"));
        }
        // On platforms where config_dir() is None this test is a no-op.
    }
}
