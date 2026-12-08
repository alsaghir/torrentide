//! Style-independent interface to the compiled Slint components.

use std::rc::{Rc, Weak};

#[cfg(any(test, feature = "testing"))]
use i_slint_backend_testing::ElementQuery;
use slint::{PhysicalPosition, PlatformError, SharedString, VecModel};
use torrentide_core::{ColorScheme, WidgetStyle, WindowGeometry};

use crate::columns::{Align, CellKind, Sort};
use crate::details::OptionsDraft;
use crate::preferences::{Dialog, InputError, RemoveConfirmation};
use crate::{Failure, Preferences, Window};

#[derive(Clone, Copy)]
pub(super) enum TrayAction {
    Toggle,
    Quit,
}

pub(super) trait TrayUi {
    fn set_visible(&self, visible: bool);
    fn set_window_visible(&self, visible: bool);

    #[cfg(any(test, feature = "testing"))]
    fn is_visible(&self) -> bool;
    #[cfg(any(test, feature = "testing"))]
    fn dispatch(&self, action: TrayAction);
}

#[cfg(any(test, feature = "testing"))]
thread_local! {
    pub(super) static HEADLESS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(any(test, feature = "testing"))]
struct TestTray {
    visible: std::cell::Cell<bool>,
    action: Rc<dyn Fn(TrayAction)>,
}

#[cfg(any(test, feature = "testing"))]
impl TrayUi for TestTray {
    fn set_visible(&self, visible: bool) {
        self.visible.set(visible);
    }

    fn set_window_visible(&self, _visible: bool) {}

    fn is_visible(&self) -> bool {
        self.visible.get()
    }

    fn dispatch(&self, action: TrayAction) {
        (self.action)(action);
    }
}

pub(super) struct ColumnSpec {
    pub id: &'static str,
    pub width: f32,
    pub align: Align,
    pub kind: CellKind,
}

pub(super) struct ColumnChoice {
    pub id: &'static str,
    pub visible: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Cell {
    pub text: SharedString,
    pub fraction: f32,
    pub queued: bool,
}

#[derive(Clone)]
pub(super) struct Row {
    pub cells: Rc<VecModel<Cell>>,
    pub label: SharedString,
    pub selected: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct FileRow {
    pub index: i32,
    pub path: SharedString,
    pub size: SharedString,
    pub progress: SharedString,
    pub wanted: bool,
    pub priority: SharedString,
    pub selected: bool,
    pub pieces: Vec<i32>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct PeerRow {
    pub address: SharedString,
    pub client: SharedString,
    pub transport: SharedString,
    pub downloaded: SharedString,
    pub uploaded: SharedString,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TrackerStatus {
    NotContacted,
    Stopped,
    Updating,
    Working,
    Rejected,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct GeneralInfo {
    pub name: SharedString,
    pub info_hash: SharedString,
    pub save_path: SharedString,
    pub visibility: SharedString,
    pub size: SharedString,
    pub downloaded: SharedString,
    pub uploaded: SharedString,
    pub ratio: SharedString,
    pub added_on: SharedString,
    pub completed_on: SharedString,
    pub pieces: SharedString,
    pub comment: SharedString,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct TrackerRow {
    pub url: SharedString,
    pub status: TrackerStatus,
    /// The warning of a working tracker, or why it is not working.
    pub message: SharedString,
    pub seeders: SharedString,
    pub leechers: SharedString,
    pub peers: SharedString,
    pub next_announce: SharedString,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct ThemeColors {
    pub accent_background: slint::Color,
    pub accent_foreground: slint::Color,
    pub selection_background: slint::Color,
    pub selection_foreground: slint::Color,
    pub control_background: slint::Color,
    pub control_hover: slint::Color,
    pub control_pressed: slint::Color,
    pub field_background: slint::Color,
}

pub(super) trait Ui {
    #[cfg(test)]
    fn window(&self) -> &slint::Window;
    fn geometry(&self) -> WindowGeometry;
    fn set_geometry(&self, geometry: &WindowGeometry);
    fn is_visible(&self) -> bool;
    fn position(&self) -> PhysicalPosition;
    fn set_position(&self, position: PhysicalPosition);
    fn show(&self) -> Result<(), PlatformError>;
    fn activate(&self);
    fn hide(&self) -> Result<(), PlatformError>;
    fn set_tray_available(&self, available: bool);
    fn bind(&self, window: &Weak<Window>, rows: &Rc<VecModel<Row>>);
    fn set_columns(&self, columns: &[ColumnSpec], choices: &[ColumnChoice]);
    fn set_column_width(&self, index: usize, width: f32);
    fn reveal_row(&self, index: i32);
    fn set_sort(&self, sort: Sort);
    fn set_actions(&self, can_pause: bool, can_resume: bool, selected_count: i32);
    fn set_count(&self, count: String);
    fn set_download(&self, rate: String);
    fn set_upload(&self, rate: String);
    fn set_failure(&self, failure: Option<(Failure, &str)>);
    fn close_magnet_dialog(&self);
    fn apply_scheme(&self, scheme: ColorScheme);
    fn set_running_preferences(&self, preferences: &Preferences);
    fn apply_appearance(&self, accent: i32, density: i32, font_size: i32, alternating_rows: bool);
    fn mark_preferences_clean(&self);
    fn mark_options_clean(&self);
    fn set_remove_confirmation(&self, confirmation: RemoveConfirmation);
    fn preferences_dialog(&self) -> Option<Dialog>;
    fn show_preferences(&self, dialog: Dialog);
    fn close_preferences(&self);
    fn show_preferences_error(&self, error: InputError, detail: String);
    fn set_preferences_browsing(&self, browsing: bool);
    fn set_preferences_folder(&self, folder: &str);
    fn set_details_visible(&self, visible: bool);
    fn set_general(&self, general: &GeneralInfo);
    fn set_details(
        &self,
        files: &[FileRow],
        peers: &[PeerRow],
        trackers: &[TrackerRow],
        private: bool,
    );
    fn set_file_sort(&self, column: &str, ascending: bool);
    fn copy_to_clipboard(&self, text: &str);
    fn set_sidebar_visible(&self, visible: bool);
    fn set_filter_counts(&self, counts: crate::filter::StateCounts);
    fn set_filter_state(&self, index: i32);
    fn show_trackers_input(&self, text: &str);
    fn torrent_options(&self) -> OptionsDraft;
    fn show_torrent_options(&self, draft: OptionsDraft);
    fn set_torrent_options_error(&self, error: Option<InputError>);

    #[cfg(any(test, feature = "testing"))]
    fn request_close(&self);
    #[cfg(any(test, feature = "testing"))]
    fn query(&self) -> ElementQuery;
    #[cfg(any(test, feature = "testing"))]
    fn cell_texts(&self) -> Vec<Vec<String>>;
    #[cfg(any(test, feature = "testing"))]
    fn selected_rows(&self) -> Vec<String>;
    #[cfg(any(test, feature = "testing"))]
    fn color_scheme(&self) -> ColorScheme;
    #[cfg(test)]
    fn preferences_restart(&self) -> bool;
    #[cfg(test)]
    fn invoke_row_clicked(&self, index: i32, control: bool, shift: bool);
    #[cfg(test)]
    fn theme_colors(&self) -> ThemeColors;
}

macro_rules! styles {
    ($($style:ident => $variant:ident),+ $(,)?) => {
        $(
            mod $style {
                #[expect(
                    trivial_numeric_casts,
                    missing_debug_implementations,
                    clippy::clone_on_ref_ptr,
                    clippy::semicolon_outside_block,
                    reason = "generated by slint-build"
                )]
                mod generated {
                    include!(concat!(env!("OUT_DIR"), "/", stringify!($style), ".rs"));
                }

                include!("ui_binding.rs");
            }
        )+

        pub(super) fn create(style: WidgetStyle) -> Result<Rc<dyn Ui>, PlatformError> {
            match style {
                $(WidgetStyle::$variant => $style::create(),)+
            }
        }

        pub(super) fn create_tray(
            style: WidgetStyle,
            action: Rc<dyn Fn(TrayAction)>,
        ) -> Result<Rc<dyn TrayUi>, PlatformError> {
            #[cfg(any(test, feature = "testing"))]
            if HEADLESS.get() {
                return Ok(Rc::new(TestTray { visible: std::cell::Cell::default(), action }));
            }
            match style {
                $(WidgetStyle::$variant => $style::create_tray(action),)+
            }
        }
    };
}

styles!(fluent => Fluent, material => Material, cupertino => Cupertino, cosmic => Cosmic);
