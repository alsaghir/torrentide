//! Global settings, their TOML form and their file.

mod file;

use std::{
    fmt,
    num::{NonZeroU16, NonZeroU32},
    path::{Path, PathBuf},
    str::FromStr,
};

use serde::{Deserialize, Serialize};

pub use file::{LoadedSettings, SettingsFile, SettingsFileError};

/// Format version written to and required from the file; bumped on incompatible changes.
const VERSION: i64 = 1;
const VERSION_KEY: &str = "version";

/// Settings that apply to every torrent unless a torrent overrides them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Save location and initial activity for newly added torrents.
    pub downloads: Downloads,
    /// Incoming peer listener and automatic port mapping preferences.
    pub connection: Connection,
    /// Peer discovery mechanisms to use in addition to trackers.
    pub bittorrent: BitTorrent,
    /// Presentation preferences that can be absent from older settings files.
    #[serde(default, skip_serializing_if = "Table::is_empty")]
    pub table: Table,
    /// Window colour preferences.
    #[serde(default, skip_serializing_if = "Appearance::is_default")]
    pub appearance: Appearance,
    /// Diagnostic logging preferences.
    #[serde(default, skip_serializing_if = "Log::is_default")]
    pub log: Log,
    /// Transfer rate limits.
    #[serde(default, skip_serializing_if = "Speed::is_default")]
    pub speed: Speed,
    /// Limits on concurrent torrents.
    #[serde(default, skip_serializing_if = "Queue::is_default")]
    pub queue: Queue,
    /// Goals for completed torrents.
    #[serde(default, skip_serializing_if = "Seeding::is_default")]
    pub seeding: Seeding,
    /// Desktop interaction preferences.
    #[serde(default, skip_serializing_if = "Behaviour::is_default")]
    pub behaviour: Behaviour,
    /// Saved desktop window dimensions and state.
    #[serde(default, skip_serializing_if = "WindowGeometry::is_default")]
    pub window: WindowGeometry,
}

/// Window appearance preferences.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Appearance {
    /// Colour scheme used by the desktop window.
    pub color_scheme: ColorScheme,
    /// Widget style used by the desktop window.
    #[serde(skip_serializing_if = "WidgetStyle::is_default")]
    pub style: WidgetStyle,
    /// Accent colour used for highlights, active tabs, and progress bars.
    #[serde(skip_serializing_if = "AccentColor::is_default")]
    pub accent: AccentColor,
    /// Table row height and typography density.
    #[serde(skip_serializing_if = "Density::is_default")]
    pub density: Density,
    /// Base UI font size in logical pixels (`9..=24`, default `13`).
    #[serde(default, skip_serializing_if = "FontSize::is_default")]
    pub font_size: FontSize,
    /// Subtle alternating row shading in tables.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub alternating_rows: bool,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            color_scheme: ColorScheme::default(),
            style: WidgetStyle::default(),
            accent: AccentColor::default(),
            density: Density::default(),
            font_size: FontSize::default(),
            alternating_rows: true,
        }
    }
}

/// Base UI font size in logical pixels, bounded to readable desktop sizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct FontSize(u8);

impl FontSize {
    /// Smallest supported UI font size in logical pixels.
    pub const MIN: u8 = 9;
    /// Default UI font size in logical pixels.
    pub const DEFAULT: Self = Self(13);
    /// Largest supported UI font size in logical pixels.
    pub const MAX: u8 = 24;

    /// Creates a font size if `px` is within [`Self::MIN`]..=[`Self::MAX`].
    ///
    /// # Errors
    ///
    /// [`FontSizeError`] when `px` is outside the supported range.
    pub const fn new(px: u8) -> Result<Self, FontSizeError> {
        if px >= Self::MIN && px <= Self::MAX {
            Ok(Self(px))
        } else {
            Err(FontSizeError)
        }
    }

    /// Logical pixel size.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }

    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "Serde passes a reference to the predicate"
    )]
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl Default for FontSize {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Font size outside the supported range (`9..=24` logical pixels).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("expected a font size from 9 to 24 px")]
pub struct FontSizeError;

impl TryFrom<u8> for FontSize {
    type Error = FontSizeError;

    fn try_from(px: u8) -> Result<Self, Self::Error> {
        Self::new(px)
    }
}

impl From<FontSize> for u8 {
    fn from(size: FontSize) -> Self {
        size.0
    }
}

impl FromStr for FontSize {
    type Err = FontSizeError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let px: u8 = text.trim().parse().map_err(|_parse_error| FontSizeError)?;
        Self::new(px)
    }
}

impl fmt::Display for FontSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Accent colour applied to highlights, active tabs, and progress indicators.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccentColor {
    /// Use the active widget style's default accent colour.
    #[default]
    Default,
    /// Classic desktop blue.
    Blue,
    /// Cool teal.
    Teal,
    /// Emerald green.
    Green,
    /// Violet purple.
    Purple,
    /// Warm amber-orange.
    Orange,
    /// Crimson red.
    Red,
}

impl AccentColor {
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "Serde passes a reference to the predicate"
    )]
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl Appearance {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Table row spacing and font density.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Density {
    /// Tighter rows and smaller text for showing more torrents at once.
    Compact,
    /// Balanced default row height and font size.
    #[default]
    Normal,
    /// Roomier rows and slightly larger text.
    Comfortable,
}

impl Density {
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "Serde passes a reference to the predicate"
    )]
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Widget style for the desktop window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WidgetStyle {
    /// Use the Fluent style.
    #[default]
    Fluent,
    /// Use the Material style.
    Material,
    /// Use the Cupertino style.
    Cupertino,
    /// Use the COSMIC style.
    Cosmic,
}

impl WidgetStyle {
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "Serde passes a reference to the predicate"
    )]
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Colour scheme for the desktop window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorScheme {
    /// Follow the system preference.
    #[default]
    System,
    /// Use light colours.
    Light,
    /// Use dark colours.
    Dark,
}

/// Diagnostic logging preferences.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Log {
    /// Minimum level for Torrentide events when there is no environment override.
    pub level: LogLevel,
}

impl Log {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Minimum severity recorded for Torrentide events.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    /// Errors only.
    Error,
    /// Warnings and errors.
    Warn,
    /// Operational information and higher severities.
    #[default]
    Info,
    /// Debug information and higher severities.
    Debug,
    /// All diagnostic events.
    Trace,
}

/// Where new torrents are saved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Downloads {
    /// Default destination for files from newly added torrents.
    pub dir: PathBuf,
    /// Put multi-file torrents inside a subfolder named after the torrent.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub create_subfolder: bool,
    /// Add new torrents paused instead of starting them immediately.
    #[serde(default, skip_serializing_if = "is_false")]
    pub start_paused: bool,
    /// Files of newly added torrents with these extensions are downloaded before the others.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub download_first: Vec<Extension>,
}

/// A file name extension without its dot, kept in lower case because matching ignores case.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Extension(String);

impl Extension {
    /// Whether the last extension of `path` is this one, ignoring case.
    #[must_use]
    pub fn matches(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.to_lowercase() == self.0)
    }
}

/// Text that is not a single file name extension.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("expected a file extension such as mkv, without spaces or inner dots")]
pub struct ExtensionError;

impl FromStr for Extension {
    type Err = ExtensionError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let extension = text.strip_prefix('.').unwrap_or(text);
        let invalid =
            |character: char| matches!(character, '.' | '/' | '\\') || character.is_whitespace();
        if extension.is_empty() || extension.contains(invalid) {
            return Err(ExtensionError);
        }
        Ok(Self(extension.to_lowercase()))
    }
}

impl TryFrom<String> for Extension {
    type Error = ExtensionError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl From<Extension> for String {
    fn from(extension: Extension) -> Self {
        extension.0
    }
}

impl fmt::Display for Extension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// How peers reach the client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    /// Nonzero port on which the engine accepts incoming peer connections.
    pub listen_port: NonZeroU16,
    /// Map the listen port using `UPnP`.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub port_forwarding: bool,
}

/// Transfer rate limits; an absent limit is unlimited.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Speed {
    /// Maximum download rate in KiB/s.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_limit: Option<NonZeroU32>,
    /// Maximum upload rate in KiB/s.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload_limit: Option<NonZeroU32>,
}

impl Speed {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Limits on the number of torrents that can run concurrently.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Queue {
    /// Enforce concurrency limits.
    #[serde(skip_serializing_if = "is_true")]
    pub enabled: bool,
    /// Maximum number of downloading torrents.
    #[serde(skip_serializing_if = "is_three")]
    pub max_downloads: NonZeroU16,
    /// Maximum number of seeding torrents.
    #[serde(skip_serializing_if = "is_three")]
    pub max_seeds: NonZeroU16,
    /// Maximum number of downloading and seeding torrents combined.
    #[serde(skip_serializing_if = "is_five")]
    pub max_active: NonZeroU16,
}

impl Queue {
    const THREE: NonZeroU16 = NonZeroU16::MIN.saturating_add(2);
    const FIVE: NonZeroU16 = NonZeroU16::MIN.saturating_add(4);

    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            enabled: true,
            max_downloads: Self::THREE,
            max_seeds: Self::THREE,
            max_active: Self::FIVE,
        }
    }
}

/// Seeding goals; reaching either configured goal pauses the torrent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Seeding {
    /// Goal for the ratio of lifetime uploaded bytes to wanted size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ratio: Option<Ratio>,
    /// Goal for time spent seeding, in minutes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minutes: Option<NonZeroU32>,
}

impl Seeding {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// A positive share ratio represented exactly in hundredths.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct Ratio(NonZeroU32);

impl Ratio {
    pub(crate) const fn from_hundredths(hundredths: NonZeroU32) -> Self {
        Self(hundredths)
    }

    pub(crate) const fn hundredths(self) -> u32 {
        self.0.get()
    }
}

/// A share ratio outside the supported range or precision.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("expected a finite positive ratio with at most two decimal places (maximum {})", f64::from(u32::MAX) / HUNDREDTHS)]
pub struct RatioError;

const HUNDREDTHS: f64 = 100.0;

impl TryFrom<f64> for Ratio {
    type Error = RatioError;

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "Rounded value is checked against the positive u32 range"
    )]
    fn try_from(value: f64) -> Result<Self, Self::Error> {
        let scaled = (value * HUNDREDTHS).round();
        if !(1.0..=f64::from(u32::MAX)).contains(&scaled)
            || (scaled / HUNDREDTHS).to_bits() != value.to_bits()
        {
            return Err(RatioError);
        }
        NonZeroU32::new(scaled as u32).map(Self).ok_or(RatioError)
    }
}

impl From<Ratio> for f64 {
    fn from(ratio: Ratio) -> Self {
        f64::from(ratio.0.get()) / HUNDREDTHS
    }
}

impl FromStr for Ratio {
    type Err = RatioError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let value: f64 = text.parse().map_err(|_parse_error| RatioError)?;
        Self::try_from(value)
    }
}

impl fmt::Display for Ratio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f64::from(*self).fmt(f)
    }
}

/// Desktop interaction preferences.
#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent preference toggles"
)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Behaviour {
    /// Show a notification when a download finishes.
    #[serde(skip_serializing_if = "is_true")]
    pub notify_on_finish: bool,
    /// Ask before removing torrents.
    #[serde(skip_serializing_if = "is_true")]
    pub confirm_remove: bool,
    /// Hide the window in the tray instead of quitting on close.
    #[serde(skip_serializing_if = "is_false")]
    pub close_to_tray: bool,
    /// Start with the window minimized.
    #[serde(skip_serializing_if = "is_false")]
    pub start_minimized: bool,
}

impl Behaviour {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl Default for Behaviour {
    fn default() -> Self {
        Self {
            notify_on_finish: true,
            confirm_remove: true,
            close_to_tray: false,
            start_minimized: false,
        }
    }
}

/// Saved geometry of the desktop window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WindowGeometry {
    /// Window width in logical pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<NonZeroU32>,
    /// Window height in logical pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<NonZeroU32>,
    /// Whether the window was maximized.
    #[serde(skip_serializing_if = "is_false")]
    pub maximized: bool,
}

impl WindowGeometry {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

const fn yes() -> bool {
    true
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "Serde passes references")]
fn is_false(value: &bool) -> bool {
    !value
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "Serde passes references")]
fn is_true(value: &bool) -> bool {
    *value
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "Serde passes references")]
fn is_three(value: &NonZeroU16) -> bool {
    *value == Queue::THREE
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "Serde passes references")]
fn is_five(value: &NonZeroU16) -> bool {
    *value == Queue::FIVE
}

/// Peer discovery beyond trackers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BitTorrent {
    /// Discover peers through the distributed hash table; enabled on first run.
    pub dht: bool,
    /// Discover peers on the local network; enabled on first run.
    pub lsd: bool,
}

/// Presentation preferences for the torrent table.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Table {
    /// If absent, the GUI chooses its own default sort.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort: Option<TableSort>,
    /// Columns in display order; an empty list uses the GUI registry defaults.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<ColumnLayout>,
}

impl Table {
    fn is_empty(&self) -> bool {
        self.sort.is_none() && self.columns.is_empty()
    }
}

/// A saved torrent table column.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColumnLayout {
    /// The stable registry ID.
    pub id: String,
    /// The column width in logical pixels.
    pub width: f32,
    /// Whether the column is shown.
    pub visible: bool,
}

/// A saved sort preference for the torrent table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableSort {
    /// The column ID, interpreted and validated by the GUI.
    pub column: String,
    /// The order to apply to the selected column.
    pub direction: SortDirection,
}

/// The order in which the GUI sorts a column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortDirection {
    /// Lower values appear first.
    Ascending,
    /// Higher values appear first.
    Descending,
}

/// Settings text that cannot be read, or settings that cannot be written as TOML.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    /// The settings file contains bytes that cannot be decoded as UTF-8.
    #[error("settings are not UTF-8 text")]
    NotUtf8(#[source] std::str::Utf8Error),
    /// The input is malformed TOML or does not match the settings schema.
    #[error("settings are not valid")]
    Invalid(#[source] toml::de::Error),
    /// The TOML has no top-level format version.
    #[error("settings have no `{VERSION_KEY}`")]
    MissingVersion,
    /// The declared version is not the expected integer format version.
    #[error("settings version {0} is not supported, expected {VERSION}")]
    UnsupportedVersion(toml::Value),
    /// A settings value cannot be serialized as TOML.
    #[error("settings cannot be written as TOML")]
    Unrepresentable(#[source] toml::ser::Error),
}

impl Settings {
    /// First-run settings; the download directory and listen port depend on the machine.
    #[must_use]
    pub fn with_defaults(download_dir: PathBuf, listen_port: NonZeroU16) -> Self {
        Self {
            downloads: Downloads {
                dir: download_dir,
                create_subfolder: true,
                start_paused: false,
                download_first: Vec::new(),
            },
            connection: Connection {
                listen_port,
                port_forwarding: yes(),
            },
            bittorrent: BitTorrent {
                dht: true,
                lsd: true,
            },
            table: Table {
                sort: None,
                columns: Vec::new(),
            },
            appearance: Appearance {
                color_scheme: ColorScheme::System,
                style: WidgetStyle::Fluent,
                accent: AccentColor::Default,
                density: Density::Normal,
                font_size: FontSize::DEFAULT,
                alternating_rows: true,
            },
            log: Log {
                level: LogLevel::Info,
            },
            speed: Speed::default(),
            queue: Queue::default(),
            seeding: Seeding::default(),
            behaviour: Behaviour::default(),
            window: WindowGeometry::default(),
        }
    }

    /// Reads settings written by [`Settings::to_toml`] or edited by the user.
    ///
    /// # Errors
    ///
    /// [`SettingsError`] when the text is not TOML, has another version, or has missing,
    /// unknown or out-of-range keys.
    pub fn from_toml(text: &str) -> Result<Self, SettingsError> {
        let mut table: toml::Table = text.parse().map_err(SettingsError::Invalid)?;
        let version = table
            .remove(VERSION_KEY)
            .ok_or(SettingsError::MissingVersion)?;
        if version.as_integer() != Some(VERSION) {
            return Err(SettingsError::UnsupportedVersion(version));
        }
        table.try_into().map_err(SettingsError::Invalid)
    }

    /// The settings as TOML text, including the format version.
    ///
    /// # Errors
    ///
    /// [`SettingsError::Unrepresentable`] when a path is not valid UTF-8.
    pub fn to_toml(&self) -> Result<String, SettingsError> {
        let mut table = toml::Table::try_from(self).map_err(SettingsError::Unrepresentable)?;
        table.insert(VERSION_KEY.to_owned(), VERSION.into());
        Ok(table.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCUMENT: &str = r#"
        version = 1

        [downloads]
        dir = "/home/user/Downloads"

        [connection]
        listen_port = 51413

        [bittorrent]
        dht = false
        lsd = false
    "#;

    fn settings() -> Settings {
        Settings::with_defaults(
            PathBuf::from("/home/user/Downloads"),
            NonZeroU16::new(51413).expect("non-zero"),
        )
    }

    #[test]
    fn reads_a_legacy_settings_document_with_preference_defaults() {
        let mut expected = settings();
        expected.bittorrent.dht = false;
        expected.bittorrent.lsd = false;

        assert_eq!(Settings::from_toml(DOCUMENT).unwrap(), expected);
        assert_eq!(expected.appearance.color_scheme, ColorScheme::System);
        assert_eq!(expected.log.level, LogLevel::Info);
        assert!(!expected.downloads.start_paused);
        assert!(expected.connection.port_forwarding);
        assert!(expected.queue.enabled);
        assert_eq!(expected.queue.max_downloads.get(), 3);
        assert_eq!(expected.queue.max_seeds.get(), 3);
        assert_eq!(expected.queue.max_active.get(), 5);
        assert!(expected.behaviour.confirm_remove);
    }

    #[test]
    fn written_settings_read_back_unchanged() {
        let text = settings().to_toml().unwrap();

        assert!(text.contains("version = 1"), "{text}");
        let document: toml::Table = text.parse().unwrap();
        assert!(!document.contains_key("table"), "{text}");
        assert!(!document.contains_key("appearance"), "{text}");
        assert!(!document.contains_key("log"), "{text}");
        for section in ["speed", "queue", "seeding", "behaviour", "window"] {
            assert!(!document.contains_key(section), "{text}");
        }
        assert!(document["downloads"].get("start_paused").is_none());
        assert!(document["connection"].get("port_forwarding").is_none());
        assert_eq!(Settings::from_toml(&text).unwrap(), settings());
    }

    #[test]
    fn first_release_preferences_round_trip() {
        let text = DOCUMENT
            .replace(
                "dir = \"/home/user/Downloads\"",
                "dir = \"/home/user/Downloads\"\nstart_paused = true\ndownload_first = [\"mkv\", \"mp4\"]",
            )
            .replace(
                "listen_port = 51413",
                "listen_port = 51413\nport_forwarding = false",
            );
        let text = format!(
            "{text}\n{}",
            r"
            [speed]
            download_limit = 512
            upload_limit = 128

            [queue]
            enabled = false
            max_downloads = 4
            max_seeds = 6
            max_active = 8

            [seeding]
            ratio = 2.0
            minutes = 60

            [behaviour]
            notify_on_finish = false
            confirm_remove = false
            close_to_tray = true
            start_minimized = true

            [window]
            width = 1024
            height = 768
            maximized = true
            "
        );
        let loaded = Settings::from_toml(&text).unwrap();
        let saved = loaded.to_toml().unwrap();
        let original: toml::Table = text.parse().unwrap();
        let written: toml::Table = saved.parse().unwrap();
        assert_eq!(written, original);
        assert_eq!(Settings::from_toml(&saved).unwrap(), loaded);
    }

    #[test]
    fn download_first_extensions_ignore_case_and_a_leading_dot() {
        let extension: Extension = ".MKV".parse().unwrap();

        assert_eq!(extension.to_string(), "mkv");
        assert!(extension.matches(Path::new("Show/Episode.mkv")));
        assert!(extension.matches(Path::new("Episode.Mkv")));
        assert!(!extension.matches(Path::new("Episode.mkv.part")));
        assert!(!extension.matches(Path::new("mkv")));
    }

    #[test]
    fn rejects_invalid_download_first_extensions() {
        for input in ["", ".", "tar.gz", "m kv", "a/b"] {
            let text = DOCUMENT.replace(
                "dir = \"/home/user/Downloads\"",
                &format!("dir = \"/home/user/Downloads\"\ndownload_first = [{input:?}]"),
            );
            let Err(SettingsError::Invalid(error)) = Settings::from_toml(&text) else {
                panic!("expected an invalid extension: {input:?}");
            };
            assert!(
                error.to_string().contains("expected a file extension"),
                "{error}"
            );
        }
    }

    #[test]
    fn rejects_invalid_seeding_ratios() {
        for input in ["0.0", "-1.0", "nan", "inf", "2.001", "42949672.96"] {
            let text = format!("{DOCUMENT}\n[seeding]\nratio = {input}");
            let Err(SettingsError::Invalid(error)) = Settings::from_toml(&text) else {
                panic!("expected an invalid ratio: {input}");
            };
            assert!(
                error
                    .to_string()
                    .contains("expected a finite positive ratio"),
                "{error}"
            );
        }
    }

    #[test]
    fn omits_default_fields_in_changed_sections() {
        let text = format!(
            "{DOCUMENT}\n[queue]\nenabled = false\n[behaviour]\nclose_to_tray = true\n[window]\nheight = 800"
        );
        let saved = Settings::from_toml(&text).unwrap().to_toml().unwrap();
        let original: toml::Table = text.parse().unwrap();
        let written: toml::Table = saved.parse().unwrap();
        assert_eq!(written, original);
    }

    #[test]
    fn appearance_and_log_preferences_round_trip() {
        for (scheme, scheme_text) in [(ColorScheme::Light, "light"), (ColorScheme::Dark, "dark")] {
            for (level, level_text) in [
                (LogLevel::Error, "error"),
                (LogLevel::Warn, "warn"),
                (LogLevel::Debug, "debug"),
                (LogLevel::Trace, "trace"),
            ] {
                let mut expected = settings();
                expected.appearance.color_scheme = scheme;
                expected.log.level = level;
                let text = expected.to_toml().unwrap();
                assert!(text.contains(&format!("color_scheme = \"{scheme_text}\"")));
                assert!(text.contains(&format!("level = \"{level_text}\"")));
                assert_eq!(Settings::from_toml(&text).unwrap(), expected);
            }
        }
    }

    #[test]
    fn appearance_font_size_round_trips_and_rejects_out_of_range() {
        let mut expected = settings();
        expected.appearance.font_size = FontSize::new(16).unwrap();
        let text = expected.to_toml().unwrap();
        assert!(text.contains("font_size = 16"), "{text}");
        assert_eq!(Settings::from_toml(&text).unwrap(), expected);

        for invalid in [0, 8, 25, 99] {
            let text = format!("{DOCUMENT}\n[appearance]\nfont_size = {invalid}");
            assert!(
                matches!(Settings::from_toml(&text), Err(SettingsError::Invalid(_))),
                "expected invalid font_size {invalid}"
            );
        }
    }

    #[test]
    fn rejects_unknown_appearance_and_log_preferences() {
        for section in [
            "[appearance]\ncolor_scheme = \"blue\"",
            "[appearance]\nstyle = \"native\"",
            "[log]\nlevel = \"verbose\"",
            "[appearance]\nextra = true",
            "[log]\nextra = true",
        ] {
            let text = format!("{DOCUMENT}\n{section}");
            assert!(matches!(
                Settings::from_toml(&text),
                Err(SettingsError::Invalid(_))
            ));
        }
    }

    #[test]
    fn widget_styles_round_trip_and_default_to_fluent() {
        let legacy = format!("{DOCUMENT}\n[appearance]\ncolor_scheme = \"dark\"");
        let mut settings = Settings::from_toml(&legacy).unwrap();
        assert_eq!(settings.appearance.style, WidgetStyle::Fluent);
        for (style, name) in [
            (WidgetStyle::Fluent, "fluent"),
            (WidgetStyle::Material, "material"),
            (WidgetStyle::Cupertino, "cupertino"),
            (WidgetStyle::Cosmic, "cosmic"),
        ] {
            settings.appearance.style = style;
            let text = settings.to_toml().unwrap();
            assert_eq!(
                text.contains(&format!("style = \"{name}\"")),
                style != WidgetStyle::Fluent
            );
            assert_eq!(Settings::from_toml(&text).unwrap(), settings);
            assert_eq!(
                Settings::from_toml(&format!("{legacy}\nstyle = \"{name}\"")).unwrap(),
                settings
            );
        }
    }

    #[test]
    fn reads_a_table_section_without_a_sort() {
        let text = format!("{DOCUMENT}\n[table]\n");

        assert_eq!(Settings::from_toml(&text).unwrap().table.sort, None);
    }

    #[test]
    fn written_table_sort_reads_back_unchanged() {
        for (direction, spelling) in [
            (SortDirection::Ascending, "ascending"),
            (SortDirection::Descending, "descending"),
        ] {
            let mut expected = settings();
            expected.table.sort = Some(TableSort {
                column: "size".to_owned(),
                direction,
            });

            let text = expected.to_toml().unwrap();

            assert!(text.contains("[table.sort]"), "{text}");
            assert!(!text.contains("columns"), "{text}");
            assert!(
                text.contains(&format!("direction = \"{spelling}\"")),
                "{text}"
            );
            assert_eq!(Settings::from_toml(&text).unwrap(), expected);
        }
    }

    #[test]
    fn written_table_columns_round_trip_in_display_order_with_sort() {
        let mut expected = settings();
        expected.table.sort = Some(TableSort {
            column: "size".into(),
            direction: SortDirection::Descending,
        });
        expected.table.columns = vec![
            ColumnLayout {
                id: "size".into(),
                width: 120.5,
                visible: false,
            },
            ColumnLayout {
                id: "name".into(),
                width: 300.0,
                visible: true,
            },
        ];
        let text = expected.to_toml().unwrap();
        assert_eq!(text.matches("[[table.columns]]").count(), 2, "{text}");
        assert_eq!(Settings::from_toml(&text).unwrap(), expected);
    }

    #[test]
    fn rejects_an_unknown_sort_direction() {
        let text =
            format!("{DOCUMENT}\n[table.sort]\ncolumn = \"size\"\ndirection = \"sideways\"\n");

        assert!(matches!(
            Settings::from_toml(&text),
            Err(SettingsError::Invalid(_))
        ));
    }

    #[test]
    fn rejects_an_unknown_table_sort_key() {
        let text = format!(
            "{DOCUMENT}\n[table.sort]\ncolumn = \"size\"\ndirection = \"descending\"\nextra = true\n"
        );

        assert!(matches!(
            Settings::from_toml(&text),
            Err(SettingsError::Invalid(_))
        ));
    }

    #[test]
    fn rejects_a_missing_or_other_version() {
        let missing = DOCUMENT.replace("version = 1", "");
        let other = DOCUMENT.replace("version = 1", "version = 2");

        assert!(matches!(
            Settings::from_toml(&missing),
            Err(SettingsError::MissingVersion)
        ));
        assert!(matches!(
            Settings::from_toml(&other),
            Err(SettingsError::UnsupportedVersion(_))
        ));
    }

    #[test]
    fn rejects_unknown_missing_and_out_of_range_keys() {
        let unknown = DOCUMENT.replace("dht = false", "dht = false\npex = true");
        let missing = DOCUMENT.replace("lsd = false\n", "");
        let zero_port = DOCUMENT.replace("51413", "0");

        for text in [unknown, missing, zero_port, "not toml".to_owned()] {
            assert!(
                matches!(Settings::from_toml(&text), Err(SettingsError::Invalid(_))),
                "{text}"
            );
        }
    }
}
