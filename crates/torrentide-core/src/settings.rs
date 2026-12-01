//! Global settings, their TOML form and their file.

mod file;

use std::{num::NonZeroU16, path::PathBuf};

use serde::{Deserialize, Serialize};

pub use file::{LoadedSettings, SettingsFile, SettingsFileError};

/// Format version written to and required from the file; bumped on incompatible changes.
const VERSION: i64 = 1;
const VERSION_KEY: &str = "version";

/// Settings that apply to every torrent unless a torrent overrides them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub downloads: Downloads,
    pub connection: Connection,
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
}

/// Window appearance preferences.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Appearance {
    /// Colour scheme used by the desktop window.
    pub color_scheme: ColorScheme,
    /// Widget style used by the desktop window.
    #[serde(skip_serializing_if = "WidgetStyle::is_default")]
    pub style: WidgetStyle,
}

impl Appearance {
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
    pub dir: PathBuf,
}

/// How peers reach the client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    pub listen_port: NonZeroU16,
}

/// Peer discovery beyond trackers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BitTorrent {
    pub dht: bool,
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
    #[error("settings are not UTF-8 text")]
    NotUtf8(#[source] std::str::Utf8Error),
    #[error("settings are not valid")]
    Invalid(#[source] toml::de::Error),
    #[error("settings have no `{VERSION_KEY}`")]
    MissingVersion,
    #[error("settings version {0} is not supported, expected {VERSION}")]
    UnsupportedVersion(toml::Value),
    #[error("settings cannot be written as TOML")]
    Unrepresentable(#[source] toml::ser::Error),
}

impl Settings {
    /// First-run settings; the download directory and listen port depend on the machine.
    #[must_use]
    pub const fn with_defaults(download_dir: PathBuf, listen_port: NonZeroU16) -> Self {
        Self {
            downloads: Downloads { dir: download_dir },
            connection: Connection { listen_port },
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
            },
            log: Log {
                level: LogLevel::Info,
            },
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
    }

    #[test]
    fn written_settings_read_back_unchanged() {
        let text = settings().to_toml().unwrap();

        assert!(text.contains("version = 1"), "{text}");
        let document: toml::Table = text.parse().unwrap();
        assert!(!document.contains_key("table"), "{text}");
        assert!(!document.contains_key("appearance"), "{text}");
        assert!(!document.contains_key("log"), "{text}");
        assert_eq!(Settings::from_toml(&text).unwrap(), settings());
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
