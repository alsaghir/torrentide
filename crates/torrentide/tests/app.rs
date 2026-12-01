//! Exercises the desktop composition against a headless window and portable settings.

use std::fs;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tempfile::TempDir;
use tokio::runtime::Runtime;
use tokio::sync::watch;
use tokio::time;
use torrentide::{App, PickedFiles};
use torrentide_core::{
    AddOptions, AddSource, Client, Paths, RemoveMode, Settings, SettingsFile, SortDirection,
    TableSort, Torrent, TorrentId, TorrentState,
};
use torrentide_gui::{
    Driver,
    columns::{self, Activity, ColumnId},
    init_testing,
};
use torrentide_testkit::{PAYLOAD_NAME, payload_torrent, seed};

const SNAPSHOT_DEADLINE: Duration = Duration::from_secs(10);
const DOWNLOAD_DEADLINE: Duration = Duration::from_secs(60);

fn portable_root(port: NonZeroU16, sort: Option<TableSort>) -> (TempDir, Paths) {
    let root = tempfile::tempdir().expect("portable root");
    let paths = Paths::portable(root.path());
    let mut settings = Settings::first_run(&paths);
    settings.downloads.dir = root.path().join("downloads");
    settings.bittorrent.dht = false;
    settings.bittorrent.lsd = false;
    settings.connection.listen_port = port;
    settings.table.sort = sort;
    fs::create_dir_all(&settings.downloads.dir).expect("downloads dir");
    SettingsFile::new(&paths)
        .save(&settings)
        .expect("settings saved");
    (root, paths)
}

fn free_port() -> NonZeroU16 {
    let listener = TcpListener::bind((Ipv6Addr::UNSPECIFIED, 0)).expect("bind a free port");
    let port = listener.local_addr().expect("bound address").port();
    NonZeroU16::new(port).expect("the OS never assigns port 0")
}

fn small_torrent(name: &str, length: u16) -> Vec<u8> {
    let mut torrent = format!(
        "d4:infod6:lengthi{length}e4:name{}:{name}12:piece lengthi16384e6:pieces20:",
        name.len()
    )
    .into_bytes();
    torrent.extend([0; 20]);
    torrent.extend(b"ee");
    torrent
}

fn write_torrent(root: &Path, name: &str, length: u16) -> PathBuf {
    let path = root.join(format!("{name}.torrent"));
    fs::write(&path, small_torrent(name, length)).expect("write torrent file");
    path
}

fn picks(files: Vec<PathBuf>) -> impl Fn() -> PickedFiles {
    move || Box::pin(std::future::ready(files.clone()))
}

fn add_paused(
    client: &Client,
    runtime: &Runtime,
    root: &TempDir,
    name: &str,
    length: u16,
) -> TorrentId {
    runtime
        .block_on(client.add(
            AddSource::TorrentFile(small_torrent(name, length)),
            AddOptions {
                save_path: root.path().join("downloads"),
                start_paused: true,
            },
        ))
        .expect("add paused torrent")
}

// The window and a scenario can observe the same snapshot in either order.
async fn shown_rows(driver: &Driver, count: usize) -> Vec<Vec<String>> {
    loop {
        let rows = driver.cell_texts().await.expect("read shown rows");
        if rows.len() == count {
            return rows;
        }
    }
}

async fn wait_for_state(
    snapshots: &mut watch::Receiver<Vec<Torrent>>,
    ready: impl Fn(&TorrentState) -> bool,
) -> TorrentState {
    let torrents = snapshots
        .wait_for(
            |torrents| matches!(torrents.as_slice(), [torrent] if ready(&torrent.status.state)),
        )
        .await
        .expect("snapshot channel stayed open");
    torrents[0].status.state.clone()
}

// A snapshot can reach the scenario before the window, whose shown state enables the toolbar.
async fn wait_for_shown_state(driver: &Driver, ready: impl Fn(&str) -> bool) {
    let state = column(ColumnId::STATE);
    loop {
        let rows = shown_rows(driver, 1).await;
        if ready(&rows[0][state]) {
            return;
        }
    }
}

fn column(id: ColumnId) -> usize {
    columns::builtin()
        .iter()
        .filter(|column| column.default_visible)
        .position(|column| column.id == id)
        .expect("column is visible")
}

fn run_until(
    app: App,
    runtime: &Runtime,
    deadline: Duration,
    mut ready: impl FnMut(&[Torrent]) -> bool + Send + 'static,
) -> Vec<Vec<String>> {
    run_scenario(
        app,
        runtime,
        deadline,
        move |mut snapshots, _driver| async move {
            snapshots
                .wait_for(|torrents| ready(torrents))
                .await
                .expect("snapshot channel stayed open");
        },
    )
}

fn run_scenario<F>(
    app: App,
    runtime: &Runtime,
    deadline: Duration,
    scenario: impl FnOnce(watch::Receiver<Vec<Torrent>>, Driver) -> F,
) -> Vec<Vec<String>>
where
    F: Future<Output = ()> + Send + 'static,
{
    let closer = app.window().closer();
    let scenario = scenario(app.client().snapshot(), app.window().driver());
    let scenario = runtime.spawn(async move { time::timeout(deadline, scenario).await });
    let waiter = runtime.spawn(async move {
        // Join separately so an assertion in the scenario cannot leave the window running.
        let result = scenario.await;
        (result, closer.close())
    });

    let run = app.run();
    let rows = app.window().cell_texts();
    app.shutdown();

    run.expect("window ran");
    let (scenario, close) = runtime.block_on(waiter).expect("close task did not panic");
    close.expect("close request was queued");
    scenario
        .expect("scenario did not panic")
        .expect("scenario met its deadline");
    rows
}

fn names(rows: &[Vec<String>]) -> Vec<&str> {
    let name = column(ColumnId::NAME);
    rows.iter().map(|row| row[name].as_str()).collect()
}

#[test]
fn stored_torrent_is_shown_and_restored_after_closing() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let app = App::start(&paths, picks(Vec::new())).expect("start desktop app");
    let id = add_paused(app.client(), &runtime, &root, "a", 1);
    let rows = run_until(app, &runtime, SNAPSHOT_DEADLINE, move |torrents| {
        torrents.iter().any(|torrent| torrent.status.id == id)
    });
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][column(ColumnId::NAME)], "a");

    let app = App::start(&paths, picks(Vec::new())).expect("restart desktop app");
    let rows = run_until(app, &runtime, SNAPSHOT_DEADLINE, |_| true);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][column(ColumnId::NAME)], "a");
}

#[test]
fn stored_torrents_follow_saved_size_sort_at_startup() {
    init_testing();
    let (root, paths) = portable_root(
        free_port(),
        Some(TableSort {
            column: "size".into(),
            direction: SortDirection::Descending,
        }),
    );
    let runtime = Runtime::new().expect("test runtime");
    let app = App::start(&paths, picks(Vec::new())).expect("start desktop app");
    for (name, length) in [("a", 1), ("b", 2)] {
        add_paused(app.client(), &runtime, &root, name, length);
    }
    app.shutdown();

    let app = App::start(&paths, picks(Vec::new())).expect("restart desktop app");
    let rows = run_until(app, &runtime, SNAPSHOT_DEADLINE, |torrents| {
        torrents.len() == 2
    });
    assert_eq!(names(&rows), ["b", "a"]);
}

#[test]
fn toolbar_adds_the_picked_torrent_files() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let picked = vec![
        write_torrent(root.path(), "a", 1),
        write_torrent(root.path(), "b", 2),
    ];
    let payload = root.path().join("downloads/a");
    let app = App::start(&paths, picks(picked)).expect("start desktop app");

    run_scenario(
        app,
        &runtime,
        SNAPSHOT_DEADLINE,
        |mut snapshots, driver| async move {
            driver.click("Add…").await.expect("click Add…");
            snapshots
                .wait_for(|torrents| {
                    torrents.len() == 2
                        && ["a", "b"].iter().all(|&name| {
                            torrents.iter().any(|torrent| {
                                torrent.status.name.as_deref() == Some(name)
                                    && torrent.status.state == TorrentState::Running
                            })
                        })
                })
                .await
                .expect("both torrents started");
            assert!(payload.is_file(), "payload was not created at {payload:?}");
            let rows = shown_rows(&driver, 2).await;
            let mut shown = names(&rows);
            shown.sort_unstable();
            assert_eq!(shown, ["a", "b"]);
        },
    );
}

#[test]
fn toolbar_add_skips_unreadable_files() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let picked = vec![
        root.path().join("missing.torrent"),
        write_torrent(root.path(), "a", 1),
    ];
    let app = App::start(&paths, picks(picked)).expect("start desktop app");

    let rows = run_scenario(
        app,
        &runtime,
        SNAPSHOT_DEADLINE,
        |mut snapshots, driver| async move {
            driver.click("Add…").await.expect("click Add…");
            snapshots
                .wait_for(|torrents| {
                    matches!(torrents.as_slice(), [torrent] if torrent.status.name.as_deref() == Some("a"))
                })
                .await
                .expect("valid torrent was added");
            shown_rows(&driver, 1).await;
        },
    );
    assert_eq!(names(&rows), ["a"]);
}

#[test]
fn toolbar_resumes_and_pauses_the_selected_torrent() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let app = App::start(&paths, picks(Vec::new())).expect("start desktop app");
    add_paused(app.client(), &runtime, &root, "a", 1);

    run_scenario(
        app,
        &runtime,
        SNAPSHOT_DEADLINE,
        |mut snapshots, driver| async move {
            let paused = Activity::Paused.label();
            wait_for_state(&mut snapshots, |state| *state == TorrentState::Paused).await;
            wait_for_shown_state(&driver, |state| state == paused).await;
            driver.select_row("a").await.expect("select the torrent");
            driver.click("Resume").await.expect("click Resume");
            let state =
                wait_for_state(&mut snapshots, |state| *state != TorrentState::Paused).await;
            assert!(
                matches!(state, TorrentState::Checking | TorrentState::Running),
                "expected an active torrent after Resume, got {state:?}"
            );
            wait_for_shown_state(&driver, |state| state != paused).await;
            driver.click("Pause").await.expect("click Pause");
            wait_for_state(&mut snapshots, |state| *state == TorrentState::Paused).await;
        },
    );
}

#[test]
fn row_menu_resumes_and_pauses_the_torrent() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let app = App::start(&paths, picks(Vec::new())).expect("start desktop app");
    add_paused(app.client(), &runtime, &root, "a", 1);

    run_scenario(
        app,
        &runtime,
        SNAPSHOT_DEADLINE,
        |mut snapshots, driver| async move {
            let paused = Activity::Paused.label();
            wait_for_state(&mut snapshots, |state| *state == TorrentState::Paused).await;
            wait_for_shown_state(&driver, |state| state == paused).await;
            driver.open_row_menu("a").await.expect("open row menu");
            driver
                .click_menu_item("Resume")
                .await
                .expect("click Resume");
            let state =
                wait_for_state(&mut snapshots, |state| *state != TorrentState::Paused).await;
            assert!(
                matches!(state, TorrentState::Checking | TorrentState::Running),
                "expected an active torrent after Resume, got {state:?}"
            );
            wait_for_shown_state(&driver, |state| state != paused).await;
            driver.open_row_menu("a").await.expect("reopen row menu");
            driver.click_menu_item("Pause").await.expect("click Pause");
            wait_for_state(&mut snapshots, |state| *state == TorrentState::Paused).await;
        },
    );
}

#[test]
fn toolbar_removes_the_torrent_and_keeps_its_files() {
    remove_from_toolbar(RemoveMode::KeepFiles);
}

#[test]
fn toolbar_removes_the_torrent_and_deletes_its_files() {
    remove_from_toolbar(RemoveMode::DeleteFiles);
}

fn remove_from_toolbar(mode: RemoveMode) {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let app = App::start(&paths, picks(Vec::new())).expect("start desktop app");
    add_paused(app.client(), &runtime, &root, "a", 1);
    let payload = root.path().join("downloads").join("a");
    let before_removal = payload.clone();
    let choice = match mode {
        RemoveMode::KeepFiles => "Keep Files",
        RemoveMode::DeleteFiles => "Delete Files",
    };

    let rows = run_scenario(
        app,
        &runtime,
        SNAPSHOT_DEADLINE,
        move |mut snapshots, driver| async move {
            wait_for_state(&mut snapshots, |state| *state == TorrentState::Paused).await;
            assert!(
                before_removal.exists(),
                "initial check created the payload file"
            );
            shown_rows(&driver, 1).await;
            driver.select_row("a").await.expect("select the torrent");
            driver
                .click("Remove")
                .await
                .expect("open removal confirmation");
            driver.click(choice).await.expect("confirm removal");
            snapshots
                .wait_for(Vec::is_empty)
                .await
                .expect("snapshot channel stayed open");
            shown_rows(&driver, 0).await;
        },
    );
    assert!(
        rows.is_empty(),
        "the removed torrent should no longer be shown"
    );
    assert_eq!(
        payload.try_exists().expect("check payload after removal"),
        mode == RemoveMode::KeepFiles,
        "payload after {choice}"
    );

    let app = App::start(&paths, picks(Vec::new())).expect("restart desktop app");
    let rows = run_until(app, &runtime, SNAPSHOT_DEADLINE, |_| true);
    assert!(
        rows.is_empty(),
        "the removed torrent should not be restored"
    );
}

#[test]
fn clicked_sort_is_saved_and_restored_after_restart() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let app = App::start(&paths, picks(Vec::new())).expect("start desktop app");
    for (name, length) in [("a", 2), ("b", 1)] {
        add_paused(app.client(), &runtime, &root, name, length);
    }

    run_scenario(
        app,
        &runtime,
        SNAPSHOT_DEADLINE,
        |mut snapshots, driver| async move {
            snapshots
                .wait_for(|torrents| torrents.len() == 2)
                .await
                .expect("snapshot channel stayed open");
            assert_eq!(names(&shown_rows(&driver, 2).await), ["a", "b"]);
            driver.click("Size").await.expect("click the Size header");
            let rows = driver.cell_texts().await.expect("read sorted rows");
            assert_eq!(names(&rows), ["b", "a"]);
        },
    );

    let app = App::start(&paths, picks(Vec::new())).expect("restart desktop app");
    let rows = run_until(app, &runtime, SNAPSHOT_DEADLINE, |torrents| {
        torrents.len() == 2
    });
    assert_eq!(names(&rows), ["b", "a"]);
}

#[test]
fn selected_torrent_stays_selected_after_sorting() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let app = App::start(&paths, picks(Vec::new())).expect("start desktop app");
    for (name, length) in [("a", 2), ("b", 1)] {
        add_paused(app.client(), &runtime, &root, name, length);
    }

    run_scenario(
        app,
        &runtime,
        SNAPSHOT_DEADLINE,
        |mut snapshots, driver| async move {
            snapshots
                .wait_for(|torrents| torrents.len() == 2)
                .await
                .expect("snapshot channel stayed open");
            assert_eq!(names(&shown_rows(&driver, 2).await), ["a", "b"]);
            driver.select_row("a").await.expect("select row a");
            driver.click("Size").await.expect("click the Size header");
            let rows = driver.cell_texts().await.expect("read sorted rows");
            assert_eq!(names(&rows), ["b", "a"]);
            let selected = driver.selected_rows().await.expect("read selected rows");
            assert_eq!(selected, ["a"]);
        },
    );
}

#[test]
fn download_from_a_peer_reaches_seeding() {
    init_testing();
    let port = free_port();
    let (root, paths) = portable_root(port, None);
    let runtime = Runtime::new().expect("seeder runtime");
    let seed_dir = tempfile::tempdir().expect("seeder dir");
    let (content, torrent) = runtime.block_on(payload_torrent(seed_dir.path()));
    let app = App::start(&paths, picks(Vec::new())).expect("start desktop app");
    let id = runtime
        .block_on(app.client().add(
            AddSource::TorrentFile(torrent.as_bytes().expect("torrent serialises").to_vec()),
            AddOptions {
                save_path: root.path().join("downloads"),
                start_paused: false,
            },
        ))
        .expect("add running torrent");
    let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, port.get()));
    let _seeder = runtime.block_on(seed(seed_dir.path(), &torrent, peer));

    let rows = run_until(app, &runtime, DOWNLOAD_DEADLINE, move |torrents| {
        torrents.iter().any(|torrent| {
            let status = &torrent.status;
            status.id == id
                && status.state == TorrentState::Running
                && status.size > 0
                && status.done >= status.size
        })
    });
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][column(ColumnId::NAME)], PAYLOAD_NAME);
    assert_eq!(rows[0][column(ColumnId::PROGRESS)], "100.0%");
    assert_eq!(rows[0][column(ColumnId::STATE)], "Seeding");
    assert_eq!(
        fs::read(root.path().join("downloads").join(PAYLOAD_NAME))
            .expect("read downloaded payload"),
        content
    );
}
