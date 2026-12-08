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
            finished: false,
            tracker: None,
            save_path: None,
            private: false,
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

fn header_point(window: &Window, label: &str, from_right: Option<f32>) -> slint::LogicalPosition {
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

fn open_columns_popup(window: &Window) {
    header(window, "Name").mock_single_click(PointerEventButton::Right);
}

fn find_column_checkbox(window: &Window, label: &str) -> Option<ElementHandle> {
    find_labelled(&*window.ui(), AccessibleRole::Checkbox, label)
}

fn click_header_item(window: &Window, item: &str) {
    open_columns_popup(window);
    if let Some(checkbox) = find_column_checkbox(window, item) {
        checkbox.invoke_accessible_default_action();
    } else {
        button(window, item).invoke_accessible_default_action();
    }
    button(window, "Done").invoke_accessible_default_action();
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
    open_columns_popup(&window);
    // Toggling one column keeps the popup open for multi-click toggling.
    let size_box = find_column_checkbox(&window, "Size").expect("Size checkbox");
    assert_eq!(size_box.accessible_checked(), Some(true));
    size_box.invoke_accessible_default_action();
    assert_eq!(window.cell_texts()[0].len(), original[0].len() - 1);
    assert_eq!(window.cell_texts()[0][2], original[0][3]);
    let tracker_box =
        find_column_checkbox(&window, "Tracker Name").expect("Tracker Name checkbox still open");
    assert_eq!(tracker_box.accessible_checked(), Some(false));
    tracker_box.invoke_accessible_default_action();
    assert_eq!(window.cell_texts()[0].len(), original[0].len());
    // Restore both while popup is still open.
    find_column_checkbox(&window, "Tracker Name")
        .expect("Tracker Name checkbox")
        .invoke_accessible_default_action();
    find_column_checkbox(&window, "Size")
        .expect("Size checkbox")
        .invoke_accessible_default_action();
    assert_eq!(window.cell_texts(), original);
    button(&window, "Done").invoke_accessible_default_action();
    assert!(find_column_checkbox(&window, "Size").is_none());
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
    click_header_item(&window, "Size");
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
    assert_eq!(selected_labels(&window), ["Alpha", "Bravo", "Charlie"]);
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

fn preferences_window(save: impl Fn(Preferences) -> Result<(), String> + 'static) -> Rc<Window> {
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
fn preferences_font_size_steps_validates_and_applies_and_dialog_resizes() {
    let submitted = Rc::new(RefCell::new(Vec::new()));
    let recorded = Rc::clone(&submitted);
    let window = preferences_window(move |preferences| {
        recorded.borrow_mut().push(preferences);
        Ok(())
    });
    let driver = window.driver();
    drive_window(&window, async move {
        driver.click(OPEN_PREFERENCES).await.unwrap();
        // Invalid font size is rejected cleanly.
        driver.set_text("Font size", "30").await.unwrap();
        driver.click("Apply").await.unwrap();
        assert_eq!(
            driver
                .text_value("Preferences error")
                .await
                .unwrap()
                .as_deref(),
            Some("Enter a font size from 9 to 24 px.")
        );
        // Stepper buttons adjust font size within bounds.
        driver.set_text("Font size", "15").await.unwrap();
        driver.click("Increase font size").await.unwrap();
        assert_eq!(
            driver.editor_text("Font size").await.unwrap().as_deref(),
            Some("16")
        );
        driver.click("Decrease font size").await.unwrap();
        assert_eq!(
            driver.editor_text("Font size").await.unwrap().as_deref(),
            Some("15")
        );
        // Drag-resizing the Preferences corner grip enlarges the dialog.
        let (before_x, before_y) = driver
            .on_ui(|ui| {
                let pos = find_labelled(ui, AccessibleRole::Slider, "Resize preferences dialog")
                    .expect("preferences resize grip")
                    .absolute_position();
                (pos.x, pos.y)
            })
            .await
            .unwrap();
        let start = slint::LogicalPosition::new(before_x + 4.0, before_y + 4.0);
        let end = slint::LogicalPosition::new(start.x + 30.0, start.y + 10.0);
        driver
            .on_ui(move |ui| {
                let win = ui.window();
                win.dispatch_event(WindowEvent::PointerPressed {
                    position: start,
                    button: PointerEventButton::Left,
                });
                win.dispatch_event(WindowEvent::PointerMoved { position: end });
                win.dispatch_event(WindowEvent::PointerReleased {
                    position: end,
                    button: PointerEventButton::Left,
                });
            })
            .await
            .unwrap();
        let after_x = driver
            .on_ui(|ui| {
                find_labelled(ui, AccessibleRole::Slider, "Resize preferences dialog")
                    .expect("preferences resize grip")
                    .absolute_position()
                    .x
            })
            .await
            .unwrap();
        assert!(
            after_x > before_x,
            "dragging the resize grip should widen Preferences ({before_x} -> {after_x})"
        );
        // Apply saves the new font size and marks the dialog clean.
        driver.click("Apply").await.unwrap();
        assert!(matches!(
            driver.click("Apply").await,
            Err(DriveError::Disabled(_))
        ));
    });
    let saved = submitted.borrow();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].font_size.get(), 15);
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
    wanted_batch: Vec<(TorrentId, Vec<(usize, bool)>)>,
    priorities: Vec<(TorrentId, Vec<(usize, i32)>)>,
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
    let wanted_batch = Rc::clone(&calls);
    let priorities = Rc::clone(&calls);
    let trackers = Rc::clone(&calls);
    window.configure_details(
        move |id| {
            fetched.borrow_mut().fetched.push(id);
            std::future::ready(Some(torrent_details()))
        },
        move |id, set| overrides.borrow_mut().overrides.push((id, set)),
        move |id, index, set| wanted.borrow_mut().wanted.push((id, index, set)),
        move |id, updates| wanted_batch.borrow_mut().wanted_batch.push((id, updates)),
        move |id, updates| priorities.borrow_mut().priorities.push((id, updates)),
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
        let priority = "Priority for album/track.flac";
        driver.click(priority).await.unwrap();
        assert_eq!(
            driver
                .on_ui(move |ui| {
                    find_labelled(ui, AccessibleRole::Button, priority)
                        .and_then(|button| button.accessible_value())
                        .map(|value| value.to_string())
                })
                .await
                .unwrap()
                .as_deref(),
            Some("Skip")
        );
        driver.toggle(file).await.unwrap();
        assert_eq!(
            driver
                .on_ui(move |ui| {
                    find_labelled(ui, AccessibleRole::Button, priority)
                        .and_then(|button| button.accessible_value())
                        .map(|value| value.to_string())
                })
                .await
                .unwrap()
                .as_deref(),
            Some("High")
        );
        driver.select_tab("Peers").await.unwrap();
        shown(&driver, AccessibleRole::ListItem, "10.0.0.7:6881").await;
    });
    assert_eq!(
        calls.borrow().wanted,
        [
            (TorrentId::from_info_hash([1; 20]), 0, false),
            (TorrentId::from_info_hash([1; 20]), 0, true),
        ]
    );
    assert_eq!(
        calls.borrow().priorities,
        [(TorrentId::from_info_hash([1; 20]), vec![(0, 10)])]
    );
}

#[test]
fn files_tab_select_all_and_context_actions_update_immediately() {
    let (window, calls) = details_window();
    let driver = window.driver();
    drive_window(&window, async move {
        driver.select_row("Alpha").await.unwrap();
        driver.click("Details").await.unwrap();
        driver.select_tab("Files").await.unwrap();
        let file = "album/track.flac";
        shown(&driver, AccessibleRole::Checkbox, file).await;
        driver
            .on_window(|window| {
                window.files_select_all();
                window.files_wanted_requested(false);
                window.files_priority_requested(10);
                window.files_auto_decreasing_requested();
            })
            .await
            .unwrap();
        assert_eq!(checked(&driver, file).await, Some(false));
    });
    let id = TorrentId::from_info_hash([1; 20]);
    assert_eq!(calls.borrow().wanted_batch, [(id, vec![(0, false)])]);
    assert_eq!(
        calls.borrow().priorities,
        [(id, vec![(0, 10)]), (id, vec![(0, 1)])]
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

#[test]
fn theme_falls_back_to_style_default_and_overrides_system_accent_in_every_style() {
    use torrentide_core::AccentColor;

    i_slint_backend_testing::init_no_event_loop();
    let system_green = slint::Color::from_rgb_u8(0x22, 0xc5, 0x5e);
    let custom_blue = slint::Color::from_rgb_u8(0x00, 0x78, 0xd4);
    let white = slint::Color::from_rgb_u8(0xff, 0xff, 0xff);

    for style in [
        WidgetStyle::Fluent,
        WidgetStyle::Material,
        WidgetStyle::Cupertino,
        WidgetStyle::Cosmic,
    ] {
        // With no custom accent and no system accent, Theme falls back to the style's own default.
        i_slint_backend_testing::set_system_accent_color(slint::Color::default());
        let window = Window::new(columns::builtin(), None, style).expect("create test window");
        let fallback_without_system = window.ui().theme_colors();
        assert!(
            fallback_without_system.accent_background.alpha() > 0,
            "{style:?} default fallback accent should be opaque"
        );
        let neutral_surfaces = (
            fallback_without_system.control_background,
            fallback_without_system.control_hover,
            fallback_without_system.control_pressed,
            fallback_without_system.field_background,
        );

        // When the desktop reports a green accent, Default follows it for accent roles only —
        // neutral control and field surfaces must never pick up the green tint.
        i_slint_backend_testing::set_system_accent_color(system_green);
        let fallback_with_system = window.ui().theme_colors();
        assert_ne!(
            fallback_with_system.accent_background, fallback_without_system.accent_background,
            "{style:?} default accent should follow the desktop accent when one is present"
        );
        assert_eq!(
            (
                fallback_with_system.control_background,
                fallback_with_system.control_hover,
                fallback_with_system.control_pressed,
                fallback_with_system.field_background,
            ),
            neutral_surfaces,
            "{style:?} neutral button/field surfaces must not be tinted by system accent"
        );

        // Selecting a custom accent overrides the green system accent everywhere while keeping
        // neutral button/field surfaces untouched.
        window.apply_appearance(
            AccentColor::Blue,
            torrentide_core::Density::Normal,
            FontSize::DEFAULT,
            true,
        );
        let custom = window.ui().theme_colors();
        assert_eq!(custom.accent_background, custom_blue);
        assert_eq!(custom.accent_foreground, white);
        assert_eq!(
            (
                custom.selection_background.red(),
                custom.selection_background.green(),
                custom.selection_background.blue(),
            ),
            (custom_blue.red(), custom_blue.green(), custom_blue.blue()),
            "{style:?} selection should use the custom accent hue"
        );
        assert_eq!(
            (
                custom.control_background,
                custom.control_hover,
                custom.control_pressed,
                custom.field_background,
            ),
            neutral_surfaces,
            "{style:?} neutral button/field surfaces must stay neutral with custom accent"
        );

        // Switching back to Default restores fallback to the system accent, and clearing the
        // system accent restores the built-in style default.
        window.apply_appearance(
            AccentColor::Default,
            torrentide_core::Density::Normal,
            FontSize::DEFAULT,
            true,
        );
        assert_eq!(
            window.ui().theme_colors().accent_background,
            fallback_with_system.accent_background
        );
        i_slint_backend_testing::set_system_accent_color(slint::Color::default());
        assert_eq!(
            window.ui().theme_colors().accent_background,
            fallback_without_system.accent_background
        );
    }
}

#[test]
fn ui_files_isolate_accented_std_widgets_and_palette_roles() {
    let sources = [
        ("main.slint", include_str!("../../ui/main.slint")),
        ("widgets.slint", include_str!("../../ui/widgets.slint")),
    ];
    let forbidden_imports = ["Button", "CheckBox", "ComboBox", "LineEdit", "TextEdit"];
    let forbidden_palette_roles = [
        "Palette.control-background",
        "Palette.control-foreground",
        "Palette.accent-background",
        "Palette.accent-foreground",
        "Palette.selection-background",
        "Palette.selection-foreground",
    ];

    for (name, source) in sources {
        for line in source.lines() {
            if line.contains("\"std-widgets.slint\"") {
                for widget in forbidden_imports {
                    assert!(
                        !line.contains(widget),
                        "{name} imports style-accented std-widget `{widget}`: {line}"
                    );
                }
            }
            for role in forbidden_palette_roles {
                assert!(
                    !line.contains(role),
                    "{name} reads style-accented `{role}` directly instead of `Theme`: {line}"
                );
            }
        }
    }
}
