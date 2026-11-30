//! Per-channel stream-view presentation preferences (§42, §46, §78).
//!
//! These used to be app-global (one font/mode shared by every channel). They now
//! live per channel — each [`ChannelView`](super::state::ChannelView) owns a
//! `ViewPrefs`, like it already owns its own scrollback and pause state — which is
//! also the seam future per-channel features (highlights, marks) will hang off.
//!
//! They persist via the channel's [`DisplayViewConfig`]: [`from_config`] seeds
//! a `ViewPrefs` when a channel is added or a profile loads, and [`apply_to_config`]
//! folds edits back so a profile save captures them. The font face and color scheme
//! are presets, so they round-trip as stable tokens (see `MonoFont::name` /
//! `ColorScheme::name`), not free strings.

use crate::config::schema::{DisplayViewConfig, HexGrouping};
use crate::display::{CharacterRendering, DisplayEncoding, DisplayMode};

use super::widgets::ColorScheme;
use wiredata_ui::fonts::MonoFont;

/// Selectable bytes-per-group values for the Hex view (§45). Powers of two up to
/// eight: the widths a technician reads words and longs at, and past which the
/// hex digits stop being countable by eye.
pub(crate) const HEX_GROUP_SIZES: &[u8] = &[1, 2, 4, 8];

/// Selectable groups-per-line values for the Hex view. `0` is the default and
/// means "fit to the display width" (§45) — a question only the pane can answer.
pub(crate) const HEX_LINE_GROUPS: &[u8] = &[0, 1, 2, 4, 8, 16];

/// A label for a Hex line length. The config counts groups, so the control does
/// too — but a reader thinks in bytes per line, so the resulting byte count
/// rides along rather than making them multiply.
pub(crate) fn hex_line_label(grouping: HexGrouping) -> String {
    if grouping.groups_per_line == 0 {
        return "fit to width".to_owned();
    }
    let bytes = u16::from(grouping.bytes_per_group.max(1)) * u16::from(grouping.groups_per_line);
    format!(
        "{} × {} = {bytes} bytes",
        grouping.groups_per_line,
        grouping.bytes_per_group.max(1)
    )
}

/// The GUI default font size when a config carries none.
pub(crate) const DEFAULT_FONT_SIZE: f32 = 13.0;

/// Default scroll-buffer cap (§87) when a channel's config carries no retention byte
/// limit: 64 KB. Bounds both the runtime's retained scrollback and the GUI viewer's
/// accumulated copy (they hold the same value — one user concept).
pub(crate) const DEFAULT_SCROLL_BUFFER_BYTES: usize = 64 * 1024;

/// Min/max the scroll-buffer field clamps to: 2 KB … 256 KB.
pub(crate) const MIN_SCROLL_BUFFER_BYTES: usize = 2 * 1024;
pub(crate) const MAX_SCROLL_BUFFER_BYTES: usize = 256 * 1024;

/// The selectable scroll-buffer presets (kB), 2 KB … 256 KB.
pub(crate) const SCROLL_BUFFER_PRESETS_KB: &[usize] = &[2, 8, 16, 32, 64, 128, 256];

/// A label for a scroll-buffer byte size in the dropdown ("N kB").
pub(crate) fn scroll_buffer_label(bytes: usize) -> String {
    format!("{} kB", bytes / 1024)
}

/// One channel's stream-view presentation settings.
#[derive(Clone)]
pub(crate) struct ViewPrefs {
    pub mode: DisplayMode,
    pub chars: CharacterRendering,
    pub font_size: f32,
    /// Editable text backing the font-size combo, so a typed size survives across
    /// frames while it's being entered. Kept in sync with `font_size`.
    pub font_text: String,
    pub mono: MonoFont,
    pub colors: ColorScheme,
    /// How bytes are decoded into characters (§47): the profile's, so the
    /// screen shows what the Display recording writes. The views always
    /// decoded UTF-8, so a profile set to Latin-1 showed UTF-8 on screen and
    /// wrote Latin-1 to the `.disp` (LC-4).
    pub encoding: DisplayEncoding,
    /// Hex byte grouping and line length (§45). Only the Hex mode reads it, but
    /// it persists regardless, so switching modes back and forth does not lose
    /// the setting.
    pub hex_grouping: HexGrouping,
    /// Scroll-buffer cap in bytes (§87): how far back the viewer scrolls. Drives the
    /// GUI viewer's accumulation cap live and persists as the channel's
    /// `retention.byte_limit` (the runtime adopts it on the channel's next start).
    /// Set from the presets-only dropdown (no free text), so it's always a known value.
    pub scroll_buffer_bytes: usize,
}

impl Default for ViewPrefs {
    /// Fixed defaults for a new channel (the former app-global defaults).
    fn default() -> Self {
        Self {
            mode: DisplayMode::Rendered,
            chars: CharacterRendering::Glyph,
            font_size: DEFAULT_FONT_SIZE,
            font_text: format!("{DEFAULT_FONT_SIZE:.0}"),
            mono: MonoFont::Cascadia,
            colors: ColorScheme::BlackOnWhite,
            encoding: DisplayEncoding::Utf8,
            hex_grouping: HexGrouping::default(),
            scroll_buffer_bytes: DEFAULT_SCROLL_BUFFER_BYTES,
        }
    }
}

impl ViewPrefs {
    /// Whether two prefs have the same *persisted* settings (ignores the transient
    /// `font_text` edit buffer), so the caller only persists on a real change.
    pub(crate) fn eq_settings(&self, other: &Self) -> bool {
        self.mode == other.mode
            && self.chars == other.chars
            && self.font_size == other.font_size
            && self.mono == other.mono
            && self.colors == other.colors
            && self.encoding == other.encoding
            && self.hex_grouping == other.hex_grouping
            && self.scroll_buffer_bytes == other.scroll_buffer_bytes
    }

    /// Seed prefs from a channel's display view.
    /// Mode and ctrl-chars map directly; the font face and color scheme are parsed
    /// from their persisted preset tokens; an absent font size falls back to default.
    pub(crate) fn from_config(config: &crate::config::ChannelConfig) -> Self {
        // Scroll buffer comes from retention, a channel-level field. The value
        // passed the channel check, so it is shown as it is: clamping it to the
        // presets' range rewrote a setting the user never touched on the next
        // save (LG-7).
        let scroll_buffer_bytes = config
            .retention
            .byte_limit
            .unwrap_or(DEFAULT_SCROLL_BUFFER_BYTES);
        let view = &config.display.view;
        let font_size = view.font_size.unwrap_or(DEFAULT_FONT_SIZE);
        Self {
            mode: view.mode,
            chars: view.character_rendering,
            font_size,
            font_text: format!("{font_size:.0}"),
            mono: MonoFont::from_name(view.font.as_deref()),
            colors: ColorScheme::from_name(view.color_scheme.as_deref()),
            encoding: view.encoding,
            hex_grouping: view.hex_grouping,
            scroll_buffer_bytes,
        }
    }

    /// Fold these prefs into a channel's config so a profile save captures them: the
    /// presentation fields onto the display view, and the scroll buffer onto
    /// `retention.byte_limit`.
    pub(crate) fn apply_to_config(&self, config: &mut crate::config::ChannelConfig) {
        apply_to_view(self, &mut config.display.view);
        config.retention.byte_limit = Some(self.scroll_buffer_bytes);
    }
}

/// Write one `ViewPrefs` onto a single [`DisplayViewConfig`].
fn apply_to_view(prefs: &ViewPrefs, view: &mut DisplayViewConfig) {
    view.mode = prefs.mode;
    view.character_rendering = prefs.chars;
    view.font_size = Some(prefs.font_size);
    view.font = Some(prefs.mono.name().to_string());
    view.color_scheme = Some(prefs.colors.name().to_string());
    view.encoding = prefs.encoding;
    view.hex_grouping = prefs.hex_grouping;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::templates;

    /// LC-4: the view decodes with the profile's encoding, the one the
    /// Display recording uses, and saving keeps it.
    #[test]
    fn the_view_uses_the_profiles_encoding() {
        let mut config = templates::udp_template();
        config.display.view.encoding = DisplayEncoding::Latin1;
        let prefs = ViewPrefs::from_config(&config);
        assert_eq!(prefs.encoding, DisplayEncoding::Latin1);
        let mut saved = templates::udp_template();
        prefs.apply_to_config(&mut saved);
        assert_eq!(saved.display.view.encoding, DisplayEncoding::Latin1);
    }

    /// LC-4: the colour scheme was stored under `foreground_color`; that key
    /// still reads, and a save writes `color_scheme`.
    #[test]
    fn the_colour_scheme_reads_its_old_key_and_saves_its_new_one() {
        let view = DisplayViewConfig {
            color_scheme: Some("GreenOnBlack".to_owned()),
            ..DisplayViewConfig::default()
        };
        let written = toml::to_string(&view).unwrap();
        assert!(written.contains("color_scheme"), "{written}");
        assert!(!written.contains("foreground_color"), "{written}");
        let old = written.replace("color_scheme", "foreground_color");
        let read: DisplayViewConfig = toml::from_str(&old).unwrap();
        assert_eq!(read.color_scheme.as_deref(), Some("GreenOnBlack"));
    }

    /// LG-7: a scroll buffer outside the presets' range is shown and saved
    /// as it is, not clamped and silently rewritten on the next edit.
    #[test]
    fn a_checked_scroll_buffer_outside_the_presets_is_kept() {
        for bytes in [1_000, 1024 * 1024] {
            let mut config = templates::udp_template();
            config.retention.byte_limit = Some(bytes);
            let prefs = ViewPrefs::from_config(&config);
            let mut saved = config.clone();
            prefs.apply_to_config(&mut saved);
            assert_eq!(saved.retention.byte_limit, Some(bytes));
        }
    }

    #[test]
    fn view_prefs_round_trip_through_a_channel_config() {
        let mut config = templates::udp_template();
        // Edit every setting away from the defaults.
        let mut prefs = ViewPrefs::from_config(&config);
        prefs.mode = DisplayMode::Hex;
        prefs.chars = CharacterRendering::Token;
        prefs.font_size = 20.0;
        prefs.mono = MonoFont::JetBrains;
        prefs.colors = ColorScheme::GreenOnBlack;
        prefs.hex_grouping = HexGrouping {
            bytes_per_group: 4,
            groups_per_line: 4,
        };
        prefs.scroll_buffer_bytes = 256 * 1024;

        // Fold into the config, then re-seed from it — the settings survive.
        prefs.apply_to_config(&mut config);
        assert_eq!(config.retention.byte_limit, Some(256 * 1024)); // persisted in retention
        let restored = ViewPrefs::from_config(&config);
        assert!(restored.eq_settings(&prefs), "settings should round-trip");
        assert_eq!(restored.font_text, "20"); // edit buffer reflects the size
                                              // Hex grouping reaches the view config, which is what a profile saves —
                                              // the field existed and round-tripped through TOML long before anything
                                              // read it, so the gap this closes is the write side of the GUI.
        assert_eq!(
            config.display.view.hex_grouping,
            HexGrouping {
                bytes_per_group: 4,
                groups_per_line: 4
            }
        );
    }

    #[test]
    fn a_config_without_view_font_size_seeds_the_default() {
        let config = templates::udp_template(); // font_size: None in templates
        let prefs = ViewPrefs::from_config(&config);
        assert_eq!(prefs.font_size, DEFAULT_FONT_SIZE);
    }

    /// A new channel's Raw view shows control characters as control pictures,
    /// so one of the ctrl-chars buttons is selected from the start. Native has
    /// no button, and it let a line feed break the line in a view that
    /// promises not to interpret control characters.
    #[test]
    fn a_new_channel_shows_control_characters_as_glyphs() {
        for config in [templates::udp_template(), templates::serial_template()] {
            let prefs = ViewPrefs::from_config(&config);
            assert_eq!(prefs.mode, DisplayMode::Raw);
            assert_eq!(prefs.chars, CharacterRendering::Glyph);
        }
    }
}
