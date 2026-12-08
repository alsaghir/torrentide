//! Preferences exchanged with the desktop window and validated at its input boundary.

use std::{
    num::{NonZeroU16, NonZeroU32},
    path::PathBuf,
    pin::Pin,
};

use torrentide_core::{
    AccentColor, Behaviour, BitTorrent, ColorScheme, Density, Extension, FontSize, LogLevel, Queue,
    Seeding, Settings, Speed, WidgetStyle,
};

const SCHEMES: [ColorScheme; 3] = [ColorScheme::System, ColorScheme::Light, ColorScheme::Dark];
const STYLES: [WidgetStyle; 4] = [
    WidgetStyle::Fluent,
    WidgetStyle::Material,
    WidgetStyle::Cupertino,
    WidgetStyle::Cosmic,
];
const ACCENTS: [AccentColor; 7] = [
    AccentColor::Default,
    AccentColor::Blue,
    AccentColor::Teal,
    AccentColor::Green,
    AccentColor::Purple,
    AccentColor::Orange,
    AccentColor::Red,
];
const DENSITIES: [Density; 3] = [Density::Compact, Density::Normal, Density::Comfortable];
const LEVELS: [LogLevel; 5] = [
    LogLevel::Error,
    LogLevel::Warn,
    LogLevel::Info,
    LogLevel::Debug,
    LogLevel::Trace,
];

/// Validated values editable from the Preferences dialog.
#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent preference toggles"
)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preferences {
    /// Where subsequent torrents download their files.
    pub folder: PathBuf,
    /// Port the engine binds at startup.
    pub port: NonZeroU16,
    /// Peer discovery options used at startup.
    pub bittorrent: BitTorrent,
    /// Colour scheme applied to the window.
    pub color_scheme: ColorScheme,
    /// Widget style applied to the window.
    pub style: WidgetStyle,
    /// Accent colour used for highlights, active tabs, and progress bars.
    pub accent: AccentColor,
    /// Table row spacing and font density.
    pub density: Density,
    /// Base UI font size in logical pixels (`9..=24`).
    pub font_size: FontSize,
    /// Subtle alternating row shading in tables.
    pub alternating_rows: bool,
    /// Diagnostic logging threshold.
    pub log_level: LogLevel,
    /// Put multi-file torrents inside a subfolder named after the torrent.
    pub create_subfolder: bool,
    /// Add new torrents without starting them.
    pub start_paused: bool,
    /// Extensions of the files new torrents download before their others.
    pub download_first: Vec<Extension>,
    /// Map the listen port using `UPnP` at engine startup.
    pub port_forwarding: bool,
    /// Transfer rate limits.
    pub speed: Speed,
    /// Torrent concurrency limits.
    pub queue: Queue,
    /// Goals for completed torrents.
    pub seeding: Seeding,
    /// Desktop interaction preferences.
    pub behaviour: Behaviour,
}

impl From<&Settings> for Preferences {
    fn from(settings: &Settings) -> Self {
        Self {
            folder: settings.downloads.dir.clone(),
            port: settings.connection.listen_port,
            bittorrent: settings.bittorrent.clone(),
            color_scheme: settings.appearance.color_scheme,
            style: settings.appearance.style,
            accent: settings.appearance.accent,
            density: settings.appearance.density,
            font_size: settings.appearance.font_size,
            alternating_rows: settings.appearance.alternating_rows,
            log_level: settings.log.level,
            create_subfolder: settings.downloads.create_subfolder,
            start_paused: settings.downloads.start_paused,
            download_first: settings.downloads.download_first.clone(),
            port_forwarding: settings.connection.port_forwarding,
            speed: settings.speed.clone(),
            queue: settings.queue.clone(),
            seeding: settings.seeding.clone(),
            behaviour: settings.behaviour.clone(),
        }
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent dialog checkboxes"
)]
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Draft {
    pub folder: String,
    pub port: String,
    pub dht: bool,
    pub lsd: bool,
    pub scheme: i32,
    pub style: i32,
    pub accent: i32,
    pub density: i32,
    pub font_size: String,
    pub alternating_rows: bool,
    pub log_level: i32,
    pub create_subfolder: bool,
    pub start_paused: bool,
    pub download_first: String,
    pub port_forwarding: bool,
    pub download_limit: String,
    pub upload_limit: String,
    pub queue_enabled: bool,
    pub max_downloads: String,
    pub max_seeds: String,
    pub max_active: String,
    pub ratio_enabled: bool,
    pub ratio: String,
    pub minutes_enabled: bool,
    pub minutes: String,
    pub notify_on_finish: bool,
    pub confirm_remove: bool,
    pub close_to_tray: bool,
    pub start_minimized: bool,
}

#[derive(Default)]
pub(super) struct Dialog {
    pub draft: Draft,
    pub error: String,
    pub browsing: bool,
}

#[derive(Clone, Copy)]
pub(super) enum InputError {
    Folder,
    Port,
    Save,
    FolderEncoding,
    Browse,
    DownloadLimit,
    UploadLimit,
    QueueMaximum,
    Ratio,
    Minutes,
    DownloadFirst,
    FontSize,
}

#[derive(Clone, Copy, Default)]
pub(super) enum RemoveConfirmation {
    #[default]
    Prompt,
    KeepFiles,
}

impl From<&Behaviour> for RemoveConfirmation {
    fn from(behaviour: &Behaviour) -> Self {
        if behaviour.confirm_remove {
            Self::Prompt
        } else {
            Self::KeepFiles
        }
    }
}

pub(super) type FolderPicker = dyn Fn() -> Pin<Box<dyn Future<Output = Option<PathBuf>>>>;

pub(super) struct Panel {
    pub current: Box<dyn Fn() -> Preferences>,
    pub save: Box<dyn Fn(Preferences) -> Result<(), String>>,
    pub browse: Box<FolderPicker>,
}

impl From<&Preferences> for Draft {
    fn from(preferences: &Preferences) -> Self {
        Self {
            folder: preferences.folder.to_string_lossy().into_owned(),
            port: preferences.port.to_string(),
            dht: preferences.bittorrent.dht,
            lsd: preferences.bittorrent.lsd,
            scheme: scheme_index(preferences.color_scheme),
            style: choice_index(&STYLES, &preferences.style),
            accent: accent_index(preferences.accent),
            density: choice_index(&DENSITIES, &preferences.density),
            font_size: preferences.font_size.to_string(),
            alternating_rows: preferences.alternating_rows,
            log_level: choice_index(&LEVELS, &preferences.log_level),
            create_subfolder: preferences.create_subfolder,
            start_paused: preferences.start_paused,
            download_first: preferences
                .download_first
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" "),
            port_forwarding: preferences.port_forwarding,
            download_limit: optional_text(preferences.speed.download_limit),
            upload_limit: optional_text(preferences.speed.upload_limit),
            queue_enabled: preferences.queue.enabled,
            max_downloads: preferences.queue.max_downloads.to_string(),
            max_seeds: preferences.queue.max_seeds.to_string(),
            max_active: preferences.queue.max_active.to_string(),
            ratio_enabled: preferences.seeding.ratio.is_some(),
            ratio: optional_text(preferences.seeding.ratio),
            minutes_enabled: preferences.seeding.minutes.is_some(),
            minutes: optional_text(preferences.seeding.minutes),
            notify_on_finish: preferences.behaviour.notify_on_finish,
            confirm_remove: preferences.behaviour.confirm_remove,
            close_to_tray: preferences.behaviour.close_to_tray,
            start_minimized: preferences.behaviour.start_minimized,
        }
    }
}

pub(super) fn scheme_index(scheme: ColorScheme) -> i32 {
    choice_index(&SCHEMES, &scheme)
}

pub(super) fn accent_index(accent: AccentColor) -> i32 {
    choice_index(&ACCENTS, &accent)
}

pub(super) fn density_index(density: Density) -> i32 {
    choice_index(&DENSITIES, &density)
}

pub(super) fn choice_index<T: PartialEq>(choices: &[T], value: &T) -> i32 {
    choices
        .iter()
        .position(|choice| choice == value)
        .and_then(|index| i32::try_from(index).ok())
        .expect("every preference choice has a corresponding combo box index")
}

pub(super) fn scheme(index: i32) -> ColorScheme {
    choice(&SCHEMES, index)
}

pub(super) fn choice<T: Copy>(choices: &[T], index: i32) -> T {
    usize::try_from(index)
        .ok()
        .and_then(|index| choices.get(index).copied())
        .expect("the combo box index matches a preference choice")
}

pub(super) fn optional_text(value: Option<impl ToString>) -> String {
    value.map_or_else(String::new, |value| value.to_string())
}

pub(super) fn speed_limit(text: &str, error: InputError) -> Result<Option<NonZeroU32>, InputError> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let limit = text.parse().map_err(|_parse_error| error)?;
    Ok(NonZeroU32::new(limit))
}

impl Draft {
    pub fn validate(self, current_queue: &Queue) -> Result<Preferences, InputError> {
        let draft = self;
        if draft.folder.trim().is_empty() {
            return Err(InputError::Folder);
        }
        let port = draft
            .port
            .trim()
            .parse()
            .map_err(|_parse_error| InputError::Port)?;
        let font_size = draft
            .font_size
            .trim()
            .parse()
            .map_err(|_parse_error| InputError::FontSize)?;
        let maximum = |text: &str, current| match text.trim().parse() {
            Ok(value) => Ok(value),
            Err(_) if !draft.queue_enabled => Ok(current),
            Err(_) => Err(InputError::QueueMaximum),
        };
        Ok(Preferences {
            folder: PathBuf::from(draft.folder),
            port,
            bittorrent: BitTorrent {
                dht: draft.dht,
                lsd: draft.lsd,
            },
            color_scheme: scheme(draft.scheme),
            style: choice(&STYLES, draft.style),
            accent: choice(&ACCENTS, draft.accent),
            density: choice(&DENSITIES, draft.density),
            font_size,
            alternating_rows: draft.alternating_rows,
            log_level: choice(&LEVELS, draft.log_level),
            create_subfolder: draft.create_subfolder,
            start_paused: draft.start_paused,
            download_first: draft
                .download_first
                .split(|character: char| {
                    matches!(character, ';' | ',') || character.is_whitespace()
                })
                .filter(|extension| !extension.is_empty())
                .map(str::parse)
                .collect::<Result<_, _>>()
                .map_err(|_parse_error| InputError::DownloadFirst)?,
            port_forwarding: draft.port_forwarding,
            speed: Speed {
                download_limit: speed_limit(&draft.download_limit, InputError::DownloadLimit)?,
                upload_limit: speed_limit(&draft.upload_limit, InputError::UploadLimit)?,
            },
            queue: Queue {
                enabled: draft.queue_enabled,
                max_downloads: maximum(&draft.max_downloads, current_queue.max_downloads)?,
                max_seeds: maximum(&draft.max_seeds, current_queue.max_seeds)?,
                max_active: maximum(&draft.max_active, current_queue.max_active)?,
            },
            seeding: Seeding {
                ratio: draft
                    .ratio_enabled
                    .then(|| {
                        draft
                            .ratio
                            .trim()
                            .parse()
                            .map_err(|_parse_error| InputError::Ratio)
                    })
                    .transpose()?,
                minutes: draft
                    .minutes_enabled
                    .then(|| {
                        draft
                            .minutes
                            .trim()
                            .parse()
                            .map_err(|_parse_error| InputError::Minutes)
                    })
                    .transpose()?,
            },
            behaviour: Behaviour {
                notify_on_finish: draft.notify_on_finish,
                confirm_remove: draft.confirm_remove,
                close_to_tray: draft.close_to_tray,
                start_minimized: draft.start_minimized,
            },
        })
    }
}
