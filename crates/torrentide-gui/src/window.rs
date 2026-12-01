//! Adapts the column registry and torrent snapshots to the Slint table.

use std::cell::{Cell as ValueCell, RefCell};
use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::rc::{Rc, Weak as RcWeak};

#[cfg(any(test, feature = "testing"))]
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
#[cfg(any(test, feature = "testing"))]
use slint::platform::PointerEventButton;
use slint::{ComponentHandle, EventLoopError, Model, ModelRc, PlatformError, VecModel, Weak};
#[cfg(any(test, feature = "testing"))]
use tokio::sync::oneshot;
use tokio::sync::watch;
use torrentide_core::{RemoveMode, SortDirection, TableSort, Torrent, TorrentId};

use crate::Action;
use crate::columns::{self, Align, CellKind, CellValue, Column, Sort, TableLayout};
use crate::fluent::{self, Cell, ColumnSpec, MainWindow, ToolbarAction, TorrentRow};
use crate::selection::{ClickMode, Selection};

/// The window system could not be started or failed while running.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The window could not be created, shown, or run.
    #[error("the window system failed")]
    Platform(#[from] PlatformError),
    /// The snapshot task could not be scheduled on the window's event loop.
    #[error("cannot follow torrent snapshots")]
    Follow(#[from] EventLoopError),
}

/// The request to close the window could not be queued.
#[derive(Debug, thiserror::Error)]
#[error("cannot reach the window's event loop")]
pub struct CloseError(#[from] EventLoopError);

/// A handle that can request the window to close from any thread.
#[derive(Clone)]
pub struct Closer(Weak<MainWindow>);

impl fmt::Debug for Closer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Closer").finish_non_exhaustive()
    }
}

impl Closer {
    /// Requests that the window close, doing nothing if it has been dropped.
    ///
    /// # Errors
    ///
    /// Returns [`CloseError`] if the event loop cannot accept the request.
    pub fn close(&self) -> Result<(), CloseError> {
        self.0.upgrade_in_event_loop(|component| {
            // Slint releases the window's keepalive even on a hide error, and run retries the hide.
            let _ = component.hide();
        })?;
        Ok(())
    }
}

/// Installs the headless backend with a real-time event loop for integration tests.
///
/// # Panics
///
/// Panics if the backend has already been initialized in this process.
#[cfg(any(test, feature = "testing"))]
pub fn init_testing() {
    i_slint_backend_testing::init_integration_test_with_system_time();
}

/// A request to drive the test window failed.
#[cfg(any(test, feature = "testing"))]
#[derive(Debug, thiserror::Error)]
pub enum DriveError {
    /// No element of the requested kind has the requested accessible label.
    #[error("no element with accessible label {0:?}")]
    NotFound(String),
    /// The matching element is disabled.
    #[error("element with accessible label {0:?} is disabled")]
    Disabled(String),
    /// The window or its event loop can no longer answer requests.
    #[error("the window's event loop is unavailable")]
    Unavailable,
}

/// A handle for interacting with a test window from any thread.
///
/// Requests queued after the event loop has stopped may never be answered, so await them
/// under a deadline.
#[cfg(any(test, feature = "testing"))]
#[derive(Clone)]
pub struct Driver(Weak<MainWindow>);

#[cfg(any(test, feature = "testing"))]
impl fmt::Debug for Driver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Driver").finish_non_exhaustive()
    }
}

#[cfg(any(test, feature = "testing"))]
impl Driver {
    /// Clicks the button labelled `label`.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::NotFound`] if no button matches, [`DriveError::Disabled`] if the
    /// button is disabled, or [`DriveError::Unavailable`] if the window or its event loop is gone.
    pub async fn click(&self, label: &str) -> Result<(), DriveError> {
        self.activate(AccessibleRole::Button, label).await
    }

    /// Selects only the scrolled-into-view table row labelled `label`, as a plain click does.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::NotFound`] if no shown row matches or [`DriveError::Unavailable`]
    /// if the window or its event loop is gone.
    pub async fn select_row(&self, label: &str) -> Result<(), DriveError> {
        self.activate(AccessibleRole::ListItem, label).await
    }

    /// Opens the context menu for the scrolled-into-view row labelled `label`.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::NotFound`] if no shown row matches or [`DriveError::Unavailable`]
    /// if the window or its event loop is gone.
    pub async fn open_row_menu(&self, label: &str) -> Result<(), DriveError> {
        let label = label.to_owned();
        self.on_ui(move |component| {
            let Some(element) = find_labelled(component, AccessibleRole::ListItem, &label) else {
                return Err(DriveError::NotFound(label));
            };
            element.mock_single_click(PointerEventButton::Right);
            Ok(())
        })
        .await?
    }

    /// Clicks the item with `title` in the open context menu.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::NotFound`] if no open menu has that item, [`DriveError::Disabled`]
    /// if the item is disabled, or [`DriveError::Unavailable`] if the window or its event loop
    /// is gone.
    pub async fn click_menu_item(&self, title: &str) -> Result<(), DriveError> {
        let title = title.to_owned();
        self.on_ui(move |component| {
            let find_item = || {
                ElementQuery::from_root(component)
                    .match_id("MenuItemBase::label")
                    .match_accessible_label(title.as_str())
                    .find_first()
            };
            let Some(element) = find_item() else {
                return Err(DriveError::NotFound(title));
            };
            element.mock_single_click(PointerEventButton::Left);
            // Only activation dismisses the menu; a disabled item ignores the click.
            if find_item().is_some() {
                return Err(DriveError::Disabled(title));
            }
            Ok(())
        })
        .await?
    }

    /// Reads the labels of the selected rows in display order.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::Unavailable`] if the window or its event loop is gone.
    pub async fn selected_rows(&self) -> Result<Vec<String>, DriveError> {
        self.on_ui(selected_rows).await
    }

    async fn activate(&self, role: AccessibleRole, label: &str) -> Result<(), DriveError> {
        let label = label.to_owned();
        self.on_ui(move |component| {
            let Some(element) = find_labelled(component, role, &label) else {
                return Err(DriveError::NotFound(label));
            };
            if element.accessible_enabled() == Some(false) {
                return Err(DriveError::Disabled(label));
            }
            element.invoke_accessible_default_action();
            Ok(())
        })
        .await?
    }

    /// Reads the displayed cell texts in row and visible column order.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::Unavailable`] if the window or its event loop is gone.
    pub async fn cell_texts(&self) -> Result<Vec<Vec<String>>, DriveError> {
        self.on_ui(cell_texts).await
    }

    async fn on_ui<T: Send + 'static>(
        &self,
        request: impl FnOnce(&MainWindow) -> T + Send + 'static,
    ) -> Result<T, DriveError> {
        let (reply, result) = oneshot::channel();
        self.0
            .upgrade_in_event_loop(move |component| {
                // The caller may have stopped waiting, and then nobody needs the answer.
                let _ = reply.send(request(&component));
            })
            .map_err(|_event_loop| DriveError::Unavailable)?;
        // A dropped window drops the queued request together with its reply sender.
        result.await.map_err(|_closed| DriveError::Unavailable)
    }
}

#[cfg(any(test, feature = "testing"))]
fn find_labelled(
    component: &MainWindow,
    role: AccessibleRole,
    label: &str,
) -> Option<ElementHandle> {
    // Matching the role skips cell texts, which can carry the same label as their row.
    ElementQuery::from_root(component)
        .match_accessible_role(role)
        .match_accessible_label(label)
        .find_first()
}

/// Displays torrent snapshots in a single-threaded Slint window.
pub struct Window {
    component: MainWindow,
    columns: Vec<Column>,
    sort: ValueCell<Sort>,
    sort_changed: RefCell<Option<Box<SortChanged>>>,
    add: RefCell<Option<Rc<AddCallback>>>,
    action: RefCell<Option<Rc<ActionCallback>>>,
    rows: Rc<VecModel<TorrentRow>>,
    shown: RefCell<Vec<ShownRow>>,
    selection: RefCell<Selection>,
    snapshots: RefCell<Option<watch::Receiver<Vec<Torrent>>>>,
}

type SortChanged = dyn Fn(TableSort);
type AddCallback = dyn Fn();
type ActionCallback = dyn Fn(Action, Vec<TorrentId>);

/// The torrent a row last displayed, so an unchanged torrent skips formatting entirely.
struct ShownRow {
    torrent: Torrent,
    cells: Rc<VecModel<Cell>>,
}

impl fmt::Debug for Window {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Window")
            .field("columns", &self.columns)
            .field("row_count", &self.rows.row_count())
            .finish_non_exhaustive()
    }
}

impl Window {
    /// Creates an empty window with the registry's default columns and an optional saved sort.
    ///
    /// # Errors
    ///
    /// Returns [`RunError`] if the window system cannot create the window.
    pub fn new(columns: Vec<Column>, saved_sort: Option<&TableSort>) -> Result<Rc<Self>, RunError> {
        let component = MainWindow::new()?;
        let layout = TableLayout::with_saved_sort(&columns, saved_sort);
        let (specs, columns) = visible_columns(columns, &layout);
        component.set_columns(ModelRc::from(Rc::new(VecModel::from(specs))));
        let rows = Rc::new(VecModel::default());
        component.set_rows(ModelRc::from(Rc::clone(&rows)));
        let window = Rc::new_cyclic(|window: &RcWeak<Self>| {
            let sort_window = RcWeak::clone(window);
            component.on_sort_clicked(move |id| {
                if let Some(window) = sort_window.upgrade() {
                    window.sort_clicked(id.as_str());
                }
            });
            let row_window = RcWeak::clone(window);
            component.on_row_clicked(move |index, control, shift| {
                if let Some(window) = row_window.upgrade() {
                    window.row_clicked(index, ClickMode::from_modifiers(control, shift));
                }
            });
            let menu_window = RcWeak::clone(window);
            component.on_row_menu_requested(move |index| {
                if let Some(window) = menu_window.upgrade() {
                    window.row_menu_requested(index);
                }
            });
            let add_window = RcWeak::clone(window);
            component.on_add_clicked(move || {
                if let Some(window) = add_window.upgrade() {
                    window.add_clicked();
                }
            });
            let action_window = RcWeak::clone(window);
            component.on_action_clicked(move |action| {
                if let Some(window) = action_window.upgrade() {
                    window.action_clicked(match action {
                        ToolbarAction::Pause => Action::Pause,
                        ToolbarAction::Resume => Action::Resume,
                        ToolbarAction::RemoveKeepingFiles => Action::Remove(RemoveMode::KeepFiles),
                        ToolbarAction::RemoveDeletingFiles => {
                            Action::Remove(RemoveMode::DeleteFiles)
                        }
                    });
                }
            });
            Self {
                component,
                columns,
                sort: ValueCell::new(layout.sort),
                sort_changed: RefCell::default(),
                add: RefCell::default(),
                action: RefCell::default(),
                rows,
                shown: RefCell::default(),
                selection: RefCell::default(),
                snapshots: RefCell::default(),
            }
        });
        window.update_sort_header();
        Ok(window)
    }

    /// Replaces the callback for user-initiated sort changes without reporting the current sort.
    pub fn on_sort_changed(&self, callback: impl Fn(TableSort) + 'static) {
        self.sort_changed.replace(Some(Box::new(callback)));
    }

    /// Replaces the callback for the toolbar's Add button, which does not require a selection.
    pub fn on_add(&self, callback: impl Fn() + 'static) {
        self.add.replace(Some(Rc::new(callback)));
    }

    fn add_clicked(&self) {
        // The callback can re-enter the window, including replacing itself.
        let callback = self.add.borrow().clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    /// Replaces the callback for toolbar actions on eligible selected torrents in display order.
    pub fn on_action(&self, callback: impl Fn(Action, Vec<TorrentId>) + 'static) {
        self.action.replace(Some(Rc::new(callback)));
    }

    fn action_clicked(&self, action: Action) {
        let ids: Vec<_> = {
            let shown = self.shown.borrow();
            let selection = self.selection.borrow();
            shown
                .iter()
                .map(|row| &row.torrent.status)
                .filter(|status| selection.contains(status.id) && action.applies_to(&status.state))
                .map(|status| status.id)
                .collect()
        };
        if !ids.is_empty() {
            // The callback can re-enter the window, including replacing itself.
            let callback = self.action.borrow().clone();
            if let Some(callback) = callback {
                callback(action, ids);
            }
        }
    }

    fn sort_clicked(&self, id: &str) {
        let Some(column) = self.columns.iter().find(|column| column.id.as_str() == id) else {
            return;
        };
        let current = self.sort.get();
        let direction =
            if column.id == current.column && current.direction == SortDirection::Ascending {
                SortDirection::Descending
            } else {
                SortDirection::Ascending
            };
        let sort = Sort {
            column: column.id,
            direction,
        };
        self.sort.set(sort);
        self.update_sort_header();

        let torrents: Vec<_> = self
            .shown
            .borrow()
            .iter()
            .map(|row| row.torrent.clone())
            .collect();
        self.show_torrents(&torrents);
        if let Some(callback) = self.sort_changed.borrow().as_ref() {
            callback(sort.into());
        }
    }

    fn update_sort_header(&self) {
        let sort = self.sort.get();
        self.component.set_sort_column(sort.column.as_str().into());
        self.component
            .set_sort_ascending(sort.direction == SortDirection::Ascending);
    }

    fn row_clicked(&self, index: i32, mode: ClickMode) {
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        let shown = self.shown.borrow();
        let mut selection = self.selection.borrow_mut();
        selection.click(&shown_ids(&shown), index, mode);
        self.sync_rows(&shown, &selection);
    }

    fn row_menu_requested(&self, index: i32) {
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        let shown = self.shown.borrow();
        let Some(row) = shown.get(index) else {
            return;
        };
        let mut selection = self.selection.borrow_mut();
        if !selection.contains(row.torrent.status.id) {
            selection.click(&shown_ids(&shown), index, ClickMode::Replace);
            self.sync_rows(&shown, &selection);
        }
    }

    /// Syncs row labels, selection flags, and toolbar availability with the shown torrents.
    fn sync_rows(&self, shown: &[ShownRow], selection: &Selection) {
        let mut can_pause = false;
        let mut can_resume = false;
        let mut selected_count = 0usize;
        for (index, row) in shown.iter().enumerate() {
            let label = columns::torrent_label(&row.torrent);
            let selected = selection.contains(row.torrent.status.id);
            if selected {
                selected_count += 1;
                can_pause |= Action::Pause.applies_to(&row.torrent.status.state);
                can_resume |= Action::Resume.applies_to(&row.torrent.status.state);
            }
            match self.rows.row_data(index) {
                Some(data) if data.label.as_str() == label && data.selected == selected => {}
                Some(mut data) => {
                    data.label = label.as_ref().into();
                    data.selected = selected;
                    self.rows.set_row_data(index, data);
                }
                None => self.rows.push(TorrentRow {
                    cells: ModelRc::from(Rc::clone(&row.cells)),
                    label: label.as_ref().into(),
                    selected,
                }),
            }
        }
        self.component.set_can_pause(can_pause);
        self.component.set_can_resume(can_resume);
        self.component
            .set_selected_count(i32::try_from(selected_count).unwrap_or(i32::MAX));
    }

    /// Returns a handle for closing this window from another thread.
    #[must_use]
    pub fn closer(&self) -> Closer {
        Closer(self.component.as_weak())
    }

    /// Returns a handle for driving this window from another thread.
    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub fn driver(&self) -> Driver {
        Driver(self.component.as_weak())
    }

    /// Returns the displayed cell texts in row and visible column order.
    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub fn cell_texts(&self) -> Vec<Vec<String>> {
        cell_texts(&self.component)
    }

    /// Displays torrents in the current sort order, updating only cells whose display changes.
    ///
    /// Keeps snapshot order for equal keys or if the sort column is not visible.
    /// Preserves selection for torrents still present.
    pub fn show_torrents(&self, torrents: &[Torrent]) {
        let mut shown = self.shown.borrow_mut();
        while shown.len() > torrents.len() {
            self.rows.remove(shown.len() - 1);
            shown.pop();
        }

        let mut text = String::new();
        for (position, torrent) in self.sorted(torrents).into_iter().enumerate() {
            if let Some(row) = shown.get_mut(position) {
                if row.torrent == *torrent {
                    continue;
                }
                for (index, column) in self.columns.iter().enumerate() {
                    let fraction = format_cell(&(column.value)(torrent), &mut text);
                    if row.cells.row_data(index).is_some_and(|cell| {
                        cell.text.as_str() != text || cell.fraction.to_bits() != fraction.to_bits()
                    }) {
                        row.cells.set_row_data(index, make_cell(&text, fraction));
                    }
                }
                row.torrent.clone_from(torrent);
                continue;
            }

            let values: Vec<_> = self
                .columns
                .iter()
                .map(|column| {
                    let fraction = format_cell(&(column.value)(torrent), &mut text);
                    make_cell(&text, fraction)
                })
                .collect();
            shown.push(ShownRow {
                torrent: torrent.clone(),
                cells: Rc::new(VecModel::from(values)),
            });
        }

        let mut selection = self.selection.borrow_mut();
        selection.retain(&shown_ids(&shown));
        self.sync_rows(&shown, &selection);
    }

    fn sorted<'a>(&self, torrents: &'a [Torrent]) -> Vec<&'a Torrent> {
        let sort = self.sort.get();
        let Some(column) = self.columns.iter().find(|column| column.id == sort.column) else {
            return torrents.iter().collect();
        };
        // One key per torrent: extractors may allocate, so they stay out of the comparator.
        let mut keyed: Vec<_> = torrents
            .iter()
            .map(|torrent| ((column.value)(torrent), torrent))
            .collect();
        keyed.sort_by(|(left, _), (right, _)| {
            let ordering = left.compare(right);
            match sort.direction {
                SortDirection::Ascending => ordering,
                SortDirection::Descending => ordering.reverse(),
            }
        });
        keyed.into_iter().map(|(_, torrent)| torrent).collect()
    }

    /// Displays the current snapshot and follows updates on the window's event loop.
    ///
    /// Call on the window thread. Updates stop when the channel closes or the window is dropped.
    ///
    /// # Errors
    ///
    /// Returns [`RunError`] if the update task cannot be scheduled.
    pub fn follow(
        self: &Rc<Self>,
        mut snapshots: watch::Receiver<Vec<Torrent>>,
    ) -> Result<(), RunError> {
        // Release the channel's read lock before touching Slint so publishers aren't blocked.
        let snapshot = snapshots.borrow_and_update().clone();
        self.show_torrents(&snapshot);
        let latest = snapshots.clone();
        let window = Rc::downgrade(self);
        slint::spawn_local(async move {
            while snapshots.changed().await.is_ok() {
                let Some(window) = window.upgrade() else {
                    break;
                };
                let snapshot = snapshots.borrow_and_update().clone();
                window.show_torrents(&snapshot);
            }
        })?;
        self.snapshots.replace(Some(latest));
        Ok(())
    }

    /// Shows the window and runs its event loop.
    ///
    /// # Errors
    ///
    /// Returns [`RunError`] if showing the window or running its event loop fails.
    pub fn run(&self) -> Result<(), RunError> {
        self.component.run()?;
        // A watch receiver on another thread can request close before the follow task runs.
        if let Some(snapshots) = self.snapshots.borrow().as_ref() {
            let snapshot = snapshots.borrow().clone();
            self.show_torrents(&snapshot);
        }
        Ok(())
    }
}

fn shown_ids(shown: &[ShownRow]) -> Vec<TorrentId> {
    shown.iter().map(|row| row.torrent.status.id).collect()
}

#[cfg(any(test, feature = "testing"))]
fn cell_texts(component: &MainWindow) -> Vec<Vec<String>> {
    component
        .get_rows()
        .iter()
        .map(|row| row.cells.iter().map(|cell| cell.text.to_string()).collect())
        .collect()
}

#[cfg(any(test, feature = "testing"))]
fn selected_rows(component: &MainWindow) -> Vec<String> {
    component
        .get_rows()
        .iter()
        .filter(|row| row.selected)
        .map(|row| row.label.into())
        .collect()
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Slint widths use f32 and logical column widths are small"
)]
fn visible_columns(registry: Vec<Column>, layout: &TableLayout) -> (Vec<ColumnSpec>, Vec<Column>) {
    let registry: HashMap<_, _> = registry
        .into_iter()
        .map(|column| (column.id, column))
        .collect();
    layout
        .columns
        .iter()
        .filter(|entry| entry.visible)
        .filter_map(|entry| {
            let column = *registry.get(&entry.id)?;
            let spec = ColumnSpec {
                id: column.id.as_str().into(),
                width: entry.width as f32,
                align: match column.align {
                    Align::Start => fluent::CellAlign::Start,
                    Align::End => fluent::CellAlign::End,
                },
                kind: match column.kind {
                    CellKind::Text => fluent::CellKind::Text,
                    CellKind::Progress => fluent::CellKind::Progress,
                },
            };
            Some((spec, column))
        })
        .unzip()
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "The progress bar only needs Slint's f32 display precision"
)]
fn format_cell(value: &CellValue, text: &mut String) -> f32 {
    text.clear();
    write!(text, "{value}").expect("formatting a cell into a String cannot fail");
    match value {
        CellValue::Progress(fraction) => fraction.clamp(0.0, 1.0) as f32,
        _ => 0.0,
    }
}

fn make_cell(text: &str, fraction: f32) -> Cell {
    Cell {
        text: text.into(),
        fraction,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use slint::SharedString;
    use torrentide_core::{TorrentState, TorrentStatus};

    use super::*;
    use crate::columns::{ColumnId, ColumnLayout};

    fn window(columns: Vec<Column>) -> Rc<Window> {
        window_with_sort(columns, None)
    }

    fn window_with_sort(columns: Vec<Column>, saved: Option<&TableSort>) -> Rc<Window> {
        i_slint_backend_testing::init_no_event_loop();
        Window::new(columns, saved).expect("create the window with the testing backend")
    }

    fn show(window: &Window) {
        window
            .component
            .show()
            .expect("lay out the window before querying it");
    }

    fn header(window: &Window, label: &str) -> ElementHandle {
        ElementHandle::find_by_accessible_label(&window.component, label)
            .next()
            .expect("column header has the requested accessible label")
    }

    fn sort_state(header: &ElementHandle) -> SharedString {
        header
            .accessible_description()
            .expect("column header is still in the window")
    }

    fn headers(window: &Window) -> Vec<SharedString> {
        show(window);
        let mut headers = ElementQuery::from_root(&window.component)
            .match_accessible_role(AccessibleRole::Button)
            .match_inherits("HeaderCell")
            .find_all();
        headers.sort_by(|left, right| {
            left.absolute_position()
                .x
                .total_cmp(&right.absolute_position().x)
        });
        headers
            .iter()
            .map(|header| {
                header
                    .accessible_label()
                    .expect("column header has a label")
            })
            .collect()
    }

    fn torrent(name: &str) -> Torrent {
        Torrent {
            status: TorrentStatus {
                id: TorrentId::from_info_hash([0xab; 20]),
                name: Some(name.into()),
                state: TorrentState::Running,
                size: 2048,
                done: 1024,
                download_rate: 4096,
                upload_rate: 256,
                session_uploaded: 1024,
            },
            uploaded: 2560,
        }
    }

    fn displayed_row(window: &Window, index: usize) -> TorrentRow {
        window
            .component
            .get_rows()
            .row_data(index)
            .expect("the row is present in the window model")
    }

    fn names(window: &Window) -> Vec<String> {
        window
            .cell_texts()
            .into_iter()
            .map(|mut row| row.remove(0))
            .collect()
    }

    fn varied_sizes() -> [Torrent; 3] {
        let mut largest = torrent("Alpha");
        largest.status.size = 10 * 1024;
        largest.status.id = TorrentId::from_info_hash([1; 20]);
        let mut smallest = torrent("Bravo");
        smallest.status.size = 1024;
        smallest.status.id = TorrentId::from_info_hash([2; 20]);
        [torrent("Charlie"), largest, smallest]
    }

    fn selected_labels(window: &Window) -> Vec<String> {
        selected_rows(&window.component)
    }

    fn find_button(window: &Window, label: &str) -> Option<ElementHandle> {
        find_labelled(&window.component, AccessibleRole::Button, label)
    }

    fn button(window: &Window, label: &str) -> ElementHandle {
        find_button(window, label).expect("button has the requested accessible label")
    }

    #[test]
    fn toolbar_is_disabled_without_selection() {
        let window = window(columns::builtin());
        window.show_torrents(&[torrent("Alpha")]);
        show(&window);
        assert_eq!(button(&window, "Pause").accessible_enabled(), Some(false));
        assert_eq!(button(&window, "Resume").accessible_enabled(), Some(false));
    }

    #[test]
    fn selecting_a_paused_torrent_only_enables_resume() {
        let window = window(columns::builtin());
        let mut paused = torrent("Alpha");
        paused.status.state = TorrentState::Paused;
        window.show_torrents(&[paused]);
        show(&window);
        window.component.invoke_row_clicked(0, false, false);
        assert_eq!(button(&window, "Pause").accessible_enabled(), Some(false));
        assert_eq!(button(&window, "Resume").accessible_enabled(), Some(true));
    }

    #[test]
    fn toolbar_actions_report_only_eligible_selected_ids() {
        let window = window(columns::builtin());
        let mut paused = torrent("Alpha");
        paused.status.state = TorrentState::Paused;
        paused.status.id = TorrentId::from_info_hash([1; 20]);
        let running = torrent("Bravo");
        let (paused_id, running_id) = (paused.status.id, running.status.id);
        window.show_torrents(&[paused, running]);
        show(&window);
        window.component.invoke_row_clicked(0, false, false);
        window.component.invoke_row_clicked(1, true, false);

        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&calls);
        window.on_action(move |action, ids| recorded.borrow_mut().push((action, ids)));
        button(&window, "Resume").invoke_accessible_default_action();
        button(&window, "Pause").invoke_accessible_default_action();
        assert_eq!(
            calls.borrow().as_slice(),
            [
                (Action::Resume, vec![paused_id]),
                (Action::Pause, vec![running_id])
            ]
        );
    }

    #[test]
    fn remove_is_enabled_only_with_a_selection() {
        let window = window(columns::builtin());
        window.show_torrents(&[torrent("Alpha")]);
        show(&window);
        assert_eq!(button(&window, "Remove").accessible_enabled(), Some(false));
        window.component.invoke_row_clicked(0, false, false);
        assert_eq!(button(&window, "Remove").accessible_enabled(), Some(true));
    }

    #[test]
    fn keep_files_removes_all_selected_torrents_in_display_order() {
        let window = window(columns::builtin());
        let mut alpha = torrent("Alpha");
        alpha.status.id = TorrentId::from_info_hash([1; 20]);
        let bravo = torrent("Bravo");
        let ids = vec![alpha.status.id, bravo.status.id];
        window.show_torrents(&[alpha, bravo]);
        show(&window);
        window.component.invoke_row_clicked(0, false, false);
        window.component.invoke_row_clicked(1, true, false);

        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&calls);
        window.on_action(move |action, ids| recorded.borrow_mut().push((action, ids)));
        button(&window, "Remove").invoke_accessible_default_action();
        assert!(
            calls.borrow().is_empty(),
            "opening must not remove torrents"
        );
        button(&window, "Keep Files").invoke_accessible_default_action();
        assert_eq!(
            calls.borrow().as_slice(),
            [(Action::Remove(RemoveMode::KeepFiles), ids)]
        );
        assert!(find_button(&window, "Keep Files").is_none());
    }

    #[test]
    fn delete_files_requests_removal_with_file_deletion() {
        let window = window(columns::builtin());
        let alpha = torrent("Alpha");
        let id = alpha.status.id;
        window.show_torrents(&[alpha]);
        show(&window);
        window.component.invoke_row_clicked(0, false, false);

        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&calls);
        window.on_action(move |action, ids| recorded.borrow_mut().push((action, ids)));
        button(&window, "Remove").invoke_accessible_default_action();
        button(&window, "Delete Files").invoke_accessible_default_action();
        assert_eq!(
            calls.borrow().as_slice(),
            [(Action::Remove(RemoveMode::DeleteFiles), vec![id])]
        );
        assert!(find_button(&window, "Delete Files").is_none());
    }

    #[test]
    fn cancel_closes_removal_confirmation_without_an_action() {
        let window = window(columns::builtin());
        window.show_torrents(&[torrent("Alpha")]);
        show(&window);
        window.component.invoke_row_clicked(0, false, false);
        window.on_action(|action, ids| panic!("unexpected action {action:?} for {ids:?}"));

        button(&window, "Remove").invoke_accessible_default_action();
        button(&window, "Cancel").invoke_accessible_default_action();
        assert!(find_button(&window, "Cancel").is_none());
    }

    #[test]
    fn window_shows_column_headers_in_order() {
        assert_eq!(
            headers(&window(columns::builtin())),
            ["Name", "Size", "Progress", "Down", "Up", "Ratio", "State"],
            "column headers should appear in left-to-right order"
        );
    }

    #[test]
    fn window_hides_columns_and_labels_custom_columns_by_id() {
        let mut columns = columns::builtin();
        columns[0].default_visible = false;
        columns[1].id = ColumnId::new("custom-size");
        assert_eq!(
            headers(&window(columns)),
            ["custom-size", "Progress", "Down", "Up", "Ratio", "State"]
        );
    }

    #[test]
    fn layout_entries_missing_from_the_registry_are_skipped() {
        let columns = columns::builtin();
        let mut layout = TableLayout::new(&columns);
        layout.columns.insert(
            1,
            ColumnLayout {
                id: ColumnId::new("missing"),
                width: 90,
                visible: true,
            },
        );
        assert_eq!(
            visible_columns(columns, &layout)
                .0
                .iter()
                .map(|spec| spec.id.as_str())
                .collect::<Vec<_>>(),
            [
                "name",
                "size",
                "progress",
                "download_rate",
                "upload_rate",
                "ratio",
                "state"
            ]
        );
    }

    #[test]
    fn window_shows_formatted_cells_in_name_order() {
        let window = window(columns::builtin());
        let mut complete = torrent("Complete");
        complete.status.done = 4096;
        window.show_torrents(&[torrent("In progress"), complete]);

        let texts = window.cell_texts();
        assert_eq!(
            texts[1],
            [
                "In progress",
                "2.0 KiB",
                "50.0%",
                "4.0 KiB/s",
                "256 B/s",
                "1.25",
                "Downloading"
            ]
        );
        assert_eq!(texts[0][0], "Complete");
        assert_eq!(
            displayed_row(&window, 0)
                .cells
                .row_data(2)
                .expect("progress")
                .fraction
                .to_bits(),
            1.0_f32.to_bits()
        );
    }

    #[test]
    fn window_defaults_to_name_ascending_case_insensitively() {
        let window = window(columns::builtin());
        window.show_torrents(&[torrent("beta"), torrent("Alpha"), torrent("gamma")]);
        show(&window);
        assert_eq!(names(&window), ["Alpha", "beta", "gamma"]);
        assert_eq!(sort_state(&header(&window, "Name")), "Sorted ascending");
    }

    #[test]
    fn window_applies_saved_size_descending() {
        let saved = TableSort {
            column: "size".into(),
            direction: SortDirection::Descending,
        };
        let window = window_with_sort(columns::builtin(), Some(&saved));
        window.show_torrents(&varied_sizes());
        show(&window);

        assert_eq!(names(&window), ["Alpha", "Charlie", "Bravo"]);
        assert_eq!(sort_state(&header(&window, "Size")), "Sorted descending");
    }

    #[test]
    fn window_falls_back_to_name_ascending_for_unknown_saved_column() {
        let saved = TableSort {
            column: "unknown".into(),
            direction: SortDirection::Descending,
        };
        let window = window_with_sort(columns::builtin(), Some(&saved));
        window.show_torrents(&varied_sizes());
        show(&window);

        assert_eq!(names(&window), ["Alpha", "Bravo", "Charlie"]);
        assert_eq!(sort_state(&header(&window, "Name")), "Sorted ascending");
    }

    #[test]
    fn sort_callback_reports_clicks_but_not_startup_sort() {
        let saved = TableSort {
            column: "size".into(),
            direction: SortDirection::Descending,
        };
        let window = window_with_sort(columns::builtin(), Some(&saved));
        let changes = Rc::new(RefCell::new(Vec::new()));
        window.on_sort_changed(|_| panic!("the previous callback should not run"));
        let received = Rc::clone(&changes);
        window.on_sort_changed(move |sort| received.borrow_mut().push(sort));
        window.show_torrents(&varied_sizes());
        show(&window);
        assert!(changes.borrow().is_empty());

        header(&window, "Size").mock_single_click(PointerEventButton::Left);
        header(&window, "Size").invoke_accessible_default_action();
        assert_eq!(
            *changes.borrow(),
            [
                TableSort {
                    column: "size".into(),
                    direction: SortDirection::Ascending,
                },
                saved,
            ]
        );
    }

    #[test]
    fn clicking_size_then_clicking_again_reverses_size_order() {
        let window = window(columns::builtin());
        window.show_torrents(&varied_sizes());
        show(&window);

        header(&window, "Size").mock_single_click(PointerEventButton::Left);
        assert_eq!(names(&window), ["Bravo", "Charlie", "Alpha"]);
        let size = header(&window, "Size");
        assert_eq!(sort_state(&size), "Sorted ascending");
        assert_eq!(sort_state(&header(&window, "Name")), "");

        size.invoke_accessible_default_action();
        assert_eq!(names(&window), ["Alpha", "Charlie", "Bravo"]);
        assert_eq!(sort_state(&header(&window, "Size")), "Sorted descending");
    }

    #[test]
    fn changing_columns_after_descending_sort_starts_ascending() {
        let window = window(columns::builtin());
        window.show_torrents(&varied_sizes());
        show(&window);

        let name = header(&window, "Name");
        name.invoke_accessible_default_action();
        assert_eq!(names(&window), ["Charlie", "Bravo", "Alpha"]);
        assert_eq!(sort_state(&name), "Sorted descending");

        let size = header(&window, "Size");
        size.invoke_accessible_default_action();
        assert_eq!(sort_state(&size), "Sorted ascending");
        assert_eq!(names(&window), ["Bravo", "Charlie", "Alpha"]);
    }

    #[test]
    fn row_click_modifiers_replace_toggle_and_extend_selection() {
        let window = window(columns::builtin());
        window.show_torrents(&varied_sizes());

        window.component.invoke_row_clicked(0, false, false);
        assert_eq!(selected_labels(&window), ["Alpha"]);
        window.component.invoke_row_clicked(2, true, false);
        assert_eq!(selected_labels(&window), ["Alpha", "Charlie"]);
        window.component.invoke_row_clicked(1, true, true);
        assert_eq!(selected_labels(&window), ["Bravo", "Charlie"]);
        window.component.invoke_row_clicked(0, false, false);
        assert_eq!(selected_labels(&window), ["Alpha"]);
    }

    #[test]
    fn selection_and_anchor_follow_torrents_when_sorting() {
        let window = window(columns::builtin());
        window.show_torrents(&varied_sizes());
        window.component.invoke_row_clicked(0, false, false);
        show(&window);

        header(&window, "Size").mock_single_click(PointerEventButton::Left);
        assert_eq!(names(&window), ["Bravo", "Charlie", "Alpha"]);
        assert_eq!(selected_labels(&window), ["Alpha"]);

        window.component.invoke_row_clicked(1, false, true);
        assert_eq!(selected_labels(&window), ["Charlie", "Alpha"]);
    }

    #[test]
    fn removed_torrent_is_not_selected_when_it_returns() {
        let window = window(columns::builtin());
        let torrents = varied_sizes();
        window.show_torrents(&torrents);
        window.component.invoke_row_clicked(2, false, false);
        window.component.invoke_row_clicked(1, true, false);
        assert_eq!(selected_labels(&window), ["Bravo", "Charlie"]);

        window.show_torrents(&torrents[..2]);
        assert_eq!(selected_labels(&window), ["Charlie"]);
        window.show_torrents(&torrents);
        assert_eq!(selected_labels(&window), ["Charlie"]);
    }

    #[test]
    fn row_label_and_default_action_work_without_a_name_column() {
        let mut columns = columns::builtin();
        columns[0].default_visible = false;
        let window = window(columns);
        let [mut unnamed, named, _] = varied_sizes();
        unnamed.status.name = None;
        let label = unnamed.status.id.to_string();
        window.show_torrents(&[unnamed.clone(), named.clone()]);
        show(&window);

        let row = ElementHandle::find_by_accessible_label(&window.component, &label)
            .next()
            .expect("unnamed row uses its ID as a label");
        assert_eq!(row.accessible_item_selected(), Some(false));
        row.mock_single_click(PointerEventButton::Left);
        window.component.invoke_row_clicked(1, true, false);
        assert_eq!(selected_labels(&window), [label.as_str(), "Alpha"]);
        row.invoke_accessible_default_action();
        assert_eq!(selected_labels(&window), [label.as_str()]);
        assert_eq!(row.accessible_item_selected(), Some(true));

        unnamed.status.name = Some("Charlie".into());
        window.show_torrents(&[unnamed, named]);
        assert_eq!(row.accessible_label().as_deref(), Some("Charlie"));
        assert_eq!(selected_labels(&window), ["Charlie"]);
    }

    #[test]
    fn window_keeps_snapshot_order_when_sort_column_is_hidden() {
        let mut columns = columns::builtin();
        columns[0].default_visible = false;
        let window = window(columns);
        let mut larger = torrent("beta");
        larger.status.size = 3072;
        window.show_torrents(&[larger, torrent("Alpha")]);
        let texts = window.cell_texts();
        assert_eq!(texts[0][0], "3.0 KiB");
        assert_eq!(texts[1][0], "2.0 KiB");
    }

    #[test]
    fn window_follows_snapshot_updates() {
        i_slint_backend_testing::init_integration_test_with_mock_time();
        let window = Window::new(columns::builtin(), None).unwrap();
        let (publisher, snapshots) = watch::channel(vec![torrent("Initial")]);
        window.follow(snapshots).unwrap();
        assert_eq!(window.cell_texts()[0][0], "Initial");

        // Poll the task once to register its watch waker before publishing the next snapshot.
        slint::quit_event_loop().unwrap();
        slint::run_event_loop().unwrap();
        publisher.send(vec![torrent("Updated")]).unwrap();
        drop(publisher);
        slint::quit_event_loop().unwrap();
        slint::run_event_loop().unwrap();
        assert_eq!(window.cell_texts()[0][0], "Updated");
    }

    #[test]
    fn closer_ends_the_window_loop_from_another_thread() {
        i_slint_backend_testing::init_integration_test_with_system_time();
        let window = Window::new(columns::builtin(), None).unwrap();
        let closer = window.closer();
        let timed_out = Rc::new(std::cell::Cell::new(false));
        let watchdog = Rc::clone(&timed_out);
        slint::Timer::single_shot(std::time::Duration::from_secs(5), move || {
            watchdog.set(true);
            slint::quit_event_loop().unwrap();
        });

        std::thread::spawn(move || closer.close())
            .join()
            .expect("close thread did not panic")
            .expect("close request was queued");
        window.run().unwrap();
        assert!(!timed_out.get(), "close request did not end the event loop");
    }

    fn drive_window<T: 'static>(window: &Window, scenario: impl Future<Output = T> + 'static) -> T {
        let closer = window.closer();
        let (send, result) = mpsc::channel();
        let watchdog = slint::Timer::default();
        let timed_out = Rc::new(ValueCell::new(false));
        let expired = Rc::clone(&timed_out);
        watchdog.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_secs(5),
            move || {
                expired.set(true);
                slint::quit_event_loop().expect("watchdog can quit the event loop");
            },
        );
        slint::spawn_local(async move {
            send.send(scenario.await)
                .expect("test is waiting for the result");
            closer.close().expect("close request was queued");
        })
        .expect("scenario was queued");

        window.run().expect("window ran");
        assert!(!timed_out.get(), "watchdog quit the event loop");
        result.try_recv().expect("scenario completed")
    }

    #[test]
    fn driver_clicks_size_while_the_event_loop_runs() {
        init_testing();
        let window = Window::new(columns::builtin(), None).expect("create test window");
        window.show_torrents(&varied_sizes());
        let driver = window.driver();
        let rows = drive_window(&window, async move {
            driver.click("Size").await.expect("click the Size header");
            driver.cell_texts().await.expect("read sorted rows")
        });
        let names: Vec<_> = rows.iter().map(|row| row[0].as_str()).collect();
        assert_eq!(names, ["Bravo", "Charlie", "Alpha"]);
    }

    #[test]
    fn driver_selects_a_row_rather_than_its_name_cell() {
        init_testing();
        let window = Window::new(columns::builtin(), None).expect("create test window");
        window.show_torrents(&varied_sizes());
        let driver = window.driver();
        let selected = drive_window(&window, async move {
            driver
                .select_row("Bravo")
                .await
                .expect("select the Bravo row");
            driver.selected_rows().await.expect("read selected rows")
        });
        assert_eq!(selected, ["Bravo"]);
    }

    #[test]
    fn row_menu_on_an_unselected_row_replaces_selection() {
        init_testing();
        let window = Window::new(columns::builtin(), None).expect("create test window");
        window.show_torrents(&varied_sizes());
        let driver = window.driver();
        let selected = drive_window(&window, async move {
            driver.select_row("Alpha").await.expect("select Alpha");
            driver.open_row_menu("Bravo").await.expect("open row menu");
            driver.selected_rows().await.expect("read selected rows")
        });
        assert_eq!(selected, ["Bravo"]);
    }

    #[test]
    fn row_menu_on_a_selected_row_preserves_multi_selection() {
        init_testing();
        let window = Window::new(columns::builtin(), None).expect("create test window");
        window.show_torrents(&varied_sizes());
        window.component.invoke_row_clicked(0, false, false);
        window.component.invoke_row_clicked(1, true, false);
        let driver = window.driver();
        let selected = drive_window(&window, async move {
            driver.open_row_menu("Bravo").await.expect("open row menu");
            driver.selected_rows().await.expect("read selected rows")
        });
        assert_eq!(selected, ["Alpha", "Bravo"]);
    }

    #[test]
    fn driver_clicks_add_with_no_torrents() {
        init_testing();
        let window = Window::new(columns::builtin(), None).expect("create test window");
        let calls = Rc::new(ValueCell::new(0));
        let recorded = Rc::clone(&calls);
        window.on_add(move || recorded.set(recorded.get() + 1));
        let driver = window.driver();
        drive_window(&window, async move { driver.click("Add…").await }).expect("click Add…");
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn row_menu_pause_targets_eligible_selected_rows_and_closes() {
        init_testing();
        let window = Window::new(columns::builtin(), None).expect("create test window");
        let [charlie, mut alpha, bravo] = varied_sizes();
        alpha.status.state = TorrentState::Paused;
        let running_ids = vec![bravo.status.id, charlie.status.id];
        window.show_torrents(&[alpha, bravo, charlie]);
        window.component.invoke_row_clicked(0, false, false);
        window.component.invoke_row_clicked(2, false, true);

        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&calls);
        window.on_action(move |action, ids| recorded.borrow_mut().push((action, ids)));
        let driver = window.driver();
        let result = drive_window(&window, async move {
            driver.open_row_menu("Alpha").await.expect("open row menu");
            driver.click_menu_item("Pause").await.expect("click Pause");
            driver.click_menu_item("Pause").await
        });
        assert!(matches!(result, Err(DriveError::NotFound(title)) if title == "Pause"));
        assert_eq!(calls.borrow().as_slice(), [(Action::Pause, running_ids)]);
    }

    #[test]
    fn row_menu_disabled_item_stays_open_without_emitting_an_action() {
        init_testing();
        let window = Window::new(columns::builtin(), None).expect("create test window");
        window.show_torrents(&[torrent("Alpha")]);
        window.on_action(|action, ids| panic!("unexpected action {action:?} for {ids:?}"));
        let driver = window.driver();
        let result = drive_window(&window, async move {
            driver.open_row_menu("Alpha").await.expect("open row menu");
            driver.click_menu_item("Resume").await
        });
        assert!(matches!(result, Err(DriveError::Disabled(title)) if title == "Resume"));
    }

    #[test]
    fn row_menu_remove_requires_confirmation_and_keeps_files() {
        init_testing();
        let window = Window::new(columns::builtin(), None).expect("create test window");
        let alpha = torrent("Alpha");
        let id = alpha.status.id;
        window.show_torrents(&[alpha]);
        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&calls);
        window.on_action(move |action, ids| recorded.borrow_mut().push((action, ids)));
        let recorded = Rc::clone(&calls);
        let driver = window.driver();
        drive_window(&window, async move {
            driver.open_row_menu("Alpha").await.expect("open row menu");
            driver
                .click_menu_item("Remove…")
                .await
                .expect("open removal confirmation");
            assert!(recorded.borrow().is_empty(), "removal needs confirmation");
            driver.click("Keep Files").await.expect("keep files");
        });
        assert_eq!(
            calls.borrow().as_slice(),
            [(Action::Remove(RemoveMode::KeepFiles), vec![id])]
        );
    }

    #[test]
    fn driver_reports_an_unknown_label() {
        init_testing();
        let window = Window::new(columns::builtin(), None).expect("create test window");
        let driver = window.driver();
        let result = drive_window(&window, async move { driver.click("Unknown").await });
        assert!(matches!(result, Err(DriveError::NotFound(label)) if label == "Unknown"));
    }

    #[test]
    fn driver_reports_a_disabled_button() {
        init_testing();
        let window = Window::new(columns::builtin(), None).expect("create test window");
        let driver = window.driver();
        let result = drive_window(&window, async move { driver.click("Pause").await });
        assert!(matches!(result, Err(DriveError::Disabled(label)) if label == "Pause"));
    }

    #[test]
    fn changed_value_updates_one_cell_without_replacing_rows() {
        let window = window(columns::builtin());
        let mut torrents = [torrent("First"), torrent("Second")];
        window.show_torrents(&torrents);
        let first = displayed_row(&window, 0).cells;
        let second = displayed_row(&window, 1).cells;
        let mut expected = first.iter().collect::<Vec<_>>();
        let unaffected = second.iter().collect::<Vec<_>>();

        torrents[0].status.download_rate = 8192;
        window.show_torrents(&torrents);

        expected[3].text = "8.0 KiB/s".into();
        assert!(
            first == displayed_row(&window, 0).cells,
            "first row model was replaced"
        );
        assert!(
            second == displayed_row(&window, 1).cells,
            "second row model was replaced"
        );
        assert_eq!(first.iter().collect::<Vec<_>>(), expected);
        assert_eq!(second.iter().collect::<Vec<_>>(), unaffected);
    }

    #[test]
    fn shorter_snapshot_removes_surplus_rows() {
        let window = window(columns::builtin());
        let torrents = [torrent("First"), torrent("Second")];
        window.show_torrents(&torrents);
        window.show_torrents(&torrents[..1]);
        assert_eq!(window.component.get_rows().row_count(), 1);
        window.show_torrents(&[]);
        assert_eq!(window.component.get_rows().row_count(), 0);
    }
}
