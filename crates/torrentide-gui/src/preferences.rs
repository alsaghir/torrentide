//! Preferences exchanged with the desktop window and validated at its input boundary.

use std::{num::NonZeroU16, path::PathBuf, pin::Pin};

use torrentide_core::{BitTorrent, ColorScheme, LogLevel, Settings, WidgetStyle};

const SCHEMES: [ColorScheme; 3] = [ColorScheme::System, ColorScheme::Light, ColorScheme::Dark];
const STYLES: [WidgetStyle; 4] = [
    WidgetStyle::Fluent,
    WidgetStyle::Material,
    WidgetStyle::Cupertino,
    WidgetStyle::Cosmic,
];
const LEVELS: [LogLevel; 5] = [
    LogLevel::Error,
    LogLevel::Warn,
    LogLevel::Info,
    LogLevel::Debug,
    LogLevel::Trace,
];

/// Validated values editable from the Preferences dialog.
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
    /// Diagnostic logging threshold.
    pub log_level: LogLevel,
}

impl From<&Settings> for Preferences {
    fn from(settings: &Settings) -> Self {
        Self {
            folder: settings.downloads.dir.clone(),
            port: settings.connection.listen_port,
            bittorrent: settings.bittorrent.clone(),
            color_scheme: settings.appearance.color_scheme,
            style: settings.appearance.style,
            log_level: settings.log.level,
        }
    }
}

#[derive(Default)]
pub(super) struct Draft {
    pub folder: String,
    pub port: String,
    pub dht: bool,
    pub lsd: bool,
    pub scheme: i32,
    pub style: i32,
    pub log_level: i32,
}

#[derive(Default)]
pub(super) struct Dialog {
    pub draft: Draft,
    pub error: String,
    pub browsing: bool,
}

pub(super) enum InputError {
    Folder,
    Port,
    Save,
    FolderEncoding,
    Browse,
}

pub(super) type FolderPicker = dyn Fn() -> Pin<Box<dyn Future<Output = Option<PathBuf>>>>;

pub(super) struct Panel {
    pub running: Preferences,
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
            log_level: choice_index(&LEVELS, &preferences.log_level),
        }
    }
}

pub(super) fn scheme_index(scheme: ColorScheme) -> i32 {
    choice_index(&SCHEMES, &scheme)
}

fn choice_index<T: PartialEq>(choices: &[T], value: &T) -> i32 {
    choices
        .iter()
        .position(|choice| choice == value)
        .and_then(|index| i32::try_from(index).ok())
        .expect("every preference choice has a corresponding combo box index")
}

pub(super) fn scheme(index: i32) -> ColorScheme {
    choice(&SCHEMES, index)
}

fn choice<T: Copy>(choices: &[T], index: i32) -> T {
    usize::try_from(index)
        .ok()
        .and_then(|index| choices.get(index).copied())
        .expect("the combo box index matches a preference choice")
}

impl TryFrom<Draft> for Preferences {
    type Error = InputError;

    fn try_from(draft: Draft) -> Result<Self, Self::Error> {
        if draft.folder.trim().is_empty() {
            return Err(InputError::Folder);
        }
        let port = draft
            .port
            .trim()
            .parse()
            .map_err(|_parse_error| InputError::Port)?;
        Ok(Self {
            folder: PathBuf::from(draft.folder),
            port,
            bittorrent: BitTorrent {
                dht: draft.dht,
                lsd: draft.lsd,
            },
            color_scheme: scheme(draft.scheme),
            style: choice(&STYLES, draft.style),
            log_level: choice(&LEVELS, draft.log_level),
        })
    }
}
