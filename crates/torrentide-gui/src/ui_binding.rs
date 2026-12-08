use std::{num::NonZeroU32, rc::{Rc, Weak}};

#[cfg(any(test, feature = "testing"))]
use i_slint_backend_testing::ElementQuery;
use slint::Model as _;
use slint::{CloseRequestResponse, ComponentHandle, LogicalSize, ModelExt as _, ModelRc, PhysicalPosition, PlatformError, SharedString, VecModel};
use torrentide_core::{ColorScheme, QueueMove, RemoveMode, SortDirection, WindowGeometry, prefill_links};

use super::{
    ColumnChoice, ColumnSpec, FileRow, GeneralInfo, PeerRow, Row, TrackerRow, TrackerStatus,
    TrayAction, TrayUi, Ui,
};
use crate::columns::{Align, CellKind, Sort};
use crate::details::OptionsDraft;
use crate::preferences::{self, Dialog, Draft, InputError, RemoveConfirmation};
use crate::selection::{ClickMode, Navigation};
use crate::{Action, Failure, Preferences, Window};
use generated::{
    Cell, CellAlign, FailureKind, MainWindow, PreferencesDraft, PreferencesError, TableMove, ToolbarAction,
    TorrentOptionsDraft, TorrentRow, Tray,
};

pub(super) fn create() -> Result<Rc<dyn Ui>, PlatformError> {
    Ok(Rc::new(Binding(MainWindow::new()?)))
}

pub(super) fn create_tray(
    action: Rc<dyn Fn(TrayAction)>,
) -> Result<Rc<dyn TrayUi>, PlatformError> {
    let tray = Tray::new()?;
    let toggle = Rc::clone(&action);
    tray.on_toggle_window(move || toggle(TrayAction::Toggle));
    tray.on_quit(move || action(TrayAction::Quit));
    Ok(Rc::new(tray))
}

impl TrayUi for Tray {
    fn set_visible(&self, visible: bool) {
        self.set_enabled(visible);
    }

    fn set_window_visible(&self, visible: bool) {
        Self::set_window_visible(self, visible);
    }

    #[cfg(any(test, feature = "testing"))]
    fn is_visible(&self) -> bool {
        self.get_enabled()
    }

    #[cfg(any(test, feature = "testing"))]
    fn dispatch(&self, action: TrayAction) {
        match action {
            TrayAction::Toggle => self.invoke_toggle_window(),
            TrayAction::Quit => self.invoke_quit(),
        }
    }
}

struct Binding(MainWindow);

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "window dimensions are rounded and the conversion saturates at the integer bounds"
)]
fn logical_pixels(value: f32) -> Option<NonZeroU32> {
    NonZeroU32::new(value.round() as u32)
}

#[expect(clippy::cast_precision_loss, reason = "Slint takes dimensions as f32")]
fn as_logical(value: NonZeroU32) -> f32 {
    value.get() as f32
}

fn torrent_action(action: ToolbarAction) -> Action {
    match action {
        ToolbarAction::Pause => Action::Pause,
        ToolbarAction::Resume => Action::Resume,
        ToolbarAction::ForceStart => Action::ForceStart,
        ToolbarAction::Recheck => Action::Recheck,
        ToolbarAction::QueueTop => Action::Move(QueueMove::Top),
        ToolbarAction::QueueUp => Action::Move(QueueMove::Up),
        ToolbarAction::QueueDown => Action::Move(QueueMove::Down),
        ToolbarAction::QueueBottom => Action::Move(QueueMove::Bottom),
        ToolbarAction::RemoveKeepingFiles => Action::Remove(RemoveMode::KeepFiles),
        ToolbarAction::RemoveDeletingFiles => Action::Remove(RemoveMode::DeleteFiles),
    }
}

fn input_error(error: InputError) -> PreferencesError {
    match error {
        InputError::Folder => PreferencesError::Folder,
        InputError::Port => PreferencesError::Port,
        InputError::Save => PreferencesError::Save,
        InputError::FolderEncoding => PreferencesError::FolderEncoding,
        InputError::Browse => PreferencesError::Browse,
        InputError::DownloadLimit => PreferencesError::DownloadLimit,
        InputError::UploadLimit => PreferencesError::UploadLimit,
        InputError::QueueMaximum => PreferencesError::QueueMaximum,
        InputError::Ratio => PreferencesError::Ratio,
        InputError::Minutes => PreferencesError::Minutes,
        InputError::DownloadFirst => PreferencesError::DownloadFirst,
        InputError::FontSize => PreferencesError::FontSize,
    }
}

/// Updates `model` in place when its length is unchanged, so list views keep their scroll position.
fn sync_model<T: Clone + PartialEq + 'static>(model: &ModelRc<T>, rows: Vec<T>, set: impl FnOnce(ModelRc<T>)) {
    if model.row_count() == rows.len() {
        for (index, row) in rows.into_iter().enumerate() {
            if model.row_data(index).as_ref() != Some(&row) {
                model.set_row_data(index, row);
            }
        }
    } else {
        set(ModelRc::new(VecModel::from(rows)));
    }
}

impl Ui for Binding {
    #[cfg(test)]
    fn window(&self) -> &slint::Window {
        self.0.window()
    }

    fn geometry(&self) -> WindowGeometry {
        let window = self.0.window();
        let size = window.size().to_logical(window.scale_factor());
        WindowGeometry {
            width: logical_pixels(size.width),
            height: logical_pixels(size.height),
            maximized: window.is_maximized(),
        }
    }

    fn set_geometry(&self, geometry: &WindowGeometry) {
        let window = self.0.window();
        if geometry.width.is_some() || geometry.height.is_some() {
            window.set_size(LogicalSize::new(
                geometry.width.map_or_else(|| self.0.get_default_width(), as_logical),
                geometry.height.map_or_else(|| self.0.get_default_height(), as_logical),
            ));
        }
        window.set_maximized(geometry.maximized);
    }

    fn is_visible(&self) -> bool {
        self.0.window().is_visible()
    }

    fn position(&self) -> PhysicalPosition {
        self.0.window().position()
    }

    fn set_position(&self, position: PhysicalPosition) {
        self.0.window().set_position(position);
    }

    fn show(&self) -> Result<(), PlatformError> {
        self.0.show()
    }

    fn activate(&self) {
        use slint::winit_030::WinitWindowAccessor as _;

        let window = self.0.window();
        window.set_minimized(false);
        window.with_winit_window(slint::winit_030::winit::window::Window::focus_window);
    }

    fn hide(&self) -> Result<(), PlatformError> {
        self.0.hide()
    }

    fn set_tray_available(&self, available: bool) {
        self.0.set_tray_available(available);
    }

    fn bind(&self, window: &Weak<Window>, rows: &Rc<VecModel<Row>>) {
        let target = Weak::clone(window);
        self.0.window().on_close_requested(move || {
            if let Some(window) = target.upgrade() {
                window.request_close();
            }
            CloseRequestResponse::KeepWindowShown
        });
        self.0
            .set_rows(ModelRc::new(Rc::clone(rows).map(|row| TorrentRow {
                // The mapping forwards cell notifications without resetting the enclosing row.
                cells: ModelRc::new(row.cells.map(|cell| Cell {
                    text: cell.text,
                    fraction: cell.fraction,
                    queued: cell.queued,
                })),
                label: row.label,
                selected: row.selected,
            })));

        let target = Weak::clone(window);
        self.0.on_sort_clicked(move |id| {
            if let Some(window) = target.upgrade() {
                window.sort_clicked(id.as_str());
            }
        });
        self.bind_columns(window);
        let target = Weak::clone(window);
        self.0.on_table_moved(move |movement, extend, step| {
            let step = usize::try_from(step).unwrap_or(1);
            if let Some(window) = target.upgrade() {
                window.navigate(match movement {
                    TableMove::Up | TableMove::PageUp => Navigation::Up(step),
                    TableMove::Down | TableMove::PageDown => Navigation::Down(step),
                    TableMove::Home => Navigation::Home,
                    TableMove::End => Navigation::End,
                    TableMove::All => Navigation::All,
                }, extend);
            }
        });
        let target = Weak::clone(window);
        self.0.on_row_clicked(move |index, control, shift| {
            if let Some(window) = target.upgrade() {
                window.row_clicked(index, ClickMode::from_modifiers(control, shift));
            }
        });
        let target = Weak::clone(window);
        self.0.on_clear_selection(move || {
            if let Some(window) = target.upgrade() {
                window.clear_selection();
            }
        });
        let target = Weak::clone(window);
        self.0.on_row_menu_requested(move |index| {
            if let Some(window) = target.upgrade() {
                window.row_menu_requested(index);
            }
        });
        let target = Weak::clone(window);
        self.0.on_add_clicked(move || {
            if let Some(window) = target.upgrade() {
                window.add_clicked();
            }
        });
        self.bind_entry_dialog(window);
        let target = Weak::clone(window);
        self.0.on_action_clicked(move |action| {
            if let Some(window) = target.upgrade() {
                window.action_clicked(torrent_action(action));
            }
        });
        let target = Weak::clone(window);
        self.0.on_dismiss_failure(move || {
            if let Some(window) = target.upgrade() {
                window.set_failure(None);
            }
        });
        let target = Weak::clone(window);
        self.0.on_open_preferences(move || {
            if let Some(window) = target.upgrade() {
                window.open_preferences();
            }
        });
        let target = Weak::clone(window);
        self.0.on_save_preferences(move |draft| {
            if let Some(window) = target.upgrade() {
                window.save_preferences(draft.into());
            }
        });
        let target = Weak::clone(window);
        self.0.on_browse_preferences(move || {
            if let Some(window) = target.upgrade() {
                window.browse_preferences();
            }
        });
        self.bind_details(window);
    }

    fn set_columns(&self, columns: &[ColumnSpec], choices: &[ColumnChoice]) {
        let columns: Vec<_> = columns.iter().map(|column| generated::ColumnSpec {
            id: column.id.into(),
            width: column.width,
            align: match column.align {
                Align::Start => CellAlign::Start,
                Align::End => CellAlign::End,
            },
            kind: match column.kind {
                CellKind::Text => generated::CellKind::Text,
                CellKind::Progress => generated::CellKind::Progress,
            },
        }).collect();
        let choices: Vec<_> = choices.iter().map(|choice| generated::ColumnChoice {
            id: choice.id.into(),
            visible: choice.visible,
        }).collect();
        self.0.set_columns(ModelRc::new(VecModel::from(columns)));
        sync_model(&self.0.get_column_choices(), choices, |model| {
            self.0.set_column_choices(model);
        });
        self.0.set_table_width(columns_total(&self.0.get_columns()));
    }

    fn set_column_width(&self, index: usize, width: f32) {
        let columns = self.0.get_columns();
        if let Some(mut column) = columns.row_data(index) {
            column.width = width;
            columns.set_row_data(index, column);
        }
        self.0.set_table_width(columns_total(&columns));
    }

    fn reveal_row(&self, index: i32) {
        self.0.invoke_reveal_row(index);
    }

    fn set_sort(&self, sort: Sort) {
        self.0.set_sort_column(sort.column.as_str().into());
        self.0
            .set_sort_ascending(sort.direction == SortDirection::Ascending);
    }

    fn set_actions(&self, can_pause: bool, can_resume: bool, selected_count: i32) {
        self.0.set_can_pause(can_pause);
        self.0.set_can_resume(can_resume);
        self.0.set_selected_count(selected_count);
    }

    fn set_count(&self, count: String) {
        self.0.set_torrent_count(count.into());
    }

    fn set_download(&self, rate: String) {
        self.0.set_download_rate(rate.into());
    }

    fn set_upload(&self, rate: String) {
        self.0.set_upload_rate(rate.into());
    }

    fn set_failure(&self, failure: Option<(Failure, &str)>) {
        let (kind, detail) = failure.map_or((FailureKind::None, ""), |(kind, detail)| {
            let kind = match kind {
                Failure::AddFile => FailureKind::AddFile,
                Failure::AddMagnet => FailureKind::AddMagnet,
                Failure::AddPeers => FailureKind::AddPeers,
                Failure::Pause => FailureKind::Pause,
                Failure::Resume => FailureKind::Resume,
                Failure::ForceStart => FailureKind::ForceStart,
                Failure::Recheck => FailureKind::Recheck,
                Failure::QueueMove => FailureKind::QueueMove,
                Failure::Remove => FailureKind::Remove,
                Failure::EngineSettings => FailureKind::EngineSettings,
                Failure::TorrentOptions => FailureKind::TorrentOptions,
                Failure::Files => FailureKind::Files,
                Failure::FileOrder => FailureKind::FileOrder,
                Failure::Trackers => FailureKind::Trackers,
                Failure::Reannounce => FailureKind::Reannounce,
                Failure::MoveData => FailureKind::MoveData,
                Failure::OpenFolder => FailureKind::OpenFolder,
            };
            (kind, detail)
        });
        self.0.set_failure_detail(detail.into());
        self.0.set_failure_kind(kind);
    }

    fn close_magnet_dialog(&self) {
        self.0.invoke_close_magnet_dialog();
    }

    fn apply_scheme(&self, scheme: ColorScheme) {
        self.0
            .invoke_apply_color_scheme(preferences::scheme_index(scheme));
    }

    fn set_running_preferences(&self, preferences: &Preferences) {
        self.0
            .set_running_preferences(Draft::from(preferences).into());
    }

    fn apply_appearance(&self, accent: i32, density: i32, font_size: i32, alternating_rows: bool) {
        self.0.invoke_apply_accent(accent);
        self.0.set_ui_density(density);
        self.0.invoke_apply_font_size(font_size);
        self.0.set_alternating_rows(alternating_rows);
    }

    fn mark_preferences_clean(&self) {
        self.0.invoke_mark_preferences_clean();
    }

    fn mark_options_clean(&self) {
        self.0.invoke_mark_options_clean();
    }

    fn set_remove_confirmation(&self, confirmation: RemoveConfirmation) {
        self.0
            .set_confirm_remove(matches!(confirmation, RemoveConfirmation::Prompt));
    }

    fn preferences_dialog(&self) -> Option<Dialog> {
        self.0.get_preferences_open().then(|| Dialog {
            draft: self.0.invoke_preferences_draft().into(),
            error: self.0.get_preferences_error().into(),
            browsing: self.0.get_preferences_browsing(),
        })
    }

    fn show_preferences(&self, dialog: Dialog) {
        self.0.invoke_show_preferences(dialog.draft.into());
        self.0.set_preferences_error(dialog.error.into());
        self.0.set_preferences_browsing(dialog.browsing);
    }

    fn close_preferences(&self) {
        self.0.invoke_close_preferences();
    }

    fn show_preferences_error(&self, error: InputError, detail: String) {
        self.0.invoke_show_preferences_error(input_error(error), detail.into());
    }

    fn set_preferences_browsing(&self, browsing: bool) {
        self.0.set_preferences_browsing(browsing);
    }

    fn set_preferences_folder(&self, folder: &str) {
        self.0.invoke_set_preferences_folder(folder.into());
    }

    fn set_details_visible(&self, visible: bool) {
        self.0.set_details_visible(visible);
    }

    fn set_general(&self, general: &GeneralInfo) {
        self.0.set_general(generated::GeneralInfo {
            name: general.name.clone(),
            info_hash: general.info_hash.clone(),
            save_path: general.save_path.clone(),
            visibility: general.visibility.clone(),
            size: general.size.clone(),
            downloaded: general.downloaded.clone(),
            uploaded: general.uploaded.clone(),
            ratio: general.ratio.clone(),
            added_on: general.added_on.clone(),
            completed_on: general.completed_on.clone(),
            pieces: general.pieces.clone(),
            comment: general.comment.clone(),
        });
    }

    fn copy_to_clipboard(&self, text: &str) {
        self.0.invoke_copy_to_clipboard(text.into());
    }

    fn set_sidebar_visible(&self, visible: bool) {
        self.0.set_sidebar_visible(visible);
    }

    fn set_filter_counts(&self, counts: crate::filter::StateCounts) {
        self.0.set_filter_counts(generated::FilterCounts {
            all: counts.all,
            downloading: counts.downloading,
            seeding: counts.seeding,
            active: counts.active,
            paused: counts.paused,
            queued: counts.queued,
            failed: counts.failed,
        });
    }

    fn set_filter_state(&self, index: i32) {
        self.0.set_filter_state(index);
    }

    fn set_details(&self, files: &[FileRow], peers: &[PeerRow], trackers: &[TrackerRow], private: bool) {
        let files = files.iter().map(|file| generated::FileRow {
            index: file.index,
            path: file.path.clone(),
            size: file.size.clone(),
            progress: file.progress.clone(),
            wanted: file.wanted,
            priority: file.priority.clone(),
            selected: file.selected,
            pieces: ModelRc::new(VecModel::from(file.pieces.clone())),
        }).collect();
        sync_model(&self.0.get_files(), files, |model| self.0.set_files(model));
        let peers = peers.iter().map(|peer| generated::PeerRow {
            address: peer.address.clone(),
            client: peer.client.clone(),
            transport: peer.transport.clone(),
            downloaded: peer.downloaded.clone(),
            uploaded: peer.uploaded.clone(),
        }).collect();
        sync_model(&self.0.get_peers(), peers, |model| self.0.set_peers(model));
        let trackers = trackers.iter().map(|tracker| generated::TrackerRow {
            url: tracker.url.clone(),
            status: match tracker.status {
                TrackerStatus::NotContacted => generated::TrackerStatus::NotContacted,
                TrackerStatus::Stopped => generated::TrackerStatus::Stopped,
                TrackerStatus::Updating => generated::TrackerStatus::Updating,
                TrackerStatus::Working => generated::TrackerStatus::Working,
                TrackerStatus::Rejected => generated::TrackerStatus::Rejected,
                TrackerStatus::Failed => generated::TrackerStatus::Failed,
            },
            message: tracker.message.clone(),
            seeders: tracker.seeders.clone(),
            leechers: tracker.leechers.clone(),
            peers: tracker.peers.clone(),
            next_announce: tracker.next_announce.clone(),
        }).collect();
        sync_model(&self.0.get_trackers(), trackers, |model| self.0.set_trackers(model));
        self.0.set_torrent_private(private);
    }

    fn torrent_options(&self) -> OptionsDraft {
        self.0.invoke_torrent_options().into()
    }

    fn show_torrent_options(&self, draft: OptionsDraft) {
        self.0.invoke_show_torrent_options(draft.into());
    }

    fn set_torrent_options_error(&self, error: Option<InputError>) {
        match error {
            Some(error) => self.0.invoke_show_torrent_options_error(input_error(error)),
            None => self.0.set_torrent_options_error(SharedString::default()),
        }
    }

    fn set_file_sort(&self, column: &str, ascending: bool) {
        self.0.set_file_sort_column(column.into());
        self.0.set_file_sort_ascending(ascending);
    }

    fn show_trackers_input(&self, text: &str) {
        self.0.invoke_show_trackers_input(text.into());
    }

    #[cfg(any(test, feature = "testing"))]
    fn request_close(&self) {
        self.0.window().dispatch_event(slint::platform::WindowEvent::CloseRequested);
    }

    #[cfg(any(test, feature = "testing"))]
    fn query(&self) -> ElementQuery {
        ElementQuery::from_root(&self.0)
    }

    #[cfg(any(test, feature = "testing"))]
    fn cell_texts(&self) -> Vec<Vec<String>> {
        self.0
            .get_rows()
            .iter()
            .map(|row| row.cells.iter().map(|cell| cell.text.into()).collect())
            .collect()
    }

    #[cfg(any(test, feature = "testing"))]
    fn selected_rows(&self) -> Vec<String> {
        self.0
            .get_rows()
            .iter()
            .filter(|row| row.selected)
            .map(|row| row.label.into())
            .collect()
    }

    #[cfg(any(test, feature = "testing"))]
    fn color_scheme(&self) -> ColorScheme {
        preferences::scheme(self.0.get_palette_scheme())
    }

    #[cfg(test)]
    fn preferences_restart(&self) -> bool {
        self.0.get_preferences_restart()
    }

    #[cfg(test)]
    fn invoke_row_clicked(&self, index: i32, control: bool, shift: bool) {
        self.0.invoke_row_clicked(index, control, shift);
    }

    #[cfg(test)]
    fn theme_colors(&self) -> super::ThemeColors {
        let theme = self.0.global::<generated::Theme>();
        super::ThemeColors {
            accent_background: theme.get_accent_background().color(),
            accent_foreground: theme.get_accent_foreground().color(),
            selection_background: theme.get_selection_background().color(),
            selection_foreground: theme.get_selection_foreground().color(),
            control_background: theme.get_control_background().color(),
            control_hover: theme.get_control_hover().color(),
            control_pressed: theme.get_control_pressed().color(),
            field_background: theme.get_field_background().color(),
        }
    }
}

impl Binding {
    fn bind_columns(&self, window: &Weak<Window>) {
        let target = Weak::clone(window);
        self.0.on_column_dropped(move |id, x| {
            if let Some(window) = target.upgrade() {
                window.drop_column(id.as_str(), x);
            }
        });
        let target = Weak::clone(window);
        self.0.on_column_resized(move |id, width, finished| {
            if let Some(window) = target.upgrade() {
                window.resize_column(id.as_str(), width, finished);
            }
        });
        let target = Weak::clone(window);
        self.0.on_column_toggled(move |id| {
            if let Some(window) = target.upgrade() {
                window.toggle_column(id.as_str());
            }
        });
        let target = Weak::clone(window);
        self.0.on_columns_reset(move || {
            if let Some(window) = target.upgrade() {
                window.reset_columns();
            }
        });
    }

    fn bind_entry_dialog(&self, window: &Weak<Window>) {
        self.0
            .on_magnet_prefill(|text| prefill_links(text.as_str()).into());
        let target = Weak::clone(window);
        self.0.on_add_magnets(move |text| {
            target.upgrade().map_or_else(Default::default, |window| {
                window.submit_magnets(text.as_str()).into()
            })
        });
        let weak = Weak::clone(window);
        self.0.on_capture_peer_target(move || {
            weak.upgrade().is_some_and(|window| window.capture_peer_target())
        });
        let weak = Weak::clone(window);
        self.0.on_add_peers(move |text| {
            weak.upgrade().map_or(0, |window| window.submit_peers(text.as_str()))
        });
    }

    fn bind_files(&self, window: &Weak<Window>) {
        let target = Weak::clone(window);
        self.0.on_file_toggled(move |index, wanted| {
            if let Some(window) = target.upgrade() {
                window.file_toggled(index, wanted);
            }
        });
        let target = Weak::clone(window);
        self.0.on_files_select_all(move || {
            if let Some(window) = target.upgrade() {
                window.files_select_all();
            }
        });
        let target = Weak::clone(window);
        self.0.on_file_priority_cycle(move |index| {
            if let Some(window) = target.upgrade() {
                window.file_priority_cycle(index);
            }
        });
        let target = Weak::clone(window);
        self.0.on_file_row_clicked(move |index, control, shift| {
            if let Some(window) = target.upgrade() {
                window.file_row_clicked(index, ClickMode::from_modifiers(control, shift));
            }
        });
        let target = Weak::clone(window);
        self.0.on_file_sort_clicked(move |column| {
            if let Some(window) = target.upgrade() {
                window.file_sort_clicked(column.as_str());
            }
        });
        let target = Weak::clone(window);
        self.0.on_files_wanted_requested(move |wanted| {
            if let Some(window) = target.upgrade() {
                window.files_wanted_requested(wanted);
            }
        });
        let target = Weak::clone(window);
        self.0.on_files_priority_requested(move |priority| {
            if let Some(window) = target.upgrade() {
                window.files_priority_requested(priority);
            }
        });
        let target = Weak::clone(window);
        self.0.on_files_priority_delta_requested(move |delta| {
            if let Some(window) = target.upgrade() {
                window.files_priority_delta_requested(delta);
            }
        });
        let target = Weak::clone(window);
        self.0.on_files_auto_decreasing_requested(move || {
            if let Some(window) = target.upgrade() {
                window.files_auto_decreasing_requested();
            }
        });
    }

    fn bind_details(&self, window: &Weak<Window>) {
        let target = Weak::clone(window);
        self.0.on_toggle_details(move || {
            if let Some(window) = target.upgrade() {
                window.toggle_details();
            }
        });
        let target = Weak::clone(window);
        self.0.on_apply_torrent_options(move |draft| {
            if let Some(window) = target.upgrade() {
                window.apply_torrent_options(&draft.into());
            }
        });
        self.bind_files(window);
        let target = Weak::clone(window);
        self.0.on_apply_trackers(move |text| {
            target.upgrade().map_or_else(Default::default, |window| {
                window.apply_trackers(text.as_str()).into()
            })
        });
        let target = Weak::clone(window);
        self.0.on_open_folder_requested(move || {
            if let Some(window) = target.upgrade() {
                window.open_folder_requested();
            }
        });
        let target = Weak::clone(window);
        self.0.on_move_data_requested(move || {
            if let Some(window) = target.upgrade() {
                window.move_data_requested();
            }
        });
        let target = Weak::clone(window);
        self.0.on_reannounce_requested(move |url| {
            if let Some(window) = target.upgrade() {
                window.reannounce_requested(url.as_str());
            }
        });
        let target = Weak::clone(window);
        self.0.on_copy_info_hash_requested(move || {
            if let Some(window) = target.upgrade() {
                window.copy_info_hash_requested();
            }
        });
        let target = Weak::clone(window);
        self.0.on_copy_magnet_requested(move || {
            if let Some(window) = target.upgrade() {
                window.copy_magnet_requested();
            }
        });
        let target = Weak::clone(window);
        self.0.on_toggle_sidebar(move || {
            if let Some(window) = target.upgrade() {
                window.toggle_sidebar();
            }
        });
        let target = Weak::clone(window);
        self.0.on_filter_state_selected(move |index| {
            if let Some(window) = target.upgrade() {
                window.set_filter_state(index);
            }
        });
        let target = Weak::clone(window);
        self.0.on_filter_query_changed(move |text| {
            if let Some(window) = target.upgrade() {
                window.set_filter_query(text.as_str());
            }
        });
    }
}

fn columns_total(columns: &ModelRc<generated::ColumnSpec>) -> f32 {
    columns.iter().map(|column| column.width).sum()
}

impl From<TorrentOptionsDraft> for OptionsDraft {
    fn from(draft: TorrentOptionsDraft) -> Self {
        Self {
            download_limit: draft.download_limit.into(),
            upload_limit: draft.upload_limit.into(),
            ratio_goal: draft.ratio_goal,
            ratio: draft.ratio.into(),
            minutes_goal: draft.minutes_goal,
            minutes: draft.minutes.into(),
            dht: draft.dht,
        }
    }
}

impl From<OptionsDraft> for TorrentOptionsDraft {
    fn from(draft: OptionsDraft) -> Self {
        Self {
            download_limit: draft.download_limit.into(),
            upload_limit: draft.upload_limit.into(),
            ratio_goal: draft.ratio_goal,
            ratio: draft.ratio.into(),
            minutes_goal: draft.minutes_goal,
            minutes: draft.minutes.into(),
            dht: draft.dht,
        }
    }
}

impl From<PreferencesDraft> for Draft {
    fn from(draft: PreferencesDraft) -> Self {
        Self {
            folder: draft.folder.into(),
            port: draft.port.into(),
            dht: draft.dht,
            lsd: draft.lsd,
            scheme: draft.scheme,
            style: draft.style,
            accent: draft.accent,
            density: draft.density,
            font_size: draft.font_size.into(),
            alternating_rows: draft.alternating_rows,
            log_level: draft.log_level,
            create_subfolder: draft.create_subfolder,
            start_paused: draft.start_paused,
            download_first: draft.download_first.into(),
            port_forwarding: draft.port_forwarding,
            download_limit: draft.download_limit.into(),
            upload_limit: draft.upload_limit.into(),
            queue_enabled: draft.queue_enabled,
            max_downloads: draft.max_downloads.into(),
            max_seeds: draft.max_seeds.into(),
            max_active: draft.max_active.into(),
            ratio_enabled: draft.ratio_enabled,
            ratio: draft.ratio.into(),
            minutes_enabled: draft.minutes_enabled,
            minutes: draft.minutes.into(),
            notify_on_finish: draft.notify_on_finish,
            confirm_remove: draft.confirm_remove,
            close_to_tray: draft.close_to_tray,
            start_minimized: draft.start_minimized,
        }
    }
}

impl From<Draft> for PreferencesDraft {
    fn from(draft: Draft) -> Self {
        Self {
            folder: draft.folder.into(),
            port: draft.port.into(),
            dht: draft.dht,
            lsd: draft.lsd,
            scheme: draft.scheme,
            style: draft.style,
            accent: draft.accent,
            density: draft.density,
            font_size: draft.font_size.into(),
            alternating_rows: draft.alternating_rows,
            log_level: draft.log_level,
            create_subfolder: draft.create_subfolder,
            start_paused: draft.start_paused,
            download_first: draft.download_first.into(),
            port_forwarding: draft.port_forwarding,
            download_limit: draft.download_limit.into(),
            upload_limit: draft.upload_limit.into(),
            queue_enabled: draft.queue_enabled,
            max_downloads: draft.max_downloads.into(),
            max_seeds: draft.max_seeds.into(),
            max_active: draft.max_active.into(),
            ratio_enabled: draft.ratio_enabled,
            ratio: draft.ratio.into(),
            minutes_enabled: draft.minutes_enabled,
            minutes: draft.minutes.into(),
            notify_on_finish: draft.notify_on_finish,
            confirm_remove: draft.confirm_remove,
            close_to_tray: draft.close_to_tray,
            start_minimized: draft.start_minimized,
        }
    }
}
