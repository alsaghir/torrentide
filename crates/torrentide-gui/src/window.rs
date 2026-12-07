//! Adapts the column registry and torrent snapshots to the Slint table.

use std::cell::{Cell as ValueCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::path::PathBuf;
use std::rc::{Rc, Weak as RcWeak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

#[cfg(any(test, feature = "testing"))]
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
#[cfg(any(test, feature = "testing"))]
use slint::platform::PointerEventButton;
#[cfg(test)]
use slint::platform::{Key, WindowEvent};
use slint::{EventLoopError, Model, PlatformError, VecModel};
#[cfg(any(test, feature = "testing"))]
use tokio::sync::oneshot;
use tokio::sync::watch;
use torrentide_core::{
    self, Behaviour, ColorScheme, ColumnLayout, Density, Magnet, PeerAddr, SortDirection, Table,
    TableSort, Torrent, TorrentDetails, TorrentId, TorrentOverrides, Url, WidgetStyle,
    WindowGeometry,
};

use crate::columns::{self, Activity, CellValue, Column, ColumnId, Rate, Sort, TableLayout};
use crate::details::{self, OptionsDraft};
use crate::filter::{Filter, StateCounts, StateFilter};
use crate::preferences::{Dialog, Draft, InputError, Panel, RemoveConfirmation};
use crate::selection::{ClickMode, Navigation, Selection};
use crate::ui::{self, Cell, ColumnChoice, ColumnSpec, GeneralInfo, Row, TrayAction, TrayUi, Ui};
use crate::{Action, Preferences};

#[derive(Clone, Copy)]
struct Target(u64);

static NEXT_TARGET: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static WINDOWS: RefCell<HashMap<u64, RcWeak<Window>>> = RefCell::default();
}

impl Target {
    fn queue(self, request: impl FnOnce(&Window) + Send + 'static) -> Result<(), EventLoopError> {
        // Resolve on the UI thread when the request runs, so a queued request cannot
        // hold on to a retired component or accidentally keep the window alive.
        slint::invoke_from_event_loop(move || {
            let window =
                WINDOWS.with_borrow(|windows| windows.get(&self.0).and_then(RcWeak::upgrade));
            if let Some(window) = window {
                request(&window);
            }
        })
    }
}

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

/// A handle that can request an orderly quit from any thread.
#[derive(Clone)]
pub struct Closer(Target);

impl fmt::Debug for Closer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Closer").finish_non_exhaustive()
    }
}

impl Closer {
    /// Requests a quit even in tray mode, doing nothing if the window was dropped.
    ///
    /// # Errors
    ///
    /// Returns [`CloseError`] if the event loop cannot accept the request.
    pub fn close(&self) -> Result<(), CloseError> {
        self.0.queue(Window::quit)?;
        Ok(())
    }
}

/// A user action whose failure is shown in the status bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Adding a torrent file failed.
    AddFile,
    /// Adding a magnet link failed.
    AddMagnet,
    /// Adding peers to a torrent failed.
    AddPeers,
    /// Pausing a torrent failed.
    Pause,
    /// Resuming a torrent failed.
    Resume,
    /// Force starting a torrent failed.
    ForceStart,
    /// Re-verifying a torrent's local files failed.
    Recheck,
    /// Moving a selection in the queue failed.
    QueueMove,
    /// Removing a torrent failed.
    Remove,
    /// Applying saved settings to the running engine failed.
    EngineSettings,
    /// Saving or applying a torrent's own options failed.
    TorrentOptions,
    /// Choosing which files of a torrent to download failed.
    Files,
    /// Choosing which files of a torrent to download first failed.
    FileOrder,
    /// Changing a torrent's trackers failed.
    Trackers,
    /// Manually announcing to a tracker failed.
    Reannounce,
    /// Moving a torrent's downloaded files failed.
    MoveData,
    /// Opening a torrent's containing folder failed.
    OpenFolder,
}

/// A handle that can report an action failure from any thread.
#[derive(Clone)]
pub struct Notifier(Target);

impl fmt::Debug for Notifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Notifier").finish_non_exhaustive()
    }
}

impl Notifier {
    /// Replaces the status bar failure if the window's event loop is still running.
    pub fn report_failure(&self, kind: Failure, detail: String) {
        // There is no window to notify if its event loop has ended.
        let _ = self.0.queue(move |window| {
            window.set_failure(Some((kind, detail)));
        });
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
    ui::HEADLESS.set(true);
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
pub struct Driver(Target);

#[cfg(any(test, feature = "testing"))]
impl fmt::Debug for Driver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Driver").finish_non_exhaustive()
    }
}

#[cfg(any(test, feature = "testing"))]
impl Driver {
    /// Reports whether the main window is shown.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError`] if the UI cannot answer.
    pub async fn window_visible(&self) -> Result<bool, DriveError> {
        self.on_ui(|ui| ui.is_visible()).await
    }

    /// Reports whether the tray icon is enabled.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError`] if the UI cannot answer.
    pub async fn tray_visible(&self) -> Result<bool, DriveError> {
        self.on_window(|window| {
            window
                .tray
                .borrow()
                .as_ref()
                .is_some_and(|tray| tray.is_visible())
        })
        .await
    }

    /// Sends the same close request as the window manager.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError`] if the request cannot be delivered.
    pub async fn request_close(&self) -> Result<(), DriveError> {
        self.on_ui(|ui| ui.request_close()).await
    }

    /// Activates the tray icon, if installed.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError`] if the UI cannot answer.
    pub async fn toggle_from_tray(&self) -> Result<(), DriveError> {
        self.dispatch_tray(TrayAction::Toggle).await
    }

    /// Activates the tray's Quit entry, if installed.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError`] if the UI cannot answer.
    pub async fn quit_from_tray(&self) -> Result<(), DriveError> {
        self.dispatch_tray(TrayAction::Quit).await
    }

    async fn dispatch_tray(&self, action: TrayAction) -> Result<(), DriveError> {
        self.on_window(move |window| {
            if let Some(tray) = window.tray.borrow().as_ref() {
                tray.dispatch(action);
            }
        })
        .await
    }

    /// Reads the active window geometry through the UI.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::Unavailable`] if the window or its event loop is gone.
    pub async fn geometry(&self) -> Result<WindowGeometry, DriveError> {
        self.on_ui(|ui| ui.geometry()).await
    }

    /// Changes the window geometry without closing the window.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::Unavailable`] if the window or its event loop is gone.
    pub async fn set_geometry(&self, geometry: WindowGeometry) -> Result<(), DriveError> {
        self.on_window(move |window| window.restore_geometry(&geometry))
            .await
    }

    /// Clicks the button labelled `label`.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::NotFound`] if no button matches, [`DriveError::Disabled`] if the
    /// button is disabled, or [`DriveError::Unavailable`] if the window or its event loop is gone.
    pub async fn click(&self, label: &str) -> Result<(), DriveError> {
        self.activate(AccessibleRole::Button, label).await
    }

    /// Replaces the text of the editor labelled `label`.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError`] if the editor cannot be edited.
    pub async fn set_text(&self, label: &str, text: &str) -> Result<(), DriveError> {
        let label = label.to_owned();
        let text = text.to_owned();
        self.on_ui(move |component| {
            let Some(editor) = find_labelled(component, AccessibleRole::TextInput, &label) else {
                return Err(DriveError::NotFound(label));
            };
            if editor.accessible_enabled() == Some(false) {
                return Err(DriveError::Disabled(label));
            }
            editor.set_accessible_value(slint::SharedString::from(text));
            Ok(())
        })
        .await?
    }

    /// Reads the text in the editor labelled `label`, if it is shown.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::Unavailable`] if the window or its event loop is gone.
    pub async fn editor_text(&self, label: &str) -> Result<Option<String>, DriveError> {
        self.value(AccessibleRole::TextInput, label).await
    }

    /// Reads the selected text in the combo box labelled `label`, if it is shown.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::Unavailable`] if the window or its event loop is gone.
    pub async fn combo_value(&self, label: &str) -> Result<Option<String>, DriveError> {
        self.value(AccessibleRole::Combobox, label).await
    }

    /// Selects the tab with the given accessible label.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError`] if the tab cannot be activated.
    pub async fn select_tab(&self, label: &str) -> Result<(), DriveError> {
        self.activate(AccessibleRole::Tab, label).await
    }

    /// Toggles the checkbox with the given accessible label.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError`] if the checkbox cannot be activated.
    pub async fn toggle(&self, label: &str) -> Result<(), DriveError> {
        self.activate(AccessibleRole::Checkbox, label).await
    }

    /// Opens a labelled combo box and clicks the option with the given text.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::NotFound`] if the combo box or option is absent,
    /// [`DriveError::Disabled`] if the combo box is disabled, or
    /// [`DriveError::Unavailable`] if the window or its event loop is gone.
    pub async fn choose(&self, label: &str, option: &str) -> Result<(), DriveError> {
        let label = label.to_owned();
        let option = option.to_owned();
        self.on_ui(move |component| {
            let Some(combo) = find_labelled(component, AccessibleRole::Combobox, &label) else {
                return Err(DriveError::NotFound(label));
            };
            if combo.accessible_enabled() == Some(false) {
                return Err(DriveError::Disabled(label));
            }
            combo.invoke_accessible_expand_action();
            let Some(item) = find_labelled(component, AccessibleRole::ListItem, &option) else {
                return Err(DriveError::NotFound(option));
            };
            item.mock_single_click(PointerEventButton::Left);
            Ok(())
        })
        .await?
    }

    /// Reads the scheme currently used by the window palette.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::Unavailable`] if the window or its event loop is gone.
    pub async fn color_scheme(&self) -> Result<torrentide_core::ColorScheme, DriveError> {
        self.on_ui(|ui| ui.color_scheme()).await
    }

    /// Reads the widget style currently used by the window.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::Unavailable`] if the window or its event loop is gone.
    pub async fn style(&self) -> Result<WidgetStyle, DriveError> {
        self.on_window(|window| window.style.get()).await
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

    /// Opens the column menu by right-clicking the labelled header.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::NotFound`] if the header is absent or [`DriveError::Unavailable`]
    /// if the window or its event loop is gone.
    pub async fn open_header_menu(&self, label: &str) -> Result<(), DriveError> {
        let label = label.to_owned();
        self.on_ui(move |component| {
            let Some(element) = find_labelled(component, AccessibleRole::Button, &label) else {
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
                component
                    .query()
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

    /// Opens a submenu by clicking its title and checks that its first item is visible.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::NotFound`] if the submenu or its first item is missing.
    pub async fn open_submenu(&self, title: &str, first_item: &str) -> Result<(), DriveError> {
        let title = title.to_owned();
        let first_item = first_item.to_owned();
        self.on_ui(move |component| {
            let find_item = |label: &str| {
                component
                    .query()
                    .match_id("MenuItemBase::label")
                    .match_accessible_label(label)
                    .find_first()
            };
            let element = find_item(&title).ok_or(DriveError::NotFound(title))?;
            element.mock_single_click(PointerEventButton::Left);
            find_item(&first_item)
                .map(|_| ())
                .ok_or(DriveError::NotFound(first_item))
        })
        .await?
    }

    /// Reads the labels of the selected rows in display order.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::Unavailable`] if the window or its event loop is gone.
    pub async fn selected_rows(&self) -> Result<Vec<String>, DriveError> {
        self.on_ui(|ui| ui.selected_rows()).await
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
        self.on_ui(|ui| ui.cell_texts()).await
    }

    /// Reads the accessible value of the text labelled `label`, if it is shown.
    ///
    /// # Errors
    ///
    /// Returns [`DriveError::Unavailable`] if the window or its event loop is gone.
    pub async fn text_value(&self, label: &str) -> Result<Option<String>, DriveError> {
        self.value(AccessibleRole::Text, label).await
    }

    async fn value(&self, role: AccessibleRole, label: &str) -> Result<Option<String>, DriveError> {
        let label = label.to_owned();
        self.on_ui(move |component| {
            find_labelled(component, role, &label)
                .and_then(|element| element.accessible_value())
                .map(|value| value.to_string())
        })
        .await
    }

    #[cfg(test)]
    async fn copy_text(&self, label: &str) -> Result<(), DriveError> {
        let label = label.to_owned();
        self.on_ui(move |component| {
            let Some(editor) = find_labelled(component, AccessibleRole::TextInput, &label) else {
                return Err(DriveError::NotFound(label));
            };
            editor.mock_single_click(PointerEventButton::Left);
            editor.set_accessible_selection_offsets(0, i32::MAX);
            let window = component.window();
            let modifier = if cfg!(target_os = "macos") {
                Key::Meta
            } else {
                Key::Control
            };
            window.dispatch_event(WindowEvent::KeyPressed {
                text: modifier.into(),
            });
            window.dispatch_event(WindowEvent::KeyPressed { text: "c".into() });
            window.dispatch_event(WindowEvent::KeyReleased { text: "c".into() });
            window.dispatch_event(WindowEvent::KeyReleased {
                text: modifier.into(),
            });
            Ok(())
        })
        .await?
    }

    #[cfg(test)]
    async fn escape(&self) -> Result<(), DriveError> {
        self.press_key(Key::Escape).await
    }

    #[cfg(test)]
    async fn press_key(&self, key: Key) -> Result<(), DriveError> {
        self.on_ui(move |component| {
            let window = component.window();
            window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        })
        .await
    }

    async fn on_ui<T: Send + 'static>(
        &self,
        request: impl FnOnce(&dyn Ui) -> T + Send + 'static,
    ) -> Result<T, DriveError> {
        self.on_window(move |window| request(&*window.ui())).await
    }

    async fn on_window<T: Send + 'static>(
        &self,
        request: impl FnOnce(&Window) -> T + Send + 'static,
    ) -> Result<T, DriveError> {
        let (reply, result) = oneshot::channel();
        self.0
            .queue(move |window| {
                // The caller may have stopped waiting, and then nobody needs the answer.
                let _ = reply.send(request(window));
            })
            .map_err(|_event_loop| DriveError::Unavailable)?;
        // A dropped window drops the queued request together with its reply sender.
        result.await.map_err(|_closed| DriveError::Unavailable)
    }
}

#[cfg(any(test, feature = "testing"))]
fn find_labelled(component: &dyn Ui, role: AccessibleRole, label: &str) -> Option<ElementHandle> {
    // Matching the role skips cell texts, which can carry the same label as their row.
    component
        .query()
        .match_accessible_role(role)
        .match_accessible_label(label)
        .find_first()
}

type OpenFolderCallback = dyn Fn(TorrentId);
type MoveDataCallback = dyn Fn(TorrentId);
type ReannounceCallback = dyn Fn(TorrentId, Option<Url>);

/// Displays torrent snapshots in a single-threaded Slint window.
pub struct Window {
    binding: RefCell<Rc<dyn Ui>>,
    tray: RefCell<Option<Rc<dyn TrayUi>>>,
    behaviour: RefCell<Behaviour>,
    weak: RcWeak<Self>,
    target: Target,
    style: ValueCell<WidgetStyle>,
    scheme: ValueCell<ColorScheme>,
    density: ValueCell<Density>,
    alternating_rows: ValueCell<bool>,
    registry: Vec<Column>,
    layout: RefCell<TableLayout>,
    columns: RefCell<Vec<Column>>,
    resizing: ValueCell<Option<(ColumnId, f32)>>,
    columns_changed: RefCell<Option<Rc<ColumnsChanged>>>,
    sort: ValueCell<Sort>,
    sort_changed: RefCell<Option<Box<SortChanged>>>,
    geometry_closed: RefCell<Option<Box<GeometryClosed>>>,
    add: RefCell<Option<Rc<AddCallback>>>,
    add_magnets: RefCell<Option<Rc<MagnetsCallback>>>,
    add_peers: RefCell<Option<Rc<PeersCallback>>>,
    peer_targets: RefCell<Vec<TorrentId>>,
    action: RefCell<Option<Rc<ActionCallback>>>,
    rows: Rc<VecModel<Row>>,
    all_torrents: RefCell<Vec<Torrent>>,
    filter: RefCell<Filter>,
    sidebar_visible: ValueCell<bool>,
    open_folder: RefCell<Option<Rc<OpenFolderCallback>>>,
    move_data: RefCell<Option<Rc<MoveDataCallback>>>,
    reannounce: RefCell<Option<Rc<ReannounceCallback>>>,
    shown: RefCell<Vec<ShownRow>>,
    selection: RefCell<Selection>,
    snapshots: RefCell<Option<watch::Receiver<Vec<Torrent>>>>,
    totals: ValueCell<Option<StatusTotals>>,
    actions: ValueCell<Actions>,
    failure: RefCell<Option<(Failure, String)>>,
    preferences: RefCell<Option<Rc<Panel>>>,
    preferences_generation: ValueCell<u64>,
    remove_confirmation: ValueCell<RemoveConfirmation>,
    details_visible: ValueCell<bool>,
    /// The only selected torrent, whose details the pane shows.
    details_target: ValueCell<Option<TorrentId>>,
    /// The torrent whose saved options fill the Options tab, so a refresh keeps unapplied edits.
    options_for: ValueCell<Option<TorrentId>>,
    details: RefCell<Option<Rc<details::Panel>>>,
    last_details: RefCell<Option<TorrentDetails>>,
    selected_files: RefCell<HashSet<usize>>,
    file_anchor: ValueCell<Option<usize>>,
    file_sort: ValueCell<details::FileSort>,
}

#[derive(Clone, Copy, Default)]
struct Actions {
    can_pause: bool,
    can_resume: bool,
    selected_count: i32,
}

#[derive(Clone, Copy, Default)]
struct StatusTotals {
    count: usize,
    download_rate: u64,
    upload_rate: u64,
}

fn status_totals(torrents: &[Torrent]) -> StatusTotals {
    let mut totals = StatusTotals {
        count: torrents.len(),
        ..StatusTotals::default()
    };
    for torrent in torrents {
        totals.download_rate = totals
            .download_rate
            .saturating_add(torrent.status.download_rate);
        totals.upload_rate = totals
            .upload_rate
            .saturating_add(torrent.status.upload_rate);
    }
    totals
}

type SortChanged = dyn Fn(TableSort);
type GeometryClosed = dyn Fn(WindowGeometry);
type ColumnsChanged = dyn Fn(Vec<ColumnLayout>);
type AddCallback = dyn Fn();
type MagnetsCallback = dyn Fn(Vec<Magnet>);
type PeersCallback = dyn Fn(TorrentId, Vec<PeerAddr>);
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

impl Drop for Window {
    fn drop(&mut self) {
        let _ = WINDOWS.try_with(|windows| windows.borrow_mut().remove(&self.target.0));
    }
}

impl Window {
    /// Creates an empty window using saved table preferences or registry defaults.
    ///
    /// # Errors
    ///
    /// Returns [`RunError`] if the window system cannot create the window.
    pub fn new(
        columns: Vec<Column>,
        saved: Option<&Table>,
        style: WidgetStyle,
    ) -> Result<Rc<Self>, RunError> {
        let binding = ui::create(style)?;
        let layout = saved.map_or_else(
            || TableLayout::new(&columns),
            |saved| TableLayout::with_saved(&columns, saved),
        );
        let (_, visible) = visible_columns(&columns, &layout);
        let target = Target(NEXT_TARGET.fetch_add(1, Ordering::Relaxed));
        let window = Rc::new_cyclic(|weak| Self {
            binding: RefCell::new(binding),
            tray: RefCell::default(),
            behaviour: RefCell::default(),
            weak: RcWeak::clone(weak),
            target,
            style: ValueCell::new(style),
            scheme: ValueCell::default(),
            density: ValueCell::default(),
            alternating_rows: ValueCell::new(true),
            sort: ValueCell::new(layout.sort),
            registry: columns,
            layout: RefCell::new(layout),
            columns: RefCell::new(visible),
            resizing: ValueCell::default(),
            columns_changed: RefCell::default(),
            sort_changed: RefCell::default(),
            geometry_closed: RefCell::default(),
            add: RefCell::default(),
            add_magnets: RefCell::default(),
            add_peers: RefCell::default(),
            peer_targets: RefCell::default(),
            action: RefCell::default(),
            rows: Rc::default(),
            all_torrents: RefCell::default(),
            filter: RefCell::default(),
            sidebar_visible: ValueCell::new(false),
            open_folder: RefCell::default(),
            move_data: RefCell::default(),
            reannounce: RefCell::default(),
            shown: RefCell::default(),
            selection: RefCell::default(),
            snapshots: RefCell::default(),
            totals: ValueCell::default(),
            actions: ValueCell::default(),
            failure: RefCell::default(),
            preferences: RefCell::default(),
            preferences_generation: ValueCell::default(),
            remove_confirmation: ValueCell::default(),
            details_visible: ValueCell::default(),
            details_target: ValueCell::default(),
            options_for: ValueCell::default(),
            details: RefCell::default(),
            last_details: RefCell::default(),
            selected_files: RefCell::default(),
            file_anchor: ValueCell::default(),
            file_sort: ValueCell::default(),
        });
        WINDOWS.with_borrow_mut(|windows| windows.insert(target.0, Rc::downgrade(&window)));
        window.hydrate(&*window.ui(), window.scheme.get());
        Ok(window)
    }

    fn ui(&self) -> Rc<dyn Ui> {
        Rc::clone(&self.binding.borrow())
    }

    fn hydrate(&self, ui: &dyn Ui, scheme: ColorScheme) {
        ui.bind(&self.weak, &self.rows);
        ui.set_tray_available(self.tray_available());
        self.render_columns(ui);
        ui.set_sort(self.sort.get());
        let totals = self.totals.get().unwrap_or_default();
        ui.set_count(totals.count.to_string());
        ui.set_download(Rate(totals.download_rate).to_string());
        ui.set_upload(Rate(totals.upload_rate).to_string());
        let actions = self.actions.get();
        ui.set_actions(
            actions.can_pause,
            actions.can_resume,
            actions.selected_count,
        );
        self.render_failure(ui);
        ui.apply_scheme(scheme);
        ui.apply_appearance(
            crate::preferences::density_index(self.density.get()),
            self.alternating_rows.get(),
        );
        ui.set_remove_confirmation(self.remove_confirmation.get());
        if let Some(panel) = self.preferences.borrow().as_ref() {
            ui.set_running_preferences(&(panel.current)());
        }
        ui.set_details_visible(self.details_visible.get());
        ui.set_sidebar_visible(self.sidebar_visible.get());
        ui.set_filter_state(self.filter.borrow().state as i32);
        ui.set_filter_counts(StateCounts::of(&self.all_torrents.borrow()));
        self.refresh_details();
    }

    fn replacement(
        &self,
        style: WidgetStyle,
        scheme: ColorScheme,
    ) -> Result<Option<Rc<dyn Ui>>, PlatformError> {
        if style == self.style.get() {
            return Ok(None);
        }
        let old = self.ui();
        let new = ui::create(style)?;
        self.hydrate(&*new, scheme);
        new.show_torrent_options(old.torrent_options());
        new.set_geometry(&old.geometry());
        if old.is_visible() {
            new.set_position(old.position());
            if let Err(error) = new.show() {
                // A failed show can still acquire the event-loop keepalive.
                let _ = new.hide();
                return Err(error);
            }
        }
        Ok(Some(new))
    }

    fn replace(&self, style: WidgetStyle, new: Rc<dyn Ui>) -> Result<(), PlatformError> {
        self.style.set(style);
        self.binding.replace(new).hide()
    }

    /// Applies a saved logical size and maximized state to the active window.
    pub fn restore_geometry(&self, geometry: &WindowGeometry) {
        self.ui().set_geometry(geometry);
    }

    /// Registers a callback to receive the window's geometry just before it hides or closes.
    pub fn on_geometry_closed(&self, callback: impl Fn(WindowGeometry) + 'static) {
        self.geometry_closed.replace(Some(Box::new(callback)));
    }

    fn capture_geometry(&self) {
        if let Some(callback) = self.geometry_closed.borrow().as_ref() {
            callback(self.ui().geometry());
        }
    }

    /// Names the application to the window system, so desktops match the window to the desktop
    /// entry and icon of the same name. Call before the window is first shown.
    ///
    /// # Errors
    ///
    /// Returns [`RunError`] if the window system is not initialised.
    pub fn set_app_id(&self, id: &str) -> Result<(), RunError> {
        Ok(slint::set_xdg_app_id(id)?)
    }

    /// Attaches a tray icon at startup, after a tray host has been confirmed.
    ///
    /// # Errors
    ///
    /// Returns [`RunError`] if the tray component cannot be created.
    pub fn connect_tray(&self) -> Result<(), RunError> {
        let target = RcWeak::clone(&self.weak);
        let tray = ui::create_tray(
            self.style.get(),
            Rc::new(move |action| {
                if let Some(window) = target.upgrade() {
                    window.tray_action(action);
                }
            }),
        )?;
        self.tray.replace(Some(Rc::clone(&tray)));
        tray.set_visible(self.tray_enabled());
        self.ui().set_tray_available(true);
        Ok(())
    }

    fn tray_available(&self) -> bool {
        self.tray.borrow().is_some()
    }

    fn tray_enabled(&self) -> bool {
        let behaviour = self.behaviour.borrow();
        self.tray_available() && (behaviour.close_to_tray || behaviour.start_minimized)
    }

    fn apply_behaviour(&self, behaviour: Behaviour) {
        self.behaviour.replace(behaviour);
        if let Some(tray) = self.tray.borrow().as_ref() {
            tray.set_visible(self.tray_enabled());
        }
    }

    fn set_window_visible(&self, visible: bool) -> Result<(), PlatformError> {
        let ui = self.ui();
        if visible {
            ui.show()?;
        } else {
            self.capture_geometry();
            ui.hide()?;
        }
        if let Some(tray) = self.tray.borrow().as_ref() {
            tray.set_window_visible(visible);
        }
        Ok(())
    }

    fn tray_action(&self, action: TrayAction) {
        if !self.tray_enabled() {
            return;
        }
        match action {
            TrayAction::Toggle => {
                if let Err(error) = self.set_window_visible(!self.ui().is_visible()) {
                    eprintln!("torrentide: could not toggle the window from the tray: {error}");
                }
            }
            TrayAction::Quit => self.quit(),
        }
    }

    pub(super) fn request_close(&self) {
        if self.tray_enabled() && self.behaviour.borrow().close_to_tray {
            if let Err(error) = self.set_window_visible(false) {
                eprintln!("torrentide: could not hide the window in the tray: {error}");
            }
        } else {
            self.quit();
        }
    }

    fn quit(&self) {
        // A hidden window was already saved on hide, or has never been shown.
        if self.ui().is_visible() {
            self.capture_geometry();
        }
        if let Err(error) = slint::quit_event_loop() {
            eprintln!("torrentide: could not quit the window event loop: {error}");
        }
    }

    /// Replaces the widget style while keeping the displayed data and preferences draft.
    ///
    /// # Errors
    ///
    /// Returns [`RunError`] if creating, showing, or retiring the window fails.
    pub fn set_style(&self, style: WidgetStyle) -> Result<(), RunError> {
        if let Some(new) = self.replacement(style, self.scheme.get())? {
            let old = self.ui();
            if let Some(dialog) = old.preferences_dialog() {
                new.show_preferences(dialog);
                old.close_preferences();
            }
            self.replace(style, new)?;
        }
        Ok(())
    }

    /// Replaces the callback for user-initiated sort changes without reporting the current sort.
    pub fn on_sort_changed(&self, callback: impl Fn(TableSort) + 'static) {
        self.sort_changed.replace(Some(Box::new(callback)));
    }

    /// Replaces the callback for completed column layout changes.
    pub fn on_columns_changed(&self, callback: impl Fn(Vec<ColumnLayout>) + 'static) {
        self.columns_changed.replace(Some(Rc::new(callback)));
    }

    fn saved_columns(&self) -> Vec<ColumnLayout> {
        let entries = &self.layout.borrow().columns;
        if *entries == TableLayout::new(&self.registry).columns {
            Vec::new()
        } else {
            entries.iter().copied().map(ColumnLayout::from).collect()
        }
    }

    fn report_columns(&self) {
        let callback = self.columns_changed.borrow().clone();
        if let Some(callback) = callback {
            callback(self.saved_columns());
        }
    }

    fn render_columns(&self, ui: &dyn Ui) {
        let layout = self.layout.borrow();
        let (specs, columns) = visible_columns(&self.registry, &layout);
        let choices: Vec<_> = layout
            .columns
            .iter()
            .map(|entry| ColumnChoice {
                id: entry.id.as_str(),
                visible: entry.visible,
            })
            .collect();
        *self.columns.borrow_mut() = columns;
        ui.set_columns(&specs, &choices);
    }

    fn columns_updated(&self) {
        self.resizing.set(None);
        self.render_columns(&*self.ui());
        let mut text = String::new();
        for row in self.shown.borrow().iter() {
            row.cells.set_vec(self.cells_for(&row.torrent, &mut text));
        }
        self.report_columns();
    }

    pub(super) fn resize_column(&self, id: &str, width: f32, finished: bool) {
        let Some(column) = self.registry.iter().find(|column| column.id.as_str() == id) else {
            return;
        };
        let width = column.clamp_width(width);
        let mut layout = self.layout.borrow_mut();
        let Some((index, entry)) = layout
            .columns
            .iter_mut()
            .filter(|entry| entry.visible)
            .enumerate()
            .find(|(_, entry)| entry.id == column.id)
        else {
            return;
        };
        if entry.width.to_bits() != width.to_bits() {
            if self.resizing.get().is_none() {
                self.resizing.set(Some((column.id, entry.width)));
            }
            entry.width = width;
            self.ui().set_column_width(index, width);
        }
        drop(layout);
        if finished
            && self.resizing.take().is_some_and(|(id, initial)| {
                id == column.id && initial.to_bits() != width.to_bits()
            })
        {
            self.report_columns();
        }
    }

    pub(super) fn drop_column(&self, id: &str, position: f32) {
        let mut layout = self.layout.borrow_mut();
        let mut edge = 0.0;
        let mut visible = layout
            .columns
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.visible);
        let target = visible
            .clone()
            .find(|(_, entry)| {
                edge += entry.width;
                position < edge
            })
            .or_else(|| visible.next_back())
            .map(|(index, _)| index);
        let source = layout
            .columns
            .iter()
            .position(|entry| entry.visible && entry.id.as_str() == id);
        if let (Some(source), Some(target)) = (source, target)
            && source != target
        {
            let entry = layout.columns.remove(source);
            layout.columns.insert(target, entry);
            drop(layout);
            self.columns_updated();
        }
    }

    pub(super) fn toggle_column(&self, id: &str) {
        let mut layout = self.layout.borrow_mut();
        if let Some(entry) = layout
            .columns
            .iter_mut()
            .find(|entry| entry.id != ColumnId::NAME && entry.id.as_str() == id)
        {
            entry.visible = !entry.visible;
            drop(layout);
            self.columns_updated();
        }
    }

    pub(super) fn reset_columns(&self) {
        let defaults = TableLayout::new(&self.registry).columns;
        if self.layout.borrow().columns == defaults {
            self.report_columns();
        } else {
            self.layout.borrow_mut().columns = defaults;
            self.columns_updated();
        }
    }

    /// Connects the Preferences dialog to current settings, persistence, and a folder picker.
    ///
    /// `running` sets the initial palette and removal confirmation.
    /// `current` is read on each open, and `save` returns an inline error on failure.
    pub fn configure_preferences<F>(
        &self,
        running: &Preferences,
        current: impl Fn() -> Preferences + 'static,
        save: impl Fn(Preferences) -> Result<(), String> + 'static,
        browse: impl Fn() -> F + 'static,
    ) where
        F: Future<Output = Option<PathBuf>> + 'static,
    {
        self.apply_remove_confirmation(RemoveConfirmation::from(&running.behaviour));
        self.apply_scheme(running.color_scheme);
        self.apply_appearance(running.density, running.alternating_rows);
        self.apply_behaviour(running.behaviour.clone());
        self.preferences.replace(Some(Rc::new(Panel {
            current: Box::new(current),
            save: Box::new(save),
            browse: Box::new(move || Box::pin(browse())),
        })));
    }

    fn apply_scheme(&self, scheme: ColorScheme) {
        self.scheme.set(scheme);
        self.ui().apply_scheme(scheme);
    }

    fn apply_appearance(&self, density: Density, alternating_rows: bool) {
        self.density.set(density);
        self.alternating_rows.set(alternating_rows);
        self.ui()
            .apply_appearance(crate::preferences::density_index(density), alternating_rows);
    }

    fn apply_remove_confirmation(&self, confirmation: RemoveConfirmation) {
        self.remove_confirmation.set(confirmation);
        self.ui().set_remove_confirmation(confirmation);
    }

    pub(super) fn open_preferences(&self) {
        let panel = self.preferences.borrow().clone();
        if let Some(panel) = panel {
            self.preferences_generation
                .set(self.preferences_generation.get().wrapping_add(1));
            let current = (panel.current)();
            let ui = self.ui();
            ui.set_running_preferences(&current);
            ui.show_preferences(Dialog {
                draft: Draft::from(&current),
                ..Dialog::default()
            });
        }
    }

    pub(super) fn save_preferences(&self, draft: Draft) {
        let panel = self.preferences.borrow().clone();
        let Some(panel) = panel else { return };
        let old = self.ui();
        let preferences = match draft.validate(&(panel.current)().queue) {
            Ok(preferences) => preferences,
            Err(error) => {
                old.show_preferences_error(error, String::new());
                return;
            }
        };
        let (style, scheme, density, alternating_rows) = (
            preferences.style,
            preferences.color_scheme,
            preferences.density,
            preferences.alternating_rows,
        );
        let confirmation = RemoveConfirmation::from(&preferences.behaviour);
        let behaviour = preferences.behaviour.clone();
        // Check the new window can be shown before persisting a style we might not be able to use.
        let replacement = match self.replacement(style, scheme) {
            Ok(replacement) => replacement,
            Err(error) => {
                old.show_preferences_error(InputError::Save, error.to_string());
                return;
            }
        };
        if let Err(error) = (panel.save)(preferences.clone()) {
            if let Some(new) = replacement {
                // Slint releases the provisional window's keepalive even when hiding fails.
                let _ = new.hide();
            }
            old.show_preferences_error(InputError::Save, error);
            return;
        }
        if let Some(new) = replacement {
            old.close_preferences();
            self.scheme.set(scheme);
            // The new settings are already saved; Slint releases the retired window's keepalive on error.
            let _ = self.replace(style, new);
            self.apply_appearance(density, alternating_rows);
        } else {
            self.apply_scheme(scheme);
            self.apply_appearance(density, alternating_rows);
            old.set_running_preferences(&preferences);
            old.mark_preferences_clean();
        }
        self.apply_remove_confirmation(confirmation);
        self.apply_behaviour(behaviour);
    }

    pub(super) fn browse_preferences(&self) {
        let panel = self.preferences.borrow().clone();
        let Some(panel) = panel else { return };
        self.ui().set_preferences_browsing(true);
        let picked = (panel.browse)();
        let target = RcWeak::clone(&self.weak);
        let generation = self.preferences_generation.get();
        let task = slint::spawn_local(async move {
            let path = picked.await;
            if let Some(window) = target.upgrade()
                && window.preferences_generation.get() == generation
            {
                let ui = window.ui();
                if ui.preferences_dialog().is_some() {
                    ui.set_preferences_browsing(false);
                    if let Some(path) = path {
                        if let Some(text) = path.to_str() {
                            ui.set_preferences_folder(text);
                        } else {
                            ui.show_preferences_error(InputError::FolderEncoding, String::new());
                        }
                    }
                }
            }
        });
        if task.is_err() {
            let ui = self.ui();
            ui.set_preferences_browsing(false);
            ui.show_preferences_error(InputError::Browse, String::new());
        }
    }

    /// Replaces the callback for the toolbar's Add torrent file button.
    pub fn on_add(&self, callback: impl Fn() + 'static) {
        self.add.replace(Some(Rc::new(callback)));
    }

    pub(super) fn add_clicked(&self) {
        // The callback can re-enter the window, including replacing itself.
        let callback = self.add.borrow().clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    /// Replaces the callback for magnet links accepted by the dialog.
    pub fn on_add_magnets(&self, callback: impl Fn(Vec<Magnet>) + 'static) {
        self.add_magnets.replace(Some(Rc::new(callback)));
    }

    /// Registers how to add the peer addresses accepted by the dialog.
    pub fn on_add_peers(&self, callback: impl Fn(TorrentId, Vec<PeerAddr>) + 'static) {
        self.add_peers.replace(Some(Rc::new(callback)));
    }

    pub(super) fn capture_peer_target(&self) -> bool {
        let selection = self.selection.borrow();
        let targets: Vec<TorrentId> = self
            .shown
            .borrow()
            .iter()
            .filter(|row| selection.contains(row.torrent.status.id))
            .map(|row| row.torrent.status.id)
            .collect();
        let has_targets = !targets.is_empty();
        self.peer_targets.replace(targets);
        has_targets
    }

    pub(super) fn submit_peers(&self, text: &str) -> i32 {
        let mut peers = Vec::new();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(peer) = line.parse() else {
                return i32::try_from(index + 1).unwrap_or(i32::MAX);
            };
            peers.push(peer);
        }
        if peers.is_empty() {
            return -1;
        }
        let callback = self.add_peers.borrow().clone();
        let targets = self.peer_targets.take();
        if let Some(callback) = callback {
            for id in targets {
                callback(id, peers.clone());
            }
        }
        0
    }

    pub(super) fn submit_magnets(&self, text: &str) -> String {
        let magnets = match torrentide_core::parse_links(text) {
            Ok(magnets) => magnets,
            Err(error) => return error.to_string(),
        };
        self.ui().close_magnet_dialog();
        let callback = self.add_magnets.borrow().clone();
        if let Some(callback) = callback {
            callback(magnets);
        }
        String::new()
    }

    /// Replaces the callback for toolbar actions on eligible selected torrents in display order.
    pub fn on_action(&self, callback: impl Fn(Action, Vec<TorrentId>) + 'static) {
        self.action.replace(Some(Rc::new(callback)));
    }

    pub(super) fn action_clicked(&self, action: Action) {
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

    pub(super) fn sort_clicked(&self, id: &str) {
        let Some(column) = self.registry.iter().find(|column| column.id.as_str() == id) else {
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
        self.ui().set_sort(sort);

        self.render_filtered();
        if let Some(callback) = self.sort_changed.borrow().as_ref() {
            callback(sort.into());
        }
    }

    pub(super) fn row_clicked(&self, index: i32, mode: ClickMode) {
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        let shown = self.shown.borrow();
        let mut selection = self.selection.borrow_mut();
        selection.click(&shown_ids(&shown), index, mode);
        self.sync_rows(&shown, &selection);
    }

    pub(super) fn clear_selection(&self) {
        let mut selection = self.selection.borrow_mut();
        selection.clear();
        self.sync_rows(&self.shown.borrow(), &selection);
    }

    pub(super) fn navigate(&self, movement: Navigation, extend: bool) {
        let shown = self.shown.borrow();
        let mut selection = self.selection.borrow_mut();
        if let Some(index) = selection.navigate(&shown_ids(&shown), movement, extend) {
            self.sync_rows(&shown, &selection);
            if let Ok(index) = i32::try_from(index) {
                self.ui().reveal_row(index);
            }
        }
    }

    pub(super) fn row_menu_requested(&self, index: i32) {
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
        let mut selected_id = None;
        for (index, row) in shown.iter().enumerate() {
            let label = columns::torrent_label(&row.torrent);
            let selected = selection.contains(row.torrent.status.id);
            if selected {
                selected_count += 1;
                selected_id = Some(row.torrent.status.id);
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
                None => self.rows.push(Row {
                    cells: Rc::clone(&row.cells),
                    label: label.as_ref().into(),
                    selected,
                }),
            }
        }
        let details_target = selected_id.filter(|_| selected_count == 1);
        let selected_count = i32::try_from(selected_count).unwrap_or(i32::MAX);
        self.actions.set(Actions {
            can_pause,
            can_resume,
            selected_count,
        });
        self.ui().set_actions(can_pause, can_resume, selected_count);
        self.show_details_of(details_target);
    }

    /// Registers how the details pane reads a torrent's details and applies changes to it.
    ///
    /// `fetch` resolves to `None` when the details cannot be read; the pane then keeps showing
    /// the last ones.
    #[expect(
        clippy::too_many_arguments,
        reason = "wires every details-pane action callback in one call"
    )]
    pub fn configure_details<F>(
        &self,
        fetch: impl Fn(TorrentId) -> F + 'static,
        set_overrides: impl Fn(TorrentId, TorrentOverrides) + 'static,
        set_file_wanted: impl Fn(TorrentId, usize, bool) + 'static,
        set_files_wanted: impl Fn(TorrentId, Vec<(usize, bool)>) + 'static,
        set_file_download_first: impl Fn(TorrentId, usize, bool) + 'static,
        set_file_priorities: impl Fn(TorrentId, Vec<(usize, i32)>) + 'static,
        set_trackers: impl Fn(TorrentId, Vec<Url>) + 'static,
    ) where
        F: Future<Output = Option<TorrentDetails>> + 'static,
    {
        self.details.replace(Some(Rc::new(details::Panel {
            fetch: Box::new(move |id| Box::pin(fetch(id))),
            set_overrides: Box::new(set_overrides),
            set_file_wanted: Box::new(set_file_wanted),
            set_files_wanted: Box::new(set_files_wanted),
            set_file_download_first: Box::new(set_file_download_first),
            set_file_priorities: Box::new(set_file_priorities),
            set_trackers: Box::new(set_trackers),
        })));
        self.refresh_details();
    }

    pub(super) fn toggle_details(&self) {
        let visible = !self.details_visible.get();
        self.details_visible.set(visible);
        self.ui().set_details_visible(visible);
        if visible {
            // Reopening shows the saved options again rather than edits left when it was closed.
            self.options_for.set(None);
            self.ui().show_torrent_options(OptionsDraft::default());
            self.ui().show_trackers_input("");
            self.refresh_details();
        }
    }

    fn show_details_of(&self, target: Option<TorrentId>) {
        if self.details_target.replace(target) != target {
            self.options_for.set(None);
            self.last_details.replace(None);
            self.selected_files.borrow_mut().clear();
            self.file_anchor.set(None);
            let ui = self.ui();
            ui.set_general(&GeneralInfo::default());
            ui.set_details(&[], &[], &[], false);
            ui.show_torrent_options(OptionsDraft::default());
            ui.show_trackers_input("");
        }
        self.refresh_details();
    }

    fn refresh_details(&self) {
        if !self.details_visible.get() {
            return;
        }
        let Some(id) = self.details_target.get() else {
            return;
        };
        let Some(panel) = self.details.borrow().clone() else {
            return;
        };
        let details = (panel.fetch)(id);
        let target = RcWeak::clone(&self.weak);
        let task = slint::spawn_local(async move {
            let Some(details) = details.await else {
                return;
            };
            if let Some(window) = target.upgrade()
                && window.details_visible.get()
                && window.details_target.get() == Some(id)
            {
                window.render_details(id, &details);
            }
        });
        if let Err(error) = task {
            eprintln!("torrentide: could not refresh the torrent details: {error}");
        }
    }

    fn render_details(&self, id: TorrentId, details: &TorrentDetails) {
        self.last_details.replace(Some(details.clone()));
        let ui = self.ui();
        let torrent = self
            .all_torrents
            .borrow()
            .iter()
            .find(|torrent| torrent.status.id == id)
            .cloned();
        ui.set_general(&details::general_info(torrent.as_ref(), details));
        ui.set_details(
            &details::file_rows(
                &details.files,
                &self.selected_files.borrow(),
                self.file_sort.get(),
            ),
            &details::peer_rows(&details.peers),
            &details::tracker_rows(&details.trackers, SystemTime::now()),
            details.private,
        );
        if self.options_for.replace(Some(id)) != Some(id) {
            ui.show_torrent_options(OptionsDraft::from(&details.overrides));
            ui.show_trackers_input(&details::trackers_text(&details.trackers));
        }
    }

    fn rerender_files(&self) {
        let Some(details) = self.last_details.borrow().clone() else {
            return;
        };
        let ui = self.ui();
        ui.set_details(
            &details::file_rows(
                &details.files,
                &self.selected_files.borrow(),
                self.file_sort.get(),
            ),
            &details::peer_rows(&details.peers),
            &details::tracker_rows(&details.trackers, SystemTime::now()),
            details.private,
        );
    }

    /// Registers a callback invoked when the user asks to open a torrent's containing folder.
    pub fn on_open_folder(&self, callback: impl Fn(TorrentId) + 'static) {
        self.open_folder.replace(Some(Rc::new(callback)));
    }

    pub(super) fn open_folder_requested(&self) {
        let Some(id) = self.details_target.get() else {
            return;
        };
        let callback = self.open_folder.borrow().clone();
        if let Some(callback) = callback {
            callback(id);
        }
    }

    /// Registers a callback invoked when the user asks to move a torrent's data files.
    pub fn on_move_data(&self, callback: impl Fn(TorrentId) + 'static) {
        self.move_data.replace(Some(Rc::new(callback)));
    }

    pub(super) fn move_data_requested(&self) {
        let Some(id) = self.details_target.get() else {
            return;
        };
        let callback = self.move_data.borrow().clone();
        if let Some(callback) = callback {
            callback(id);
        }
    }

    /// Registers a callback invoked when the user asks to re-announce one or all trackers.
    pub fn on_reannounce(&self, callback: impl Fn(TorrentId, Option<Url>) + 'static) {
        self.reannounce.replace(Some(Rc::new(callback)));
    }

    pub(super) fn reannounce_requested(&self, url: &str) {
        let Some(id) = self.details_target.get() else {
            return;
        };
        let tracker = if url.is_empty() {
            None
        } else {
            match url.parse() {
                Ok(parsed) => Some(parsed),
                Err(_) => return,
            }
        };
        let callback = self.reannounce.borrow().clone();
        if let Some(callback) = callback {
            callback(id, tracker);
        }
    }

    pub(super) fn copy_info_hash_requested(&self) {
        let Some(id) = self.details_target.get() else {
            return;
        };
        self.ui().copy_to_clipboard(&id.to_string());
    }

    pub(super) fn copy_magnet_requested(&self) {
        let Some(id) = self.details_target.get() else {
            return;
        };
        let name = self
            .all_torrents
            .borrow()
            .iter()
            .find(|torrent| torrent.status.id == id)
            .and_then(|torrent| torrent.status.name.clone());
        let Some(panel) = self.details.borrow().clone() else {
            let uri = torrentide_core::magnet_uri(id, name.as_deref(), &[]);
            self.ui().copy_to_clipboard(&uri);
            return;
        };
        let details = (panel.fetch)(id);
        let target = RcWeak::clone(&self.weak);
        let _ = slint::spawn_local(async move {
            let trackers: Vec<Url> = details
                .await
                .map_or_default(|details| details.trackers.into_iter().map(|t| t.url).collect());
            if let Some(window) = target.upgrade() {
                let uri = torrentide_core::magnet_uri(id, name.as_deref(), &trackers);
                window.ui().copy_to_clipboard(&uri);
            }
        });
    }

    pub(super) fn toggle_sidebar(&self) {
        let visible = !self.sidebar_visible.get();
        self.sidebar_visible.set(visible);
        self.ui().set_sidebar_visible(visible);
    }

    pub(super) fn set_filter_state(&self, index: i32) {
        let state = StateFilter::from_index(index);
        if self.filter.borrow().state != state {
            self.filter.borrow_mut().state = state;
            self.ui().set_filter_state(state as i32);
            self.render_filtered();
        }
    }

    pub(super) fn set_filter_query(&self, query: &str) {
        if self.filter.borrow().query != query {
            query.clone_into(&mut self.filter.borrow_mut().query);
            self.render_filtered();
        }
    }

    pub(super) fn apply_torrent_options(&self, draft: &OptionsDraft) {
        // Until the shown torrent's options are loaded, the draft belongs to no torrent.
        let Some(id) = self
            .details_target
            .get()
            .filter(|id| self.options_for.get() == Some(*id))
        else {
            return;
        };
        let Some(panel) = self.details.borrow().clone() else {
            return;
        };
        match draft.validate() {
            Ok(overrides) => {
                let ui = self.ui();
                ui.set_torrent_options_error(None);
                ui.mark_options_clean();
                (panel.set_overrides)(id, overrides);
            }
            Err(error) => self.ui().set_torrent_options_error(Some(error)),
        }
    }

    pub(super) fn file_row_clicked(&self, index: i32, mode: ClickMode) {
        let Ok(file_index) = usize::try_from(index) else {
            return;
        };
        let ordered: Vec<usize> = self
            .last_details
            .borrow()
            .as_ref()
            .map_or_default(|details| {
                details::sorted_files(&details.files, self.file_sort.get())
                    .into_iter()
                    .map(|file| file.index)
                    .collect()
            });
        let mut selected = self.selected_files.borrow_mut();
        match mode {
            ClickMode::Replace => {
                selected.clear();
                selected.insert(file_index);
                self.file_anchor.set(Some(file_index));
            }
            ClickMode::Toggle => {
                if !selected.remove(&file_index) {
                    selected.insert(file_index);
                }
                self.file_anchor.set(Some(file_index));
            }
            ClickMode::Extend => {
                selected.clear();
                let anchor = self.file_anchor.get().unwrap_or(file_index);
                if let (Some(a), Some(b)) = (
                    ordered.iter().position(|&i| i == anchor),
                    ordered.iter().position(|&i| i == file_index),
                ) {
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    for &item in &ordered[lo..=hi] {
                        selected.insert(item);
                    }
                } else {
                    selected.insert(file_index);
                }
            }
        }
        drop(selected);
        self.rerender_files();
    }

    pub(super) fn file_sort_clicked(&self, column: &str) {
        let Some(column) = details::FileSortColumn::from_id(column) else {
            return;
        };
        let mut sort = self.file_sort.get();
        sort.toggle(column);
        self.file_sort.set(sort);
        let col_id = match sort.column {
            details::FileSortColumn::Name => "name",
            details::FileSortColumn::Size => "size",
            details::FileSortColumn::Progress => "progress",
            details::FileSortColumn::Priority => "priority",
        };
        self.ui()
            .set_file_sort(col_id, sort.direction == SortDirection::Ascending);
        self.rerender_files();
    }

    pub(super) fn files_wanted_requested(&self, wanted: bool) {
        let Some(id) = self.details_target.get() else {
            return;
        };
        let Some(panel) = self.details.borrow().clone() else {
            return;
        };
        let updates: Vec<(usize, bool)> = self
            .selected_files
            .borrow()
            .iter()
            .map(|&index| (index, wanted))
            .collect();
        if !updates.is_empty() {
            (panel.set_files_wanted)(id, updates);
        }
    }

    pub(super) fn files_priority_requested(&self, priority: i32) {
        let Some(id) = self.details_target.get() else {
            return;
        };
        let Some(panel) = self.details.borrow().clone() else {
            return;
        };
        let updates: Vec<(usize, i32)> = self
            .selected_files
            .borrow()
            .iter()
            .map(|&index| (index, priority))
            .collect();
        if !updates.is_empty() {
            (panel.set_file_priorities)(id, updates);
        }
    }

    pub(super) fn files_priority_delta_requested(&self, delta: i32) {
        let Some(id) = self.details_target.get() else {
            return;
        };
        let Some(panel) = self.details.borrow().clone() else {
            return;
        };
        let selected = self.selected_files.borrow();
        let updates: Vec<(usize, i32)> =
            self.last_details
                .borrow()
                .as_ref()
                .map_or_default(|details| {
                    details
                        .files
                        .iter()
                        .filter(|file| selected.contains(&file.index))
                        .map(|file| (file.index, file.priority.saturating_add(delta)))
                        .collect()
                });
        if !updates.is_empty() {
            (panel.set_file_priorities)(id, updates);
        }
    }

    pub(super) fn files_auto_decreasing_requested(&self) {
        let Some(id) = self.details_target.get() else {
            return;
        };
        let Some(panel) = self.details.borrow().clone() else {
            return;
        };
        let selected = self.selected_files.borrow();
        let ordered: Vec<usize> = self
            .last_details
            .borrow()
            .as_ref()
            .map_or_default(|details| {
                details::sorted_files(&details.files, self.file_sort.get())
                    .into_iter()
                    .filter(|file| selected.contains(&file.index))
                    .map(|file| file.index)
                    .collect()
            });
        let count = i32::try_from(ordered.len()).unwrap_or(i32::MAX);
        let updates: Vec<(usize, i32)> = ordered
            .into_iter()
            .enumerate()
            .map(|(pos, index)| {
                let offset = i32::try_from(pos).unwrap_or(i32::MAX);
                (index, count.saturating_sub(offset))
            })
            .collect();
        if !updates.is_empty() {
            (panel.set_file_priorities)(id, updates);
        }
    }

    pub(super) fn file_toggled(&self, index: i32, wanted: bool) {
        self.change_file(index, |panel, id, index| {
            (panel.set_file_wanted)(id, index, wanted);
        });
    }

    pub(super) fn file_first_toggled(&self, index: i32, first: bool) {
        self.change_file(index, |panel, id, index| {
            (panel.set_file_download_first)(id, index, first);
        });
    }

    fn change_file(&self, index: i32, change: impl FnOnce(&details::Panel, TorrentId, usize)) {
        let (Some(id), Ok(index)) = (self.details_target.get(), usize::try_from(index)) else {
            return;
        };
        let Some(panel) = self.details.borrow().clone() else {
            return;
        };
        change(&panel, id, index);
    }

    /// Replaces the shown torrent's trackers with those in `text`, one URL per line, and
    /// returns why it cannot, if so.
    pub(super) fn apply_trackers(&self, text: &str) -> String {
        let Some(id) = self
            .details_target
            .get()
            .filter(|id| self.options_for.get() == Some(*id))
        else {
            return String::new();
        };
        let trackers = match torrentide_core::parse_trackers(text) {
            Ok(trackers) => trackers,
            Err(error) => return error.to_string(),
        };
        if let Some(panel) = self.details.borrow().clone() {
            (panel.set_trackers)(id, trackers);
        }
        String::new()
    }

    /// Returns a handle for closing this window from another thread.
    #[must_use]
    pub fn closer(&self) -> Closer {
        Closer(self.target)
    }

    /// Returns a handle for reporting action failures from another thread.
    #[must_use]
    pub fn notifier(&self) -> Notifier {
        Notifier(self.target)
    }

    /// Returns a callback that queues window activation on the event-loop thread.
    pub fn activator(&self) -> impl Fn() -> bool + Send + Sync + use<> {
        let target = self.target;
        move || {
            if let Err(error) = target.queue(|window| {
                if let Err(error) = window.set_window_visible(true) {
                    eprintln!("torrentide: could not show the window: {error}");
                    return;
                }
                window.ui().activate();
            }) {
                eprintln!("torrentide: could not queue window activation: {error}");
            }
            true
        }
    }

    pub(super) fn set_failure(&self, failure: Option<(Failure, String)>) {
        self.failure.replace(failure);
        self.render_failure(&*self.ui());
    }

    fn render_failure(&self, ui: &dyn Ui) {
        ui.set_failure(
            self.failure
                .borrow()
                .as_ref()
                .map(|(kind, detail)| (*kind, detail.as_str())),
        );
    }

    /// Returns a handle for driving this window from another thread.
    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub fn driver(&self) -> Driver {
        Driver(self.target)
    }

    /// Returns the displayed cell texts in row and visible column order.
    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub fn cell_texts(&self) -> Vec<Vec<String>> {
        self.ui().cell_texts()
    }

    /// Displays torrents in the current sort order, updating only cells whose display changes.
    ///
    /// Keeps snapshot order for equal keys or if the sort column is not registered.
    /// Preserves selection for torrents still present.
    pub fn show_torrents(&self, torrents: &[Torrent]) {
        self.all_torrents.replace(torrents.to_vec());
        self.sync_totals(status_totals(torrents));
        self.ui().set_filter_counts(StateCounts::of(torrents));
        self.render_filtered();
    }

    fn render_filtered(&self) {
        let all = self.all_torrents.borrow();
        let filter = self.filter.borrow();
        let torrents: Vec<_> = all
            .iter()
            .filter(|torrent| filter.matches(torrent))
            .cloned()
            .collect();
        drop(filter);
        drop(all);

        let mut shown = self.shown.borrow_mut();
        while shown.len() > torrents.len() {
            self.rows.remove(shown.len() - 1);
            shown.pop();
        }

        let mut text = String::new();
        for (position, torrent) in self.sorted(&torrents).into_iter().enumerate() {
            if let Some(row) = shown.get_mut(position) {
                if row.torrent == *torrent {
                    continue;
                }
                for (index, column) in self.columns.borrow().iter().enumerate() {
                    let value = (column.value)(torrent);
                    let fraction = format_cell(&value, &mut text);
                    let queued = matches!(value, CellValue::State(Activity::Queued));
                    if row.cells.row_data(index).is_some_and(|cell| {
                        cell.text.as_str() != text
                            || cell.fraction.to_bits() != fraction.to_bits()
                            || cell.queued != queued
                    }) {
                        row.cells
                            .set_row_data(index, make_cell(&text, fraction, queued));
                    }
                }
                row.torrent.clone_from(torrent);
                continue;
            }

            let values = self.cells_for(torrent, &mut text);
            shown.push(ShownRow {
                torrent: torrent.clone(),
                cells: Rc::new(VecModel::from(values)),
            });
        }

        let mut selection = self.selection.borrow_mut();
        selection.retain(&shown_ids(&shown));
        self.sync_rows(&shown, &selection);
    }

    fn cells_for(&self, torrent: &Torrent, text: &mut String) -> Vec<Cell> {
        self.columns
            .borrow()
            .iter()
            .map(|column| {
                let value = (column.value)(torrent);
                let fraction = format_cell(&value, text);
                make_cell(
                    text,
                    fraction,
                    matches!(value, CellValue::State(Activity::Queued)),
                )
            })
            .collect()
    }

    fn sync_totals(&self, totals: StatusTotals) {
        let previous = self.totals.replace(Some(totals));
        let ui = self.ui();
        if previous.is_none_or(|old| totals.count != old.count) {
            ui.set_count(totals.count.to_string());
        }
        if previous.is_none_or(|old| totals.download_rate != old.download_rate) {
            ui.set_download(Rate(totals.download_rate).to_string());
        }
        if previous.is_none_or(|old| totals.upload_rate != old.upload_rate) {
            ui.set_upload(Rate(totals.upload_rate).to_string());
        }
    }

    fn sorted<'a>(&self, torrents: &'a [Torrent]) -> Vec<&'a Torrent> {
        let sort = self.sort.get();
        let Some(column) = self.registry.iter().find(|column| column.id == sort.column) else {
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

    /// Runs the event loop, showing the window unless it starts in the tray.
    ///
    /// # Errors
    ///
    /// Returns [`RunError`] if showing the window or running its event loop fails.
    pub fn run(&self) -> Result<(), RunError> {
        let start_minimized = self.behaviour.borrow().start_minimized;
        if !(start_minimized && self.tray_enabled())
            && let Err(error) = self.set_window_visible(true)
        {
            // A failed show can still acquire the event-loop keepalive.
            let _ = self.ui().hide();
            return Err(error.into());
        }
        let result = slint::run_event_loop_until_quit();
        let hide = self.ui().hide();
        result?;
        hide?;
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

fn visible_columns(registry: &[Column], layout: &TableLayout) -> (Vec<ColumnSpec>, Vec<Column>) {
    layout
        .columns
        .iter()
        .filter(|entry| entry.visible)
        .filter_map(|entry| {
            let column = *registry.iter().find(|column| column.id == entry.id)?;
            let spec = ColumnSpec {
                id: column.id.as_str(),
                width: entry.width,
                align: column.align,
                kind: column.kind,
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

fn make_cell(text: &str, fraction: f32, queued: bool) -> Cell {
    Cell {
        text: text.into(),
        fraction,
        queued,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use slint::SharedString;
    use torrentide_core::{RemoveMode, ShareRatio, TorrentState, TorrentStatus};

    use super::*;
    use crate::columns::ColumnLayout;

    fn window(columns: Vec<Column>) -> Rc<Window> {
        window_with_sort(columns, None)
    }

    fn window_with_sort(columns: Vec<Column>, saved: Option<&TableSort>) -> Rc<Window> {
        i_slint_backend_testing::init_no_event_loop();
        let table = Table {
            sort: saved.cloned(),
            ..Table::default()
        };
        Window::new(columns, Some(&table), WidgetStyle::Fluent)
            .expect("create the window with the testing backend")
    }

    fn show(window: &Window) {
        window
            .ui()
            .show()
            .expect("lay out the window before querying it");
    }

    fn header(window: &Window, label: &str) -> ElementHandle {
        window
            .ui()
            .query()
            .match_accessible_label(label)
            .find_first()
            .expect("column header has the requested accessible label")
    }

    fn sort_state(header: &ElementHandle) -> SharedString {
        header
            .accessible_description()
            .expect("column header is still in the window")
    }

    fn headers(window: &Window) -> Vec<SharedString> {
        show(window);
        let mut headers = window
            .ui()
            .query()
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
                session_downloaded: 0,
                connected_seeds: 0,
                connected_peers: 0,
            },
            uploaded: 2560,
            ratio: ShareRatio::new(2560, 2048),
            seeding_time: std::time::Duration::from_secs(90),
            queue_position: 0,
            added_at: 0,
            completed_at: None,
        }
    }

    #[test]
    fn status_totals_are_zero_for_an_empty_snapshot() {
        let totals = status_totals(&[]);
        assert_eq!(totals.count, 0);
        assert_eq!(totals.download_rate, 0);
        assert_eq!(totals.upload_rate, 0);
    }

    #[test]
    fn status_totals_sum_rates_across_the_snapshot() {
        let alpha = torrent("alpha");
        let mut beta = torrent("beta");
        beta.status.download_rate = 512;
        beta.status.upload_rate = 768;

        let totals = status_totals(&[alpha, beta]);
        assert_eq!(totals.count, 2);
        assert_eq!(totals.download_rate, 4608);
        assert_eq!(totals.upload_rate, 1024);
    }

    #[test]
    fn status_rate_formats_zero_without_blanking_it() {
        assert_eq!(Rate(0).to_string(), "0 B/s");
    }

    fn displayed_row(window: &Window, index: usize) -> Row {
        window
            .rows
            .row_data(index)
            .expect("the row is present in the window model")
    }

    fn names(window: &Window) -> Vec<String> {
        window
            .cell_texts()
            .into_iter()
            .map(|mut row| row.remove(1))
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
        window.ui().selected_rows()
    }

    fn find_button(window: &Window, label: &str) -> Option<ElementHandle> {
        find_labelled(&*window.ui(), AccessibleRole::Button, label)
    }

    fn button(window: &Window, label: &str) -> ElementHandle {
        find_button(window, label).expect("button has the requested accessible label")
    }

    fn header_point(
        window: &Window,
        label: &str,
        from_right: Option<f32>,
    ) -> slint::LogicalPosition {
        let header = header(window, label);
        let origin = header.absolute_position();
        let size = header.size();
        slint::LogicalPosition::new(
            origin.x + from_right.map_or(size.width / 2.0, |inset| size.width - inset),
            origin.y + size.height / 2.0,
        )
    }

    fn drag_header(
        window: &Window,
        start: slint::LogicalPosition,
        end: slint::LogicalPosition,
        during: impl FnOnce(),
    ) {
        let ui = window.ui();
        let window = ui.window();
        window.dispatch_event(WindowEvent::PointerPressed {
            position: start,
            button: PointerEventButton::Left,
        });
        window.dispatch_event(WindowEvent::PointerMoved { position: end });
        during();
        window.dispatch_event(WindowEvent::PointerReleased {
            position: end,
            button: PointerEventButton::Left,
        });
    }

    fn click_header_item(window: &Window, item: &str) {
        header(window, "Name").mock_single_click(PointerEventButton::Right);
        window
            .ui()
            .query()
            .match_id("MenuItemBase::label")
            .match_accessible_label(item)
            .find_first()
            .expect("header menu item")
            .mock_single_click(PointerEventButton::Left);
    }

    fn with_modifiers(window: &Window, modifiers: &[Key], action: impl FnOnce(&slint::Window)) {
        let ui = window.ui();
        for &modifier in modifiers {
            ui.window().dispatch_event(WindowEvent::KeyPressed {
                text: modifier.into(),
            });
        }
        action(ui.window());
        for &modifier in modifiers.iter().rev() {
            ui.window().dispatch_event(WindowEvent::KeyReleased {
                text: modifier.into(),
            });
        }
    }

    fn press(window: &Window, modifiers: &[Key], key: impl Into<SharedString>) {
        let key = key.into();
        with_modifiers(window, modifiers, |window| {
            window.dispatch_event(WindowEvent::KeyPressed { text: key.clone() });
            window.dispatch_event(WindowEvent::KeyReleased { text: key });
        });
    }

    fn click_empty_table(window: &Window, modifiers: &[Key], button: PointerEventButton) {
        let ui = window.ui();
        let list = ui
            .query()
            .match_accessible_role(AccessibleRole::List)
            .find_first()
            .expect("torrent list");
        let final_row =
            find_labelled(&*ui, AccessibleRole::ListItem, "Charlie").expect("last torrent row");
        let rows_end = final_row.absolute_position().y + final_row.size().height;
        let list_end = list.absolute_position().y + list.size().height;
        assert!(rows_end < list_end, "table has space below its final row");
        let position = slint::LogicalPosition::new(
            list.absolute_position().x + list.size().width / 2.0,
            f32::midpoint(rows_end, list_end),
        );
        with_modifiers(window, modifiers, |window| {
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
        });
    }

    fn window_with_selection() -> Rc<Window> {
        let window = window(columns::builtin());
        let [charlie, mut alpha, bravo] = varied_sizes();
        alpha.status.state = TorrentState::Paused;
        window.show_torrents(&[charlie, alpha, bravo]);
        show(&window);
        press(&window, &[Key::Control], "a");
        assert_eq!(selected_labels(&window), ["Alpha", "Bravo", "Charlie"]);
        window
    }

    #[test]
    fn clicking_empty_table_clears_selection() {
        let window = window_with_selection();
        for label in ["Pause", "Resume", "Remove"] {
            assert_eq!(button(&window, label).accessible_enabled(), Some(true));
        }

        click_empty_table(&window, &[], PointerEventButton::Left);

        assert_eq!(selected_labels(&window), [] as [String; 0]);
        for label in ["Pause", "Resume", "Remove"] {
            assert_eq!(button(&window, label).accessible_enabled(), Some(false));
        }
        let count = find_labelled(&*window.ui(), AccessibleRole::Text, "Torrent count")
            .expect("status bar torrent count");
        assert_eq!(count.accessible_value().as_deref(), Some("3"));
    }

    #[test]
    fn ctrl_clicking_empty_table_keeps_selection() {
        let window = window_with_selection();
        click_empty_table(&window, &[Key::Control], PointerEventButton::Left);
        assert_eq!(selected_labels(&window), ["Alpha", "Bravo", "Charlie"]);
    }

    #[test]
    fn right_clicking_empty_table_clears_selection_without_opening_a_menu() {
        let window = window_with_selection();
        click_empty_table(&window, &[], PointerEventButton::Right);
        assert_eq!(selected_labels(&window), [] as [String; 0]);
        assert!(
            window
                .ui()
                .query()
                .match_id("MenuItemBase::label")
                .find_first()
                .is_none(),
            "an empty-table click must not open the row menu"
        );
    }

    #[test]
    fn escape_clears_table_selection() {
        let window = window_with_selection();
        press(&window, &[], Key::Escape);
        assert_eq!(selected_labels(&window), [] as [String; 0]);
    }

    #[test]
    fn escape_closes_dialogs_and_keeps_table_selection() {
        let window = window_with_selection();
        press(&window, &[Key::Control, Key::Shift], "O");
        let magnet_entry = || find_labelled(&*window.ui(), AccessibleRole::TextInput, MAGNET_ENTRY);
        assert!(magnet_entry().is_some());
        press(&window, &[], Key::Escape);
        assert!(magnet_entry().is_none());
        assert_eq!(selected_labels(&window), ["Alpha", "Bravo", "Charlie"]);

        window.configure_preferences(
            &preferences_fixture(),
            preferences_fixture,
            |_| panic!("unexpected Save"),
            || std::future::ready(None),
        );
        button(&window, "Preferences…").invoke_accessible_default_action();
        assert!(window.ui().preferences_dialog().is_some());
        press(&window, &[], Key::Escape);
        assert!(window.ui().preferences_dialog().is_none());
        assert_eq!(selected_labels(&window), ["Alpha", "Bravo", "Charlie"]);

        press(&window, &[], Key::Delete);
        assert!(find_button(&window, "Keep Files").is_some());
        press(&window, &[], Key::Escape);
        assert!(find_button(&window, "Keep Files").is_none());
        assert_eq!(selected_labels(&window), ["Alpha", "Bravo", "Charlie"]);
    }

    #[test]
    fn header_edge_drag_changes_width_and_saves_once_on_release() {
        let window = window(columns::builtin());
        show(&window);
        let changes = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&changes);
        window.on_columns_changed(move |layout| recorded.borrow_mut().push(layout));
        let start = header_point(&window, "Name", Some(3.0));
        let end = slint::LogicalPosition::new(start.x + 47.0, start.y);
        let size_before = header_point(&window, "Size", None).x;
        drag_header(&window, start, end, || {
            assert_eq!(
                header_point(&window, "Size", None).x.to_bits(),
                (size_before + 47.0).to_bits()
            );
            assert!(changes.borrow().is_empty());
        });
        assert_eq!(changes.borrow().len(), 1);
        assert_eq!(changes.borrow()[0][1].width.to_bits(), 347.0_f32.to_bits());
        let start = header_point(&window, "Name", Some(3.0));
        drag_header(
            &window,
            start,
            slint::LogicalPosition::new(0.0, start.y),
            || {},
        );
        assert_eq!(changes.borrow().len(), 2);
        assert_eq!(
            header(&window, "Name").size().width.to_bits(),
            f32::from(columns::builtin()[1].min_width).to_bits()
        );
    }

    #[test]
    fn header_menu_hides_and_shows_rendered_cells() {
        let window = window(columns::builtin());
        window.show_torrents(&[torrent("Alpha")]);
        show(&window);
        let original = window.cell_texts();
        click_header_item(&window, "✓  Size");
        assert_eq!(window.cell_texts()[0].len(), original[0].len() - 1);
        assert_eq!(window.cell_texts()[0][2], original[0][3]);
        click_header_item(&window, "Size");
        assert_eq!(window.cell_texts(), original);
    }

    #[test]
    fn dragging_a_header_reorders_cells_without_sorting() {
        let window = window(columns::builtin());
        window.show_torrents(&varied_sizes());
        show(&window);
        let original = window.cell_texts();
        drag_header(
            &window,
            header_point(&window, "Name", None),
            header_point(&window, "Size", None),
            || {},
        );
        assert_eq!(
            window.cell_texts()[0][1..3],
            [original[0][2].clone(), original[0][1].clone()]
        );
        assert_eq!(sort_state(&header(&window, "Name")), "Sorted ascending");
        assert_eq!(window.cell_texts()[1][2], original[1][1]);
    }

    #[test]
    fn resetting_columns_restores_defaults_without_changing_sort() {
        let window = window(columns::builtin());
        window.show_torrents(&varied_sizes());
        show(&window);
        header(&window, "Size").invoke_accessible_default_action();
        let original = window.cell_texts();
        window.resize_column("name", 350.0, true);
        window.drop_column("name", 360.0);
        click_header_item(&window, "✓  Size");
        let saved = Rc::new(RefCell::new(None));
        let recorded = Rc::clone(&saved);
        window.on_columns_changed(move |layout| *recorded.borrow_mut() = Some(layout));
        click_header_item(&window, "Reset columns");
        assert_eq!(window.cell_texts(), original);
        assert_eq!(
            header(&window, "Name").size().width.to_bits(),
            300.0_f32.to_bits()
        );
        assert_eq!(sort_state(&header(&window, "Size")), "Sorted ascending");
        assert_eq!(*saved.borrow(), Some(vec![]));
    }

    #[test]
    fn table_keys_navigate_extend_select_all_and_confirm_removal() {
        let window = window(columns::builtin());
        window.show_torrents(&varied_sizes());
        show(&window);
        press(&window, &[], Key::DownArrow);
        assert_eq!(selected_labels(&window), ["Alpha"]);
        press(&window, &[], Key::DownArrow);
        assert_eq!(selected_labels(&window), ["Bravo"]);
        press(&window, &[Key::Shift], Key::UpArrow);
        assert_eq!(selected_labels(&window), ["Alpha", "Bravo"]);
        press(&window, &[], Key::End);
        assert_eq!(selected_labels(&window), ["Charlie"]);
        press(&window, &[], Key::Home);
        assert_eq!(selected_labels(&window), ["Alpha"]);
        press(&window, &[Key::Control], "a");
        assert_eq!(selected_labels(&window), ["Alpha", "Bravo", "Charlie"]);
        let count = Rc::new(ValueCell::new(0));
        let recorded = Rc::clone(&count);
        window.on_action(move |action, ids| {
            assert_eq!(action, Action::Remove(RemoveMode::KeepFiles));
            recorded.set(ids.len());
        });
        press(&window, &[], Key::Delete);
        assert_eq!(count.get(), 0);
        press(&window, &[], Key::DownArrow);
        assert_eq!(selected_labels(&window), ["Alpha", "Bravo", "Charlie"]);
        button(&window, "Keep Files").invoke_accessible_default_action();
        assert_eq!(count.get(), 3);
    }

    #[test]
    fn table_navigation_scrolls_the_selected_row_into_view() {
        let window = window(columns::builtin());
        let rows: Vec<_> = (0_u8..100)
            .map(|index| {
                let mut row = torrent(&format!("Row {index:02}"));
                row.status.id = TorrentId::from_info_hash([index; 20]);
                row
            })
            .collect();
        window.show_torrents(&rows);
        show(&window);
        let last = || find_labelled(&*window.ui(), AccessibleRole::ListItem, "Row 99");
        assert!(last().is_none());
        press(&window, &[], Key::PageDown);
        assert_eq!(selected_labels(&window), ["Row 00"]);
        press(&window, &[], Key::PageDown);
        assert_ne!(selected_labels(&window), ["Row 00"]);
        press(&window, &[], Key::End);
        assert_eq!(selected_labels(&window), ["Row 99"]);
        assert!(last().is_some());
        press(&window, &[], Key::Home);
        assert!(last().is_none());
    }

    #[test]
    fn add_shortcuts_work_outside_dialogs_and_leave_editor_keys_alone() {
        let window = window(columns::builtin());
        window.show_torrents(&varied_sizes());
        show(&window);
        press(&window, &[], Key::DownArrow);
        let count = Rc::new(ValueCell::new(0));
        let recorded = Rc::clone(&count);
        window.on_add(move || recorded.set(recorded.get() + 1));
        press(&window, &[Key::Control], "o");
        assert_eq!(count.get(), 1);
        press(&window, &[Key::Control, Key::Shift], "O");
        assert!(find_labelled(&*window.ui(), AccessibleRole::TextInput, "Magnet links").is_some());
        press(&window, &[Key::Control], "o");
        press(&window, &[Key::Control], "a");
        press(&window, &[], Key::DownArrow);
        press(&window, &[], Key::Delete);
        assert_eq!(count.get(), 1);
        assert_eq!(selected_labels(&window), ["Alpha"]);
        assert!(find_button(&window, "Keep Files").is_none());
        button(&window, "Cancel").invoke_accessible_default_action();
        assert!(find_labelled(&*window.ui(), AccessibleRole::TextInput, "Magnet links").is_none());
        let preferences = preferences_fixture();
        window.configure_preferences(
            &preferences,
            preferences_fixture,
            |_| panic!("unexpected Save"),
            || std::future::ready(None),
        );
        button(&window, "Preferences…").invoke_accessible_default_action();
        assert!(window.ui().preferences_dialog().is_some());
        press(&window, &[Key::Control], "o");
        press(&window, &[], Key::End);
        assert_eq!(count.get(), 1);
        assert_eq!(selected_labels(&window), ["Alpha"]);
    }

    #[test]
    fn layout_selection_and_anchor_survive_a_style_swap() {
        let window = window(columns::builtin());
        window.show_torrents(&varied_sizes());
        show(&window);
        window.resize_column("name", 375.0, true);
        window.toggle_column("size");
        window.drop_column("name", 390.0);
        let before = window.cell_texts();
        press(&window, &[], Key::DownArrow);
        press(&window, &[], Key::DownArrow);
        window.set_style(WidgetStyle::Material).unwrap();
        assert_eq!(window.cell_texts(), before);
        assert_eq!(
            header(&window, "Name").size().width.to_bits(),
            375.0_f32.to_bits()
        );
        assert_eq!(selected_labels(&window), ["Bravo"]);
        press(&window, &[Key::Shift], Key::DownArrow);
        assert_eq!(selected_labels(&window), ["Bravo", "Charlie"]);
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
        window.ui().invoke_row_clicked(0, false, false);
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
        window.ui().invoke_row_clicked(0, false, false);
        window.ui().invoke_row_clicked(1, true, false);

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
        window.ui().invoke_row_clicked(0, false, false);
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
        window.ui().invoke_row_clicked(0, false, false);
        window.ui().invoke_row_clicked(1, true, false);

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
        window.ui().invoke_row_clicked(0, false, false);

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
        window.ui().invoke_row_clicked(0, false, false);
        window.on_action(|action, ids| panic!("unexpected action {action:?} for {ids:?}"));

        button(&window, "Remove").invoke_accessible_default_action();
        button(&window, "Cancel").invoke_accessible_default_action();
        assert!(find_button(&window, "Cancel").is_none());
    }

    #[test]
    fn window_shows_column_headers_in_order() {
        assert_eq!(
            headers(&window(columns::builtin())),
            ["#", "Name", "Size", "Progress", "Down", "Up", "State"],
            "column headers should appear in left-to-right order"
        );
    }

    #[test]
    fn window_hides_columns_and_labels_custom_columns_by_id() {
        let mut columns = columns::builtin();
        columns[3].default_visible = false;
        columns[2].id = ColumnId::new("custom-size");
        assert_eq!(
            headers(&window(columns)),
            ["#", "Name", "custom-size", "Down", "Up", "State"]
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
                width: 90.0,
                visible: true,
            },
        );
        assert_eq!(
            visible_columns(&columns, &layout)
                .0
                .iter()
                .map(|spec| spec.id)
                .collect::<Vec<_>>(),
            [
                "queue_position",
                "name",
                "size",
                "progress",
                "download_rate",
                "upload_rate",
                "state"
            ]
        );
    }

    #[test]
    fn window_shows_formatted_cells_in_name_order() {
        let mut columns = columns::builtin();
        for column in &mut columns {
            if matches!(column.id, ColumnId::RATIO | ColumnId::SEEDING_TIME) {
                column.default_visible = true;
            }
        }
        let window = window(columns);
        assert_eq!(
            headers(&window),
            [
                "#",
                "Name",
                "Size",
                "Progress",
                "Down",
                "Up",
                "Ratio",
                "Seeding time",
                "State"
            ]
        );
        let mut complete = torrent("Complete");
        complete.status.done = 4096;
        window.show_torrents(&[torrent("In progress"), complete]);

        let texts = window.cell_texts();
        assert_eq!(
            texts[1],
            [
                "1",
                "In progress",
                "2.0 KiB",
                "50.0%",
                "4.0 KiB/s",
                "256 B/s",
                "1.25",
                "1m 30s",
                "Downloading"
            ]
        );
        assert_eq!(texts[0][1], "Complete");
        assert_eq!(
            displayed_row(&window, 0)
                .cells
                .row_data(3)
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

        window.ui().invoke_row_clicked(0, false, false);
        assert_eq!(selected_labels(&window), ["Alpha"]);
        window.ui().invoke_row_clicked(2, true, false);
        assert_eq!(selected_labels(&window), ["Alpha", "Charlie"]);
        window.ui().invoke_row_clicked(1, true, true);
        assert_eq!(selected_labels(&window), ["Bravo", "Charlie"]);
        window.ui().invoke_row_clicked(0, false, false);
        assert_eq!(selected_labels(&window), ["Alpha"]);
    }

    #[test]
    fn selection_and_anchor_follow_torrents_when_sorting() {
        let window = window(columns::builtin());
        window.show_torrents(&varied_sizes());
        window.ui().invoke_row_clicked(0, false, false);
        show(&window);

        header(&window, "Size").mock_single_click(PointerEventButton::Left);
        assert_eq!(names(&window), ["Bravo", "Charlie", "Alpha"]);
        assert_eq!(selected_labels(&window), ["Alpha"]);

        window.ui().invoke_row_clicked(1, false, true);
        assert_eq!(selected_labels(&window), ["Charlie", "Alpha"]);
    }

    #[test]
    fn removed_torrent_is_not_selected_when_it_returns() {
        let window = window(columns::builtin());
        let torrents = varied_sizes();
        window.show_torrents(&torrents);
        window.ui().invoke_row_clicked(2, false, false);
        window.ui().invoke_row_clicked(1, true, false);
        assert_eq!(selected_labels(&window), ["Bravo", "Charlie"]);

        window.show_torrents(&torrents[..2]);
        assert_eq!(selected_labels(&window), ["Charlie"]);
        window.show_torrents(&torrents);
        assert_eq!(selected_labels(&window), ["Charlie"]);
    }

    #[test]
    fn row_label_and_default_action_work_without_a_name_column() {
        let mut columns = columns::builtin();
        columns.remove(1);
        let window = window(columns);
        let [mut unnamed, named, _] = varied_sizes();
        unnamed.status.name = None;
        let label = unnamed.status.id.to_string();
        window.show_torrents(&[unnamed.clone(), named.clone()]);
        show(&window);

        let row = find_labelled(&*window.ui(), AccessibleRole::ListItem, &label)
            .expect("unnamed row uses its ID as a label");
        assert_eq!(row.accessible_item_selected(), Some(false));
        row.mock_single_click(PointerEventButton::Left);
        window.ui().invoke_row_clicked(1, true, false);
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
    fn window_keeps_snapshot_order_when_sort_column_is_not_registered() {
        let mut columns = columns::builtin();
        columns.remove(1);
        let window = window(columns);
        let mut larger = torrent("beta");
        larger.status.size = 3072;
        window.show_torrents(&[larger, torrent("Alpha")]);
        let texts = window.cell_texts();
        assert_eq!(texts[0][1], "3.0 KiB");
        assert_eq!(texts[1][1], "2.0 KiB");
    }

    #[test]
    fn window_follows_snapshot_updates() {
        i_slint_backend_testing::init_integration_test_with_mock_time();
        let window = Window::new(columns::builtin(), None, WidgetStyle::Fluent).unwrap();
        let (publisher, snapshots) = watch::channel(vec![torrent("Initial")]);
        window.follow(snapshots).unwrap();
        assert_eq!(window.cell_texts()[0][1], "Initial");

        // Poll the task once to register its watch waker before publishing the next snapshot.
        slint::quit_event_loop().unwrap();
        slint::run_event_loop().unwrap();
        publisher.send(vec![torrent("Updated")]).unwrap();
        drop(publisher);
        slint::quit_event_loop().unwrap();
        slint::run_event_loop().unwrap();
        assert_eq!(window.cell_texts()[0][1], "Updated");
    }

    #[test]
    fn closer_ends_the_window_loop_from_another_thread() {
        i_slint_backend_testing::init_integration_test_with_system_time();
        let window = Window::new(columns::builtin(), None, WidgetStyle::Fluent).unwrap();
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

    fn tray_window(tray_available: bool, close_to_tray: bool, start_minimized: bool) -> Rc<Window> {
        let window = preferences_window(|_| Ok(()));
        if tray_available {
            window.connect_tray().unwrap();
        }
        let mut preferences = preferences_fixture();
        preferences.behaviour.close_to_tray = close_to_tray;
        preferences.behaviour.start_minimized = start_minimized;
        window.configure_preferences(
            &preferences,
            preferences_fixture,
            |_| Ok(()),
            || std::future::ready(None),
        );
        window
    }

    #[test]
    fn tray_close_hides_without_quitting() {
        let window = tray_window(true, true, false);
        let driver = window.driver();
        drive_window(&window, async move {
            assert!(driver.tray_visible().await.unwrap());
            assert!(driver.window_visible().await.unwrap());
            driver.request_close().await.unwrap();
            assert!(!driver.window_visible().await.unwrap());
            assert!(driver.tray_visible().await.unwrap());
        });
    }

    fn assert_tray_scenario_quits(window: &Window, scenario: impl Future<Output = ()> + 'static) {
        let watchdog = slint::Timer::default();
        let timed_out = Rc::new(ValueCell::new(false));
        let expired = Rc::clone(&timed_out);
        watchdog.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_secs(5),
            move || {
                expired.set(true);
                slint::quit_event_loop().unwrap();
            },
        );
        slint::spawn_local(scenario).unwrap();
        window.run().unwrap();
        assert!(!timed_out.get(), "the event loop did not quit");
    }

    #[test]
    fn tray_close_without_a_host_quits() {
        let window = tray_window(false, true, false);
        let driver = window.driver();
        assert_tray_scenario_quits(&window, async move {
            assert!(!driver.tray_visible().await.unwrap());
            driver.request_close().await.unwrap();
        });
    }

    #[test]
    fn tray_close_with_only_start_minimized_enabled_quits() {
        let window = tray_window(true, false, true);
        let driver = window.driver();
        assert_tray_scenario_quits(&window, async move {
            driver.toggle_from_tray().await.unwrap();
            assert!(driver.window_visible().await.unwrap());
            driver.request_close().await.unwrap();
        });
    }

    #[test]
    fn tray_start_minimized_starts_hidden_with_a_host() {
        let window = tray_window(true, false, true);
        let driver = window.driver();
        drive_window(&window, async move {
            assert!(driver.tray_visible().await.unwrap());
            assert!(!driver.window_visible().await.unwrap());
        });
    }

    #[test]
    fn tray_start_minimized_shows_the_window_without_a_host() {
        let window = tray_window(false, false, true);
        let driver = window.driver();
        drive_window(&window, async move {
            assert!(!driver.tray_visible().await.unwrap());
            assert!(driver.window_visible().await.unwrap());
        });
    }

    #[test]
    fn tray_activation_toggles_the_window() {
        let window = tray_window(true, false, true);
        let driver = window.driver();
        drive_window(&window, async move {
            driver.toggle_from_tray().await.unwrap();
            assert!(driver.window_visible().await.unwrap());
            driver.toggle_from_tray().await.unwrap();
            assert!(!driver.window_visible().await.unwrap());
        });
    }

    #[test]
    fn tray_quit_saves_geometry_and_ends_the_loop() {
        let window = tray_window(true, true, false);
        let driver = window.driver();
        let captured = Rc::new(RefCell::new(None));
        let output = Rc::clone(&captured);
        window.on_geometry_closed(move |geometry| {
            output.replace(Some(geometry));
        });
        let expected = WindowGeometry {
            width: std::num::NonZeroU32::new(1160),
            ..WindowGeometry::default()
        };
        let geometry = expected.clone();
        assert_tray_scenario_quits(&window, async move {
            driver.set_geometry(geometry).await.unwrap();
            driver.quit_from_tray().await.unwrap();
        });
        assert_eq!(captured.borrow().as_ref().unwrap().width, expected.width);
    }

    #[test]
    fn tray_preferences_change_visibility_live() {
        let window = tray_window(true, false, false);
        let driver = window.driver();
        drive_window(&window, async move {
            assert!(!driver.tray_visible().await.unwrap());
            driver.click(OPEN_PREFERENCES).await.unwrap();
            driver.toggle("Close to tray").await.unwrap();
            driver.click("Apply").await.unwrap();
            assert!(driver.tray_visible().await.unwrap());
            assert!(driver.window_visible().await.unwrap());
            driver.toggle("Close to tray").await.unwrap();
            driver.click("Apply").await.unwrap();
            assert!(!driver.tray_visible().await.unwrap());
            driver.click("Close").await.unwrap();
        });
    }

    #[test]
    fn status_bar_shows_snapshot_totals() {
        init_testing();
        let window = Window::new(columns::builtin(), None, WidgetStyle::Fluent).unwrap();
        let shown = Rc::clone(&window);
        let driver = window.driver();
        drive_window(&window, async move {
            for (label, value) in [
                ("Torrent count", "0"),
                ("Download rate", "0 B/s"),
                ("Upload rate", "0 B/s"),
            ] {
                assert_eq!(
                    driver.text_value(label).await.unwrap().as_deref(),
                    Some(value)
                );
            }

            let alpha = torrent("alpha");
            let mut beta = torrent("beta");
            beta.status.id = TorrentId::from_info_hash([0xcd; 20]);
            beta.status.download_rate = 512;
            beta.status.upload_rate = 768;
            shown.show_torrents(&[alpha, beta]);
            for (label, value) in [
                ("Torrent count", "2"),
                ("Download rate", "4.5 KiB/s"),
                ("Upload rate", "1.0 KiB/s"),
            ] {
                assert_eq!(
                    driver.text_value(label).await.unwrap().as_deref(),
                    Some(value)
                );
            }
        });
    }

    #[test]
    fn status_bar_replaces_and_dismisses_action_failures() {
        init_testing();
        let window = Window::new(columns::builtin(), None, WidgetStyle::Fluent).unwrap();
        let notifier = window.notifier();
        let driver = window.driver();
        drive_window(&window, async move {
            assert_eq!(driver.text_value("Action failure").await.unwrap(), None);
            notifier.report_failure(Failure::Pause, "alpha: engine stopped".into());
            assert_eq!(
                driver
                    .text_value("Action failure")
                    .await
                    .unwrap()
                    .as_deref(),
                Some("Could not pause: alpha: engine stopped")
            );

            notifier.report_failure(Failure::Remove, "beta: access denied".into());
            assert_eq!(
                driver
                    .text_value("Action failure")
                    .await
                    .unwrap()
                    .as_deref(),
                Some("Could not remove: beta: access denied")
            );
            driver.click("Dismiss").await.unwrap();
            assert_eq!(driver.text_value("Action failure").await.unwrap(), None);
            assert!(matches!(
                driver.click("Dismiss").await,
                Err(DriveError::NotFound(_))
            ));
        });
    }

    #[test]
    fn style_swap_preserves_rendered_state_and_existing_driver() {
        init_testing();
        let window = Window::new(columns::builtin(), None, WidgetStyle::Fluent).unwrap();
        window.show_torrents(&varied_sizes());
        window.apply_scheme(ColorScheme::Dark);
        window.set_failure(Some((Failure::Pause, "engine stopped".into())));
        let notifier = window.notifier();
        let driver = window.driver();
        let active = Rc::clone(&window);
        drive_window(&window, async move {
            driver.click("Size").await.unwrap();
            driver.select_row("Bravo").await.unwrap();
            let rows = driver.cell_texts().await.unwrap();
            assert_eq!(rows[0][1], "Bravo");
            let old = active.ui();
            let size = slint::PhysicalSize::new(1024, 720);
            old.window().set_size(size);

            active.set_style(WidgetStyle::Material).unwrap();
            assert!(!old.window().is_visible());
            assert!(active.ui().window().is_visible());
            assert_eq!(active.ui().window().size(), size);
            assert_eq!(driver.style().await.unwrap(), WidgetStyle::Material);
            assert_eq!(driver.cell_texts().await.unwrap(), rows);
            assert_eq!(driver.selected_rows().await.unwrap(), ["Bravo"]);
            assert_eq!(driver.color_scheme().await.unwrap(), ColorScheme::Dark);
            assert_eq!(
                driver
                    .text_value("Action failure")
                    .await
                    .unwrap()
                    .as_deref(),
                Some("Could not pause: engine stopped")
            );

            std::thread::spawn(move || {
                notifier.report_failure(Failure::Remove, "access denied".into());
            })
            .join()
            .unwrap();
            assert_eq!(
                driver
                    .text_value("Action failure")
                    .await
                    .unwrap()
                    .as_deref(),
                Some("Could not remove: access denied")
            );
            driver.click("Dismiss").await.unwrap();
            assert_eq!(driver.text_value("Action failure").await.unwrap(), None);
            driver.click("Size").await.unwrap();
            assert_eq!(driver.cell_texts().await.unwrap()[0][1], "Alpha");
        });
    }

    #[test]
    fn geometry_is_restored_and_captured_on_native_close() {
        use std::num::NonZeroU32;

        let window = window(columns::builtin());
        let restored = WindowGeometry {
            width: NonZeroU32::new(1100),
            height: NonZeroU32::new(710),
            maximized: true,
        };
        window.restore_geometry(&restored);
        show(&window);
        assert_eq!(window.ui().geometry(), restored);

        let captured = Rc::new(RefCell::new(None));
        let closed = Rc::clone(&captured);
        window.on_geometry_closed(move |geometry| {
            closed.replace(Some(geometry));
        });
        let resized = WindowGeometry {
            width: NonZeroU32::new(962),
            height: NonZeroU32::new(633),
            maximized: false,
        };
        window.restore_geometry(&resized);
        assert!(captured.borrow().is_none());
        window
            .ui()
            .window()
            .dispatch_event(WindowEvent::CloseRequested);
        assert_eq!(*captured.borrow(), Some(resized));
    }

    #[test]
    fn style_swap_to_same_style_keeps_the_component() {
        let window = window(columns::builtin());
        let old = window.ui();
        show(&window);
        window.set_style(WidgetStyle::Fluent).unwrap();
        assert!(Rc::ptr_eq(&old, &window.ui()));
        assert!(old.window().is_visible());
    }

    #[test]
    fn style_swap_keeps_unsaved_preferences() {
        let window = preferences_window(|_| panic!("unexpected Save"));
        let driver = window.driver();
        let active = Rc::clone(&window);
        drive_window(&window, async move {
            driver.click(OPEN_PREFERENCES).await.unwrap();
            driver.select_tab("Downloads").await.unwrap();
            driver.set_text("Save folder", "/unsaved").await.unwrap();
            driver.select_tab("General").await.unwrap();
            driver.choose("Widget style", "COSMIC").await.unwrap();
            active.set_style(WidgetStyle::Cupertino).unwrap();
            driver.select_tab("Downloads").await.unwrap();
            assert_eq!(
                driver.editor_text("Save folder").await.unwrap().as_deref(),
                Some("/unsaved")
            );
            driver.select_tab("General").await.unwrap();
            assert_eq!(
                driver.combo_value("Widget style").await.unwrap().as_deref(),
                Some("COSMIC")
            );
        });
    }

    #[test]
    fn style_swap_keeps_existing_closer() {
        init_testing();
        let window = Window::new(columns::builtin(), None, WidgetStyle::Fluent).unwrap();
        let closer = window.closer();
        let active = Rc::clone(&window);
        let completed = Rc::new(ValueCell::new(false));
        let swapped = Rc::clone(&completed);
        slint::spawn_local(async move {
            active.set_style(WidgetStyle::Cosmic).unwrap();
            assert!(active.ui().window().is_visible());
            std::thread::spawn(move || closer.close())
                .join()
                .unwrap()
                .unwrap();
            swapped.set(true);
        })
        .unwrap();
        let watchdog = slint::Timer::default();
        let timed_out = Rc::new(ValueCell::new(false));
        let expired = Rc::clone(&timed_out);
        watchdog.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_secs(5),
            move || {
                expired.set(true);
                slint::quit_event_loop().unwrap();
            },
        );
        window.run().unwrap();
        assert!(completed.get());
        assert!(
            !timed_out.get(),
            "the original closer did not end the event loop"
        );
    }

    #[test]
    fn all_widget_styles_render_rows() {
        i_slint_backend_testing::init_no_event_loop();
        for style in [
            WidgetStyle::Fluent,
            WidgetStyle::Material,
            WidgetStyle::Cupertino,
            WidgetStyle::Cosmic,
        ] {
            let window = Window::new(columns::builtin(), None, style).unwrap();
            window.show_torrents(&[torrent("Alpha")]);
            show(&window);
            assert!(
                find_labelled(&*window.ui(), AccessibleRole::ListItem, "Alpha").is_some(),
                "{style:?} did not render the row"
            );
            window.ui().hide().unwrap();
        }
    }

    #[test]
    fn driver_clicks_size_while_the_event_loop_runs() {
        init_testing();
        let window =
            Window::new(columns::builtin(), None, WidgetStyle::Fluent).expect("create test window");
        window.show_torrents(&varied_sizes());
        let driver = window.driver();
        let rows = drive_window(&window, async move {
            driver.click("Size").await.expect("click the Size header");
            driver.cell_texts().await.expect("read sorted rows")
        });
        let names: Vec<_> = rows.iter().map(|row| row[1].as_str()).collect();
        assert_eq!(names, ["Bravo", "Charlie", "Alpha"]);
    }

    #[test]
    fn driver_selects_a_row_rather_than_its_name_cell() {
        init_testing();
        let window =
            Window::new(columns::builtin(), None, WidgetStyle::Fluent).expect("create test window");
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
        let window =
            Window::new(columns::builtin(), None, WidgetStyle::Fluent).expect("create test window");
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
        let window =
            Window::new(columns::builtin(), None, WidgetStyle::Fluent).expect("create test window");
        window.show_torrents(&varied_sizes());
        window.ui().invoke_row_clicked(0, false, false);
        window.ui().invoke_row_clicked(1, true, false);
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
        let window =
            Window::new(columns::builtin(), None, WidgetStyle::Fluent).expect("create test window");
        let calls = Rc::new(ValueCell::new(0));
        let recorded = Rc::clone(&calls);
        window.on_add(move || recorded.set(recorded.get() + 1));
        let driver = window.driver();
        drive_window(
            &window,
            async move { driver.click("Add torrent file…").await },
        )
        .expect("click Add torrent file…");
        assert_eq!(calls.get(), 1);
    }

    const MAGNET_ENTRY: &str = "Magnet links";
    const OPEN_MAGNET_DIALOG: &str = "Add magnet link…";
    const MAGNET_A: &str = "magnet:?xt=urn:btih:0101010101010101010101010101010101010101";
    const MAGNET_B: &str = "magnet:?xt=urn:btih:0202020202020202020202020202020202020202";

    const OPEN_PREFERENCES: &str = "Preferences…";

    fn preferences_fixture() -> Preferences {
        let mut settings = torrentide_core::Settings::with_defaults(
            "/saved/downloads".into(),
            51_413.try_into().unwrap(),
        );
        settings.bittorrent.lsd = false;
        settings.appearance.color_scheme = torrentide_core::ColorScheme::Light;
        settings.log.level = torrentide_core::LogLevel::Debug;
        Preferences::from(&settings)
    }

    fn preferences_window(
        save: impl Fn(Preferences) -> Result<(), String> + 'static,
    ) -> Rc<Window> {
        init_testing();
        let window =
            Window::new(columns::builtin(), None, WidgetStyle::Fluent).expect("create test window");
        let initial = preferences_fixture();
        window.configure_preferences(&initial, preferences_fixture, save, || {
            std::future::ready(None)
        });
        window
    }

    #[test]
    fn preferences_open_with_current_values() {
        let window = preferences_window(|_| panic!("unexpected Save"));
        let driver = window.driver();
        drive_window(&window, async move {
            driver.click(OPEN_PREFERENCES).await.unwrap();
            let (draft, restart) = driver
                .on_ui(|component| {
                    (
                        component.preferences_dialog().unwrap().draft,
                        component.preferences_restart(),
                    )
                })
                .await
                .unwrap();
            assert_eq!(draft.folder, "/saved/downloads");
            assert_eq!(draft.port, "51413");
            assert!(draft.dht);
            assert!(!draft.lsd);
            assert_eq!(
                driver
                    .combo_value("Colour scheme")
                    .await
                    .unwrap()
                    .as_deref(),
                Some("Light")
            );
            assert_eq!(
                driver.combo_value("Log level").await.unwrap().as_deref(),
                Some("Debug")
            );
            assert!(!restart);
        });
    }

    #[test]
    fn preferences_reject_invalid_ports_and_empty_folder() {
        let window = preferences_window(|_| panic!("unexpected Save"));
        let driver = window.driver();
        drive_window(&window, async move {
            driver.click(OPEN_PREFERENCES).await.unwrap();
            driver.select_tab("Connection").await.unwrap();
            for input in ["0", "65536", "no port"] {
                driver.set_text("Listen port", input).await.unwrap();
                driver.click("Apply").await.unwrap();
                assert_eq!(
                    driver
                        .text_value("Preferences error")
                        .await
                        .unwrap()
                        .as_deref(),
                    Some("Enter a listen port from 1 to 65535.")
                );
                assert_eq!(
                    driver.editor_text("Listen port").await.unwrap().as_deref(),
                    Some(input)
                );
            }
            driver.set_text("Listen port", "1").await.unwrap();
            driver.select_tab("Downloads").await.unwrap();
            driver.set_text("Save folder", "  ").await.unwrap();
            driver.click("Apply").await.unwrap();
            assert_eq!(
                driver
                    .text_value("Preferences error")
                    .await
                    .unwrap()
                    .as_deref(),
                Some("Enter a download folder.")
            );
        });
    }

    #[test]
    fn preferences_save_emits_values_closes_and_applies_palette() {
        let submitted = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&submitted);
        let window = preferences_window(move |preferences| {
            recorded.borrow_mut().push(preferences);
            Ok(())
        });
        let driver = window.driver();
        drive_window(&window, async move {
            driver.click(OPEN_PREFERENCES).await.unwrap();
            driver.select_tab("Downloads").await.unwrap();
            driver
                .set_text("Save folder", "/new/downloads")
                .await
                .unwrap();
            driver.select_tab("Connection").await.unwrap();
            driver.set_text("Listen port", "65535").await.unwrap();
            driver
                .activate(AccessibleRole::Checkbox, "DHT")
                .await
                .unwrap();
            driver
                .activate(AccessibleRole::Checkbox, "Local Peer Discovery")
                .await
                .unwrap();
            driver.select_tab("General").await.unwrap();
            driver.choose("Colour scheme", "Dark").await.unwrap();
            driver.choose("Log level", "Trace").await.unwrap();
            assert!(driver.on_ui(|ui| ui.preferences_restart()).await.unwrap());
            driver.click("Apply").await.unwrap();
            assert!(matches!(
                driver.click("Apply").await,
                Err(DriveError::Disabled(_))
            ));
            driver.click("Close").await.unwrap();
            assert!(matches!(
                driver.click("Apply").await,
                Err(DriveError::NotFound(_))
            ));
            assert_eq!(
                driver.color_scheme().await.unwrap(),
                torrentide_core::ColorScheme::Dark
            );
        });
        assert_eq!(
            submitted.borrow().as_slice(),
            &[Preferences {
                folder: "/new/downloads".into(),
                port: u16::MAX.try_into().unwrap(),
                bittorrent: torrentide_core::BitTorrent {
                    dht: false,
                    lsd: true
                },
                color_scheme: torrentide_core::ColorScheme::Dark,
                style: WidgetStyle::Fluent,
                log_level: torrentide_core::LogLevel::Trace,
                ..preferences_fixture()
            }]
        );
    }

    #[test]
    fn preferences_cancel_and_escape_discard_edits() {
        let window = preferences_window(|_| panic!("unexpected Save"));
        let driver = window.driver();
        drive_window(&window, async move {
            for escape in [false, true] {
                driver.click(OPEN_PREFERENCES).await.unwrap();
                driver.select_tab("Downloads").await.unwrap();
                assert_eq!(
                    driver.editor_text("Save folder").await.unwrap().as_deref(),
                    Some("/saved/downloads")
                );
                driver.set_text("Save folder", "/discarded").await.unwrap();
                if escape {
                    driver.escape().await.unwrap();
                } else {
                    driver.click("Close").await.unwrap();
                }
                assert!(matches!(
                    driver.click("Apply").await,
                    Err(DriveError::NotFound(_))
                ));
            }
        });
    }

    #[test]
    fn preferences_save_failure_keeps_draft_and_palette() {
        let window = preferences_window(|_| Err("disk is read-only".into()));
        let driver = window.driver();
        drive_window(&window, async move {
            driver.click(OPEN_PREFERENCES).await.unwrap();
            driver.choose("Colour scheme", "Dark").await.unwrap();
            driver.click("Apply").await.unwrap();
            assert_eq!(
                driver
                    .text_value("Preferences error")
                    .await
                    .unwrap()
                    .as_deref(),
                Some("Could not save preferences: disk is read-only")
            );
            assert_eq!(
                driver
                    .combo_value("Colour scheme")
                    .await
                    .unwrap()
                    .as_deref(),
                Some("Dark")
            );
            assert_eq!(
                driver.color_scheme().await.unwrap(),
                torrentide_core::ColorScheme::Light
            );
        });
    }

    #[test]
    fn preferences_save_first_release_groups() {
        let submitted = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&submitted);
        let window = preferences_window(move |preferences| {
            recorded.borrow_mut().push(preferences);
            Ok(())
        });
        let driver = window.driver();
        drive_window(&window, async move {
            driver.click(OPEN_PREFERENCES).await.unwrap();
            for label in [
                "Notify when a download finishes",
                "Confirm torrent removal",
                "Close to tray",
                "Start minimized",
            ] {
                driver.toggle(label).await.unwrap();
            }
            driver.select_tab("Downloads").await.unwrap();
            driver.toggle("Start torrents paused").await.unwrap();
            driver
                .set_text("Download first (extensions)", ".MKV, mp4  srt")
                .await
                .unwrap();
            driver.select_tab("Connection").await.unwrap();
            driver.toggle("Port forwarding (UPnP)").await.unwrap();
            assert!(driver.on_ui(|ui| ui.preferences_restart()).await.unwrap());
            driver.select_tab("Speed").await.unwrap();
            driver
                .set_text("Download limit (KiB/s)", "4294967295")
                .await
                .unwrap();
            driver.set_text("Upload limit (KiB/s)", "64").await.unwrap();
            driver.select_tab("Queue").await.unwrap();
            for (label, value) in [
                ("Maximum downloads", "4"),
                ("Maximum seeds", "7"),
                ("Maximum active (downloads and seeds)", "65535"),
            ] {
                driver.set_text(label, value).await.unwrap();
            }
            driver.toggle("Pause at a seeding ratio").await.unwrap();
            driver.set_text("Seeding ratio", "2.35").await.unwrap();
            driver.toggle("Pause after a seeding time").await.unwrap();
            driver
                .set_text("Seeding time (minutes)", "90")
                .await
                .unwrap();
            driver.click("Apply").await.unwrap();
        });
        let mut expected = preferences_fixture();
        expected.behaviour = torrentide_core::Behaviour {
            notify_on_finish: false,
            confirm_remove: false,
            close_to_tray: true,
            start_minimized: true,
        };
        expected.start_paused = true;
        expected.download_first = ["mkv", "mp4", "srt"]
            .map(|extension| extension.parse().unwrap())
            .to_vec();
        expected.port_forwarding = false;
        expected.speed.download_limit = u32::MAX.try_into().ok();
        expected.speed.upload_limit = 64_u32.try_into().ok();
        expected.queue.max_downloads = 4.try_into().unwrap();
        expected.queue.max_seeds = 7.try_into().unwrap();
        expected.queue.max_active = u16::MAX.try_into().unwrap();
        expected.seeding.ratio = Some("2.35".parse().unwrap());
        expected.seeding.minutes = 90_u32.try_into().ok();
        assert_eq!(*submitted.borrow(), [expected]);
    }

    #[test]
    fn preferences_reject_invalid_limits_and_goals() {
        let window = preferences_window(|_| panic!("invalid preferences must not be saved"));
        let driver = window.driver();
        drive_window(&window, async move {
            driver.click(OPEN_PREFERENCES).await.unwrap();
            driver.select_tab("Speed").await.unwrap();
            driver
                .set_text("Download limit (KiB/s)", "4294967296")
                .await
                .unwrap();
            driver.click("Apply").await.unwrap();
            assert_eq!(
                driver
                    .text_value("Preferences error")
                    .await
                    .unwrap()
                    .as_deref(),
                Some("Enter a download limit from 0 to 4294967295 KiB/s, or leave it empty.")
            );
            driver
                .set_text("Download limit (KiB/s)", "0")
                .await
                .unwrap();
            driver.select_tab("Queue").await.unwrap();
            driver.toggle("Pause at a seeding ratio").await.unwrap();
            driver.set_text("Seeding ratio", "1.001").await.unwrap();
            driver.click("Apply").await.unwrap();
            assert_eq!(
                driver
                    .text_value("Preferences error")
                    .await
                    .unwrap()
                    .as_deref(),
                Some(
                    "Enter a seeding ratio from 0.01 to 42949672.95, with at most two decimal places."
                )
            );
            driver.set_text("Seeding ratio", "2").await.unwrap();
            driver.select_tab("Downloads").await.unwrap();
            driver
                .set_text("Download first (extensions)", "mkv tar.gz")
                .await
                .unwrap();
            driver.click("Apply").await.unwrap();
            assert_eq!(
                driver
                    .text_value("Preferences error")
                    .await
                    .unwrap()
                    .as_deref(),
                Some(
                    "Enter file extensions such as .mkv;.mp4, separated by semicolons, commas or spaces.",
                )
            );
        });
    }

    #[test]
    fn preferences_disable_queue_maxima_and_keep_goals_independent() {
        let submitted = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&submitted);
        let window = preferences_window(move |preferences| {
            recorded.borrow_mut().push(preferences);
            Ok(())
        });
        let driver = window.driver();
        drive_window(&window, async move {
            driver.click(OPEN_PREFERENCES).await.unwrap();
            driver.select_tab("Speed").await.unwrap();
            driver
                .set_text("Download limit (KiB/s)", "0")
                .await
                .unwrap();
            driver.select_tab("Queue").await.unwrap();
            driver.set_text("Maximum seeds", "0").await.unwrap();
            driver.click("Apply").await.unwrap();
            assert_eq!(
                driver
                    .text_value("Preferences error")
                    .await
                    .unwrap()
                    .as_deref(),
                Some("Enter queue maxima from 1 to 65535.")
            );
            driver.toggle("Enable torrent queue").await.unwrap();
            for label in [
                "Maximum downloads",
                "Maximum seeds",
                "Maximum active (downloads and seeds)",
            ] {
                assert!(matches!(
                    driver.set_text(label, "9").await,
                    Err(DriveError::Disabled(_))
                ));
            }
            assert!(matches!(
                driver.set_text("Seeding ratio", "2").await,
                Err(DriveError::Disabled(_))
            ));
            driver.toggle("Pause at a seeding ratio").await.unwrap();
            driver.set_text("Seeding ratio", "2").await.unwrap();
            driver.click("Apply").await.unwrap();
        });
        let mut expected = preferences_fixture();
        expected.queue.enabled = false;
        expected.seeding.ratio = Some("2".parse().unwrap());
        assert_eq!(*submitted.borrow(), [expected]);
    }

    #[test]
    fn remove_confirmation_applies_at_configure_and_after_save() {
        let window = preferences_window(|_| Ok(()));
        let mut initial = preferences_fixture();
        initial.behaviour.confirm_remove = false;
        let current = initial.clone();
        window.configure_preferences(
            &initial,
            move || current.clone(),
            |_| Ok(()),
            || std::future::ready(None),
        );
        let alpha = torrent("Alpha");
        let id = alpha.status.id;
        window.show_torrents(&[alpha]);
        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&calls);
        window.on_action(move |action, ids| recorded.borrow_mut().push((action, ids)));
        let driver = window.driver();
        drive_window(&window, async move {
            driver.select_row("Alpha").await.unwrap();
            driver.click("Remove").await.unwrap();
            driver.open_row_menu("Alpha").await.unwrap();
            driver.click_menu_item("Remove…").await.unwrap();
            driver.select_row("Alpha").await.unwrap();
            driver.press_key(Key::Delete).await.unwrap();
            let expect = (Action::Remove(RemoveMode::KeepFiles), vec![id]);
            assert_eq!(
                *calls.borrow(),
                [expect.clone(), expect.clone(), expect.clone()]
            );
            assert!(matches!(
                driver.click("Keep Files").await,
                Err(DriveError::NotFound(_))
            ));

            driver.click(OPEN_PREFERENCES).await.unwrap();
            driver.toggle("Confirm torrent removal").await.unwrap();
            driver.click("Apply").await.unwrap();
            driver.click("Remove").await.unwrap();
            assert_eq!(calls.borrow().len(), 3);
            driver.click("Keep Files").await.unwrap();
            assert_eq!(calls.borrow().last(), Some(&expect));
            assert_eq!(calls.borrow().len(), 4);
        });
    }

    #[test]
    fn add_peers_validates_every_line_before_submitting_ipv4_and_ipv6() {
        init_testing();
        let window = Window::new(columns::builtin(), None, WidgetStyle::Fluent).unwrap();
        let alpha = torrent("Alpha");
        let id = alpha.status.id;
        window.show_torrents(&[alpha]);
        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&calls);
        window.on_add_peers(move |id, peers| recorded.borrow_mut().push((id, peers)));
        let driver = window.driver();
        drive_window(&window, async move {
            driver.select_row("Alpha").await.unwrap();
            driver.click("Add peers…").await.unwrap();
            driver
                .set_text("Peer addresses", "127.0.0.1:6881\n\n::1:6881")
                .await
                .unwrap();
            driver.click("Add").await.unwrap();
            assert_eq!(calls.borrow().len(), 0);
            assert!(
                driver
                    .value(AccessibleRole::Text, "Peer address error")
                    .await
                    .unwrap()
                    .unwrap()
                    .contains("Line 3:")
            );
            driver
                .set_text("Peer addresses", "127.0.0.1:6881\n[::1]:6881")
                .await
                .unwrap();
            driver.click("Add").await.unwrap();
            assert_eq!(
                *calls.borrow(),
                [(
                    id,
                    vec![
                        "127.0.0.1:6881".parse().unwrap(),
                        "[::1]:6881".parse().unwrap()
                    ]
                )]
            );
        });
    }

    #[test]
    fn magnet_dialog_submits_two_links_and_closes() {
        init_testing();
        let window =
            Window::new(columns::builtin(), None, WidgetStyle::Fluent).expect("create test window");
        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&calls);
        window.on_add_magnets(move |links| recorded.borrow_mut().push(links));
        let driver = window.driver();
        drive_window(&window, async move {
            driver
                .click(OPEN_MAGNET_DIALOG)
                .await
                .expect("open magnet dialog");
            driver
                .set_text(MAGNET_ENTRY, &format!("{MAGNET_A}\n{MAGNET_B}"))
                .await
                .expect("enter links");
            driver.click("Add").await.expect("submit links");
            assert!(matches!(
                driver.click("Add").await,
                Err(DriveError::NotFound(_))
            ));
        });
        let calls = calls.borrow();
        let [links] = calls.as_slice() else {
            panic!("expected one submission, got {calls:?}");
        };
        assert_eq!(
            links.iter().map(Magnet::uri).collect::<Vec<_>>(),
            [MAGNET_A, MAGNET_B]
        );
    }

    #[test]
    fn magnet_dialog_rejects_an_invalid_line_without_closing() {
        init_testing();
        let window =
            Window::new(columns::builtin(), None, WidgetStyle::Fluent).expect("create test window");
        window.on_add_magnets(|links| panic!("unexpected submission: {links:?}"));
        let driver = window.driver();
        drive_window(&window, async move {
            let input = format!("{MAGNET_A}\ninvalid");
            driver
                .click(OPEN_MAGNET_DIALOG)
                .await
                .expect("open magnet dialog");
            driver
                .set_text(MAGNET_ENTRY, &input)
                .await
                .expect("enter links");
            driver.click("Add").await.expect("submit links");
            let error = driver
                .value(AccessibleRole::Text, "Magnet link error")
                .await
                .expect("read inline error");
            assert_eq!(
                error.as_deref(),
                Some("line 2: expected a magnet link or v1 info hash")
            );
            let text = driver
                .value(AccessibleRole::TextInput, MAGNET_ENTRY)
                .await
                .expect("read editor");
            assert_eq!(text.as_deref(), Some(input.as_str()));
        });
    }

    #[test]
    fn magnet_dialog_cancel_and_escape_discard_input() {
        init_testing();
        let window =
            Window::new(columns::builtin(), None, WidgetStyle::Fluent).expect("create test window");
        window.on_add_magnets(|links| panic!("unexpected submission: {links:?}"));
        let driver = window.driver();
        drive_window(&window, async move {
            for escape in [false, true] {
                driver
                    .click(OPEN_MAGNET_DIALOG)
                    .await
                    .expect("open magnet dialog");
                let text = driver
                    .value(AccessibleRole::TextInput, MAGNET_ENTRY)
                    .await
                    .expect("read editor");
                assert_eq!(text.as_deref(), Some(""));
                driver
                    .set_text(MAGNET_ENTRY, MAGNET_A)
                    .await
                    .expect("enter link");
                if escape {
                    driver.escape().await.expect("press Escape");
                } else {
                    driver.click("Cancel").await.expect("cancel dialog");
                }
                assert!(matches!(
                    driver.click("Add").await,
                    Err(DriveError::NotFound(_))
                ));
            }
        });
    }

    #[test]
    fn magnet_dialog_prefills_only_clipboard_candidates() {
        init_testing();
        let window =
            Window::new(columns::builtin(), None, WidgetStyle::Fluent).expect("create test window");
        let driver = window.driver();
        drive_window(&window, async move {
            driver
                .click(OPEN_MAGNET_DIALOG)
                .await
                .expect("open magnet dialog");
            driver
                .set_text(MAGNET_ENTRY, &format!("note\n  {MAGNET_B}\n\n{MAGNET_A} "))
                .await
                .expect("enter clipboard text");
            driver
                .copy_text(MAGNET_ENTRY)
                .await
                .expect("copy to clipboard");
            driver.click("Cancel").await.expect("close first dialog");
            driver
                .click(OPEN_MAGNET_DIALOG)
                .await
                .expect("reopen magnet dialog");
            let text = driver
                .value(AccessibleRole::TextInput, MAGNET_ENTRY)
                .await
                .expect("read prefill");
            assert_eq!(text, Some(format!("{MAGNET_B}\n{MAGNET_A}\n")));
        });
    }

    #[test]
    fn queue_driver_moves_the_selection_and_force_starts_queued_rows() {
        init_testing();
        let window = Window::new(columns::builtin(), None, WidgetStyle::Fluent).unwrap();
        let [_, mut alpha, bravo] = varied_sizes();
        alpha.status.state = TorrentState::Queued;
        let ids = vec![alpha.status.id, bravo.status.id];
        window.show_torrents(&[alpha, bravo]);
        window.ui().invoke_row_clicked(0, false, false);
        window.ui().invoke_row_clicked(1, false, true);
        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&calls);
        window.on_action(move |action, ids| recorded.borrow_mut().push((action, ids)));
        let driver = window.driver();
        let moves = [
            ("Move to Top", torrentide_core::QueueMove::Top),
            ("Move Up", torrentide_core::QueueMove::Up),
            ("Move Down", torrentide_core::QueueMove::Down),
            ("Move to Bottom", torrentide_core::QueueMove::Bottom),
        ];
        drive_window(&window, async move {
            driver.open_row_menu("Alpha").await.unwrap();
            driver.click_menu_item("Force Start").await.unwrap();
            for (title, _) in moves {
                driver.open_row_menu("Alpha").await.unwrap();
                driver.open_submenu("Queue", "Move to Top").await.unwrap();
                driver.click_menu_item(title).await.unwrap();
            }
        });
        let mut expected = vec![(Action::ForceStart, ids.clone())];
        expected.extend(moves.map(|(_, movement)| (Action::Move(movement), ids.clone())));
        assert_eq!(*calls.borrow(), expected);
    }

    #[test]
    fn queue_driver_sorts_the_first_column_numerically() {
        init_testing();
        let window = Window::new(columns::builtin(), None, WidgetStyle::Fluent).unwrap();
        let [mut charlie, mut alpha, mut bravo] = varied_sizes();
        alpha.queue_position = 10;
        bravo.queue_position = 0;
        charlie.queue_position = 1;
        window.show_torrents(&[charlie, alpha, bravo]);
        let driver = window.driver();
        let rows = drive_window(&window, async move {
            driver.click("#").await.unwrap();
            driver.cell_texts().await.unwrap()
        });
        let positions: Vec<_> = rows.iter().map(|row| row[0].as_str()).collect();
        assert_eq!(positions, ["1", "2", "11"]);
    }

    #[test]
    fn row_menu_pause_targets_eligible_selected_rows_and_closes() {
        init_testing();
        let window =
            Window::new(columns::builtin(), None, WidgetStyle::Fluent).expect("create test window");
        let [charlie, mut alpha, bravo] = varied_sizes();
        alpha.status.state = TorrentState::Paused;
        let running_ids = vec![bravo.status.id, charlie.status.id];
        window.show_torrents(&[alpha, bravo, charlie]);
        window.ui().invoke_row_clicked(0, false, false);
        window.ui().invoke_row_clicked(2, false, true);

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
        let window =
            Window::new(columns::builtin(), None, WidgetStyle::Fluent).expect("create test window");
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
        let window =
            Window::new(columns::builtin(), None, WidgetStyle::Fluent).expect("create test window");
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
        let window =
            Window::new(columns::builtin(), None, WidgetStyle::Fluent).expect("create test window");
        let driver = window.driver();
        let result = drive_window(&window, async move { driver.click("Unknown").await });
        assert!(matches!(result, Err(DriveError::NotFound(label)) if label == "Unknown"));
    }

    #[test]
    fn driver_reports_a_disabled_button() {
        init_testing();
        let window =
            Window::new(columns::builtin(), None, WidgetStyle::Fluent).expect("create test window");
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

        expected[4].text = "8.0 KiB/s".into();
        assert!(
            Rc::ptr_eq(&first, &displayed_row(&window, 0).cells),
            "first row model was replaced"
        );
        assert!(
            Rc::ptr_eq(&second, &displayed_row(&window, 1).cells),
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
        assert_eq!(window.cell_texts().len(), 1);
        window.show_torrents(&[]);
        assert_eq!(window.cell_texts().len(), 0);
    }

    const DETAILS_PLACEHOLDER: &str = "Torrent details";
    const TRACKER: &str = "http://tracker.example/announce";

    #[derive(Default)]
    struct DetailsCalls {
        fetched: Vec<TorrentId>,
        overrides: Vec<(TorrentId, TorrentOverrides)>,
        wanted: Vec<(TorrentId, usize, bool)>,
        first: Vec<(TorrentId, usize, bool)>,
        trackers: Vec<(TorrentId, Vec<Url>)>,
    }

    fn torrent_details() -> TorrentDetails {
        TorrentDetails {
            overrides: TorrentOverrides {
                speed: torrentide_core::Speed {
                    download_limit: std::num::NonZeroU32::new(32),
                    upload_limit: None,
                },
                ..TorrentOverrides::default()
            },
            info: torrentide_core::TorrentInfo::default(),
            added_at: 0,
            completed_at: None,
            private: false,
            files: vec![torrentide_core::TorrentFile {
                index: 0,
                path: "album/track.flac".into(),
                size: 2048,
                done: 1024,
                wanted: true,
                download_first: false,
                priority: 0,
                piece_map: Vec::new(),
            }],
            peers: vec![torrentide_core::Peer {
                address: "10.0.0.7:6881".parse().expect("valid socket address"),
                client: Some("Transmission 4.0".into()),
                transport: Some(torrentide_core::Transport::Tcp),
                downloaded: 4096,
                uploaded: 0,
            }],
            trackers: vec![torrentide_core::Tracker {
                url: TRACKER.parse().expect("valid tracker URL"),
                state: torrentide_core::TrackerState::Rejected("unregistered torrent".into()),
                next_announce: None,
            }],
        }
    }

    fn details_window() -> (Rc<Window>, Rc<RefCell<DetailsCalls>>) {
        init_testing();
        let window =
            Window::new(columns::builtin(), None, WidgetStyle::Fluent).expect("create test window");
        let calls = Rc::new(RefCell::new(DetailsCalls::default()));
        let fetched = Rc::clone(&calls);
        let overrides = Rc::clone(&calls);
        let wanted = Rc::clone(&calls);
        let first = Rc::clone(&calls);
        let trackers = Rc::clone(&calls);
        window.configure_details(
            move |id| {
                fetched.borrow_mut().fetched.push(id);
                std::future::ready(Some(torrent_details()))
            },
            move |id, set| overrides.borrow_mut().overrides.push((id, set)),
            move |id, index, set| wanted.borrow_mut().wanted.push((id, index, set)),
            move |_id, _updates| {},
            move |id, index, set| first.borrow_mut().first.push((id, index, set)),
            move |_id, _priorities| {},
            move |id, set| trackers.borrow_mut().trackers.push((id, set)),
        );
        window.show_torrents(&varied_sizes());
        (window, calls)
    }

    fn placeholder(window: &Window) -> Option<SharedString> {
        find_labelled(&*window.ui(), AccessibleRole::Text, DETAILS_PLACEHOLDER)
            .and_then(|text| text.accessible_value())
    }

    /// Lets the event loop run queued work until `check` finds something, failing after a
    /// bounded number of turns.
    async fn settled<T: Send + 'static>(
        driver: &Driver,
        check: impl Fn(&dyn Ui) -> Option<T> + Clone + Send + 'static,
    ) -> T {
        for _ in 0..100 {
            if let Some(found) = driver
                .on_ui(check.clone())
                .await
                .expect("window is running")
            {
                return found;
            }
        }
        panic!("the window did not settle");
    }

    async fn shown(driver: &Driver, role: AccessibleRole, label: &'static str) {
        settled(driver, move |ui| find_labelled(ui, role, label).map(drop)).await;
    }

    async fn checked(driver: &Driver, label: &'static str) -> Option<bool> {
        driver
            .on_ui(move |ui| {
                find_labelled(ui, AccessibleRole::Checkbox, label)
                    .and_then(|checkbox| checkbox.accessible_checked())
            })
            .await
            .expect("window is running")
    }

    #[test]
    fn details_pane_toggles_from_the_toolbar_and_ctrl_i() {
        let (window, calls) = details_window();
        show(&window);
        assert_eq!(placeholder(&window), None);
        button(&window, "Details").mock_single_click(PointerEventButton::Left);
        assert_eq!(
            placeholder(&window).as_deref(),
            Some("Select one torrent to see its details.")
        );
        press(&window, &[Key::Control], "i");
        assert_eq!(placeholder(&window), None);
        press(&window, &[Key::Control], "i");
        assert!(
            placeholder(&window).is_some(),
            "Ctrl+I shows the pane again"
        );
        assert!(calls.borrow().fetched.is_empty(), "nothing is selected");
    }

    #[test]
    fn details_pane_shows_a_placeholder_unless_exactly_one_torrent_is_selected() {
        let (window, calls) = details_window();
        show(&window);
        button(&window, "Details").mock_single_click(PointerEventButton::Left);
        press(&window, &[Key::Control], "a");
        assert!(
            placeholder(&window).is_some(),
            "three torrents are selected"
        );
        find_labelled(&*window.ui(), AccessibleRole::ListItem, "Alpha")
            .expect("Alpha row")
            .mock_single_click(PointerEventButton::Left);
        assert_eq!(placeholder(&window), None);
        assert_eq!(calls.borrow().fetched, [TorrentId::from_info_hash([1; 20])]);
        with_modifiers(&window, &[Key::Control], |_| {
            find_labelled(&*window.ui(), AccessibleRole::ListItem, "Bravo")
                .expect("Bravo row")
                .mock_single_click(PointerEventButton::Left);
        });
        assert!(placeholder(&window).is_some(), "two torrents are selected");
    }

    #[test]
    fn details_pane_lists_files_and_peers_and_toggles_a_file_and_its_order() {
        let (window, calls) = details_window();
        let driver = window.driver();
        drive_window(&window, async move {
            driver.select_row("Alpha").await.unwrap();
            driver.click("Details").await.unwrap();
            driver.select_tab("Files").await.unwrap();
            let file = "album/track.flac";
            shown(&driver, AccessibleRole::Checkbox, file).await;
            assert_eq!(checked(&driver, file).await, Some(true));
            driver.toggle(file).await.unwrap();
            assert_eq!(checked(&driver, file).await, Some(false));
            let first = "Download album/track.flac first";
            assert_eq!(checked(&driver, first).await, Some(false));
            driver.toggle(first).await.unwrap();
            assert_eq!(checked(&driver, first).await, Some(true));
            driver.select_tab("Peers").await.unwrap();
            shown(&driver, AccessibleRole::ListItem, "10.0.0.7:6881").await;
        });
        assert_eq!(
            calls.borrow().wanted,
            [(TorrentId::from_info_hash([1; 20]), 0, false)]
        );
        assert_eq!(
            calls.borrow().first,
            [(TorrentId::from_info_hash([1; 20]), 0, true)]
        );
    }

    #[test]
    fn details_pane_applies_valid_options_and_reports_invalid_ones() {
        let (window, calls) = details_window();
        let driver = window.driver();
        drive_window(&window, async move {
            driver.select_row("Alpha").await.unwrap();
            driver.click("Details").await.unwrap();
            driver.select_tab("Options").await.unwrap();
            let download = "Torrent download limit (KiB/s)";
            settled(&driver, move |ui| {
                find_labelled(ui, AccessibleRole::TextInput, download)
                    .and_then(|editor| editor.accessible_value())
                    .filter(|text| text == "32")
            })
            .await;
            driver
                .choose("Torrent seeding ratio goal", "Stop at ratio")
                .await
                .unwrap();
            driver
                .set_text("Torrent seeding ratio", "lots")
                .await
                .unwrap();
            driver.click("Apply torrent options").await.unwrap();
            assert_eq!(
                driver
                    .text_value("Torrent options error")
                    .await
                    .unwrap()
                    .as_deref(),
                Some(
                    "Enter a seeding ratio from 0.01 to 42949672.95, with at most two decimal places."
                )
            );
            driver
                .set_text("Torrent seeding ratio", "1.5")
                .await
                .unwrap();
            driver
                .set_text("Torrent upload limit (KiB/s)", "64")
                .await
                .unwrap();
            driver.choose("Torrent DHT", "Off").await.unwrap();
            driver.click("Apply torrent options").await.unwrap();
            assert_eq!(
                driver.text_value("Torrent options error").await.unwrap(),
                None
            );
        });
        let expected = TorrentOverrides {
            speed: torrentide_core::Speed {
                download_limit: std::num::NonZeroU32::new(32),
                upload_limit: std::num::NonZeroU32::new(64),
            },
            ratio: torrentide_core::Goal::Value("1.5".parse().expect("valid ratio")),
            minutes: torrentide_core::Goal::Global,
            dht: torrentide_core::DhtMode::Disabled,
        };
        assert_eq!(
            calls.borrow().overrides,
            [(TorrentId::from_info_hash([1; 20]), expected)]
        );
    }

    #[test]
    fn details_pane_lists_trackers_and_applies_a_valid_list() {
        let (window, calls) = details_window();
        let driver = window.driver();
        drive_window(&window, async move {
            driver.select_row("Alpha").await.unwrap();
            driver.click("Details").await.unwrap();
            driver.select_tab("Trackers").await.unwrap();
            let status = settled(&driver, |ui| {
                find_labelled(ui, AccessibleRole::ListItem, TRACKER)
                    .and_then(|row| row.accessible_value())
            })
            .await;
            assert_eq!(status, "Rejected: unregistered torrent");
            assert_eq!(
                driver.editor_text("Tracker URLs").await.unwrap().as_deref(),
                Some("http://tracker.example/announce\n")
            );
            driver
                .set_text(
                    "Tracker URLs",
                    "udp://tracker.example:6969\nwss://tracker.example",
                )
                .await
                .unwrap();
            driver.click("Apply trackers").await.unwrap();
            assert_eq!(
                driver
                    .text_value("Trackers error")
                    .await
                    .unwrap()
                    .as_deref(),
                Some("line 2: expected an http, https or udp tracker URL")
            );
            driver
                .set_text("Tracker URLs", "udp://tracker.example:6969\n")
                .await
                .unwrap();
            driver.click("Apply trackers").await.unwrap();
            assert_eq!(driver.text_value("Trackers error").await.unwrap(), None);
        });
        let expected = "udp://tracker.example:6969"
            .parse()
            .expect("valid tracker URL");
        assert_eq!(
            calls.borrow().trackers,
            [(TorrentId::from_info_hash([1; 20]), vec![expected])]
        );
    }
}
