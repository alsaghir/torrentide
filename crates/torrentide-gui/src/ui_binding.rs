use std::rc::{Rc, Weak};

#[cfg(any(test, feature = "testing"))]
use i_slint_backend_testing::ElementQuery;
use slint::Model as _;
use slint::{ComponentHandle, ModelExt as _, ModelRc, PlatformError, VecModel};
use torrentide_core::{ColorScheme, RemoveMode, SortDirection, prefill_links};

use super::{ColumnChoice, ColumnSpec, Row, Ui};
use crate::columns::{Align, CellKind, Sort};
use crate::preferences::{self, Dialog, Draft, InputError};
use crate::selection::{ClickMode, Navigation};
use crate::{Action, Failure, Preferences, Window};
use generated::{
    Cell, CellAlign, FailureKind, MainWindow, PreferencesDraft, PreferencesError, TableMove, ToolbarAction,
    TorrentRow,
};

pub(super) fn create() -> Result<Rc<dyn Ui>, PlatformError> {
    Ok(Rc::new(Binding(MainWindow::new()?)))
}

struct Binding(MainWindow);

impl Ui for Binding {
    fn window(&self) -> &slint::Window {
        self.0.window()
    }

    fn show(&self) -> Result<(), PlatformError> {
        self.0.show()
    }

    fn hide(&self) -> Result<(), PlatformError> {
        self.0.hide()
    }

    fn bind(&self, window: &Weak<Window>, rows: &Rc<VecModel<Row>>) {
        self.0
            .set_rows(ModelRc::new(Rc::clone(rows).map(|row| TorrentRow {
                // The mapping forwards cell notifications without resetting the enclosing row.
                cells: ModelRc::new(row.cells.map(|cell| Cell {
                    text: cell.text,
                    fraction: cell.fraction,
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
        self.0
            .on_magnet_prefill(|text| prefill_links(text.as_str()).into());
        let target = Weak::clone(window);
        self.0.on_add_magnets(move |text| {
            target.upgrade().map_or_else(Default::default, |window| {
                window.submit_magnets(text.as_str()).into()
            })
        });
        let target = Weak::clone(window);
        self.0.on_action_clicked(move |action| {
            if let Some(window) = target.upgrade() {
                window.action_clicked(match action {
                    ToolbarAction::Pause => Action::Pause,
                    ToolbarAction::Resume => Action::Resume,
                    ToolbarAction::RemoveKeepingFiles => Action::Remove(RemoveMode::KeepFiles),
                    ToolbarAction::RemoveDeletingFiles => Action::Remove(RemoveMode::DeleteFiles),
                });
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
        self.0.set_column_choices(ModelRc::new(VecModel::from(choices)));
    }

    fn set_column_width(&self, index: usize, width: f32) {
        let columns = self.0.get_columns();
        if let Some(mut column) = columns.row_data(index) {
            column.width = width;
            columns.set_row_data(index, column);
        }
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
                Failure::Pause => FailureKind::Pause,
                Failure::Resume => FailureKind::Resume,
                Failure::Remove => FailureKind::Remove,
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
        let kind = match error {
            InputError::Folder => PreferencesError::Folder,
            InputError::Port => PreferencesError::Port,
            InputError::Save => PreferencesError::Save,
            InputError::FolderEncoding => PreferencesError::FolderEncoding,
            InputError::Browse => PreferencesError::Browse,
        };
        self.0.invoke_show_preferences_error(kind, detail.into());
    }

    fn set_preferences_browsing(&self, browsing: bool) {
        self.0.set_preferences_browsing(browsing);
    }

    fn set_preferences_folder(&self, folder: &str) {
        self.0.invoke_set_preferences_folder(folder.into());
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
            log_level: draft.log_level,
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
            log_level: draft.log_level,
        }
    }
}
