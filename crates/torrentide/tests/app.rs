//! Exercises the desktop composition against a headless window and portable settings.

use std::fs;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::num::{NonZeroU16, NonZeroU32};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tempfile::TempDir;
use tokio::runtime::Runtime;
use tokio::sync::watch;
use tokio::time;
use torrentide::{App, PickedFiles, PickedFolder, Pickers, StartError, forward};
use torrentide_core::instance::{Acquired, Argument, Instance};
use torrentide_core::{
    AddOptions, AddSource, Client, ColorScheme, Goal, Paths, RemoveMode, Settings, SettingsFile,
    SortDirection, Speed, StartMode, TableSort, Torrent, TorrentId, TorrentOverrides, TorrentState,
    WidgetStyle, WindowGeometry,
};
use torrentide_gui::{
    Driver,
    columns::{self, Activity, ColumnId},
    init_testing,
};
use torrentide_testkit::{
    MULTI_FILE_NAMES, PAYLOAD_NAME, connect_peer, listening_seed, multi_file_torrent,
    payload_torrent,
};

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
    settings.connection.port_forwarding = false;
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

fn start(paths: &Paths, files: impl Fn() -> PickedFiles + 'static) -> Result<App, StartError> {
    start_recording(paths, files, |_| Ok(()))
}

fn start_recording(
    paths: &Paths,
    files: impl Fn() -> PickedFiles + 'static,
    notify: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static,
) -> Result<App, StartError> {
    App::start_with_notifier(
        paths,
        Pickers {
            files,
            folder: || -> PickedFolder { Box::pin(std::future::ready(None)) },
        },
        None,
        notify,
        false,
    )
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
                create_subfolder: false,
                start_mode: StartMode::Paused,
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
fn instance_second_launch_forwards_file_and_magnet_and_shows_window() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let file = SettingsFile::new(&paths);
    let mut settings = SettingsFile::load_logged(&paths).unwrap();
    settings.behaviour.start_minimized = true;
    settings.downloads.start_paused = true;
    file.save(&settings).unwrap();
    let app = App::start_with_notifier(
        &paths,
        Pickers {
            files: picks(Vec::new()),
            folder: || -> PickedFolder { Box::pin(std::future::ready(None)) },
        },
        None,
        |_| Ok(()),
        true,
    )
    .unwrap();
    let torrent = write_torrent(root.path(), "Forwarded file", 1);
    let id = TorrentId::from_info_hash([42; 20]);
    let magnet = format!("magnet:?xt=urn:btih:{id}&dn=Forwarded+magnet");
    run_scenario(
        app,
        &runtime,
        SNAPSHOT_DEADLINE,
        |mut torrents, driver| async move {
            assert!(!driver.window_visible().await.unwrap());
            let Acquired::Running(remote) = Instance::acquire(&paths).unwrap() else {
                panic!("app must own the data set");
            };
            forward(
                &remote,
                vec![Argument::File(torrent), Argument::Magnet(magnet)],
            )
            .await
            .unwrap();
            assert!(driver.window_visible().await.unwrap());
            torrents
                .wait_for(|rows| {
                    rows.len() == 2
                        && rows
                            .iter()
                            .all(|row| row.status.state == TorrentState::Paused)
                })
                .await
                .unwrap();
            let rows = torrents.borrow();
            assert!(rows.iter().any(|row| row.status.id == id));
            assert!(
                rows.iter()
                    .any(|row| row.status.name.as_deref() == Some("Forwarded file"))
            );
        },
    );
}

#[test]
fn closing_saves_geometry_and_the_next_start_restores_it() {
    init_testing();
    let (_root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let geometry = WindowGeometry {
        width: NonZeroU32::new(1150),
        height: NonZeroU32::new(732),
        maximized: true,
    };
    let expected = geometry.clone();
    let settings_paths = paths.clone();
    let app = start(&paths, picks(Vec::new())).unwrap();
    run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, driver| async move {
        driver.set_geometry(expected.clone()).await.unwrap();
        assert_eq!(driver.geometry().await.unwrap(), expected);
        assert_eq!(
            SettingsFile::load_logged(&settings_paths).unwrap().window,
            WindowGeometry::default()
        );
    });

    let saved = SettingsFile::load_logged(&paths).unwrap();
    assert_eq!(saved.window, geometry);
    assert!(!saved.bittorrent.dht);
    assert!(saved.behaviour.notify_on_finish);
    let app = start(&paths, picks(Vec::new())).unwrap();
    run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, driver| async move {
        assert_eq!(driver.geometry().await.unwrap(), geometry);
    });
}

#[test]
fn tray_close_keeps_the_app_running_and_saves_geometry() {
    init_testing();
    let (_root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let file = SettingsFile::new(&paths);
    let mut settings = SettingsFile::load_logged(&paths).unwrap();
    settings.behaviour.close_to_tray = true;
    file.save(&settings).unwrap();
    let app = App::start_with_notifier(
        &paths,
        Pickers {
            files: picks(Vec::new()),
            folder: || -> PickedFolder { Box::pin(std::future::ready(None)) },
        },
        None,
        |_| Ok(()),
        true,
    )
    .unwrap();
    let client = app.client().clone();
    let geometry = WindowGeometry {
        width: NonZeroU32::new(1140),
        height: NonZeroU32::new(747),
        maximized: true,
    };
    run_scenario(
        app,
        &runtime,
        SNAPSHOT_DEADLINE,
        |mut torrents, driver| async move {
            driver.set_geometry(geometry.clone()).await.unwrap();
            driver.request_close().await.unwrap();
            assert!(!driver.window_visible().await.unwrap());
            assert_eq!(SettingsFile::load_logged(&paths).unwrap().window, geometry);
            let id = client
                .add(
                    AddSource::TorrentFile(small_torrent("Added while hidden", 1)),
                    AddOptions {
                        save_path: settings.downloads.dir,
                        create_subfolder: false,
                        start_mode: StartMode::Paused,
                    },
                )
                .await
                .unwrap();
            torrents
                .wait_for(|torrents| torrents.iter().any(|torrent| torrent.status.id == id))
                .await
                .unwrap();
            driver.toggle_from_tray().await.unwrap();
            assert!(driver.window_visible().await.unwrap());
        },
    );
}

#[test]
fn stored_torrent_is_shown_and_restored_after_closing() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let app = start(&paths, picks(Vec::new())).expect("start desktop app");
    let id = add_paused(app.client(), &runtime, &root, "a", 1);
    let rows = run_until(app, &runtime, SNAPSHOT_DEADLINE, move |torrents| {
        torrents.iter().any(|torrent| torrent.status.id == id)
    });
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][column(ColumnId::NAME)], "a");

    let app = start(&paths, picks(Vec::new())).expect("restart desktop app");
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
    let app = start(&paths, picks(Vec::new())).expect("start desktop app");
    for (name, length) in [("a", 1), ("b", 2)] {
        add_paused(app.client(), &runtime, &root, name, length);
    }
    app.shutdown();

    let app = start(&paths, picks(Vec::new())).expect("restart desktop app");
    let rows = run_until(app, &runtime, SNAPSHOT_DEADLINE, |torrents| {
        torrents.len() == 2
    });
    assert_eq!(names(&rows), ["b", "a"]);
}

#[test]
fn widget_style_applies_on_save_and_survives_restart() {
    init_testing();
    let (_root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let app = start(&paths, picks(Vec::new())).expect("start desktop app");
    run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, driver| async move {
        assert_eq!(driver.style().await.unwrap(), WidgetStyle::Fluent);
        driver.click("Preferences…").await.unwrap();
        driver.choose("Widget style", "Cupertino").await.unwrap();
        driver.click("Apply").await.unwrap();
        assert_eq!(driver.style().await.unwrap(), WidgetStyle::Cupertino);
    });
    let saved = SettingsFile::load_logged(&paths).expect("load saved preferences");
    assert_eq!(saved.appearance.style, WidgetStyle::Cupertino);

    let app = start(&paths, picks(Vec::new())).expect("restart desktop app");
    run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, driver| async move {
        assert_eq!(driver.style().await.unwrap(), WidgetStyle::Cupertino);
        driver.click("Preferences…").await.unwrap();
        assert_eq!(
            driver.combo_value("Widget style").await.unwrap().as_deref(),
            Some("Cupertino")
        );
    });
}

#[test]
fn preferences_persist_and_redirect_subsequent_downloads() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let folder = root.path().join("new downloads");
    fs::create_dir(&folder).expect("create the selected folder");
    let picked_folder = folder.clone();
    let app = App::start_with_notifier(
        &paths,
        Pickers {
            files: picks(vec![write_torrent(root.path(), "a", 1)]),
            folder: move || -> PickedFolder {
                Box::pin(std::future::ready(Some(picked_folder.clone())))
            },
        },
        None,
        |_| Ok(()),
        false,
    )
    .expect("start desktop app");

    let selected = folder.clone();
    let settings_paths = paths.clone();
    run_scenario(
        app,
        &runtime,
        SNAPSHOT_DEADLINE,
        |mut snapshots, driver| async move {
            driver.click("Preferences…").await.unwrap();
            driver.select_tab("Downloads").await.unwrap();
            driver.click("Browse…").await.unwrap();
            while driver.editor_text("Save folder").await.unwrap().as_deref() != selected.to_str() {
                tokio::task::yield_now().await;
            }
            driver.select_tab("General").await.unwrap();
            driver.choose("Colour scheme", "Dark").await.unwrap();
            driver.click("Apply").await.unwrap();
            assert_eq!(driver.color_scheme().await.unwrap(), ColorScheme::Dark);
            driver.select_tab("Torrents").await.unwrap();
            driver.click("Size").await.unwrap();
            let saved = SettingsFile::load_logged(&settings_paths).expect("load saved preferences");
            assert_eq!(saved.downloads.dir, selected);
            assert_eq!(saved.appearance.color_scheme, ColorScheme::Dark);
            assert_eq!(saved.table.sort.expect("saved sort").column, "size");

            driver.click("Add torrent file…").await.unwrap();
            wait_for_state(&mut snapshots, |state| *state == TorrentState::Running).await;
            assert!(
                selected.join("a").is_file(),
                "torrent did not use {selected:?}"
            );
        },
    );
    assert!(!root.path().join("downloads/a").exists());

    let app = start(&paths, picks(Vec::new())).expect("restart desktop app");
    run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, driver| async move {
        assert_eq!(driver.color_scheme().await.unwrap(), ColorScheme::Dark);
        driver.click("Preferences…").await.unwrap();
        driver.select_tab("Downloads").await.unwrap();
        assert_eq!(
            driver.editor_text("Save folder").await.unwrap().as_deref(),
            folder.to_str()
        );
        driver.select_tab("General").await.unwrap();
        assert_eq!(
            driver
                .combo_value("Colour scheme")
                .await
                .unwrap()
                .as_deref(),
            Some("Dark")
        );
    });
}

#[test]
fn saving_a_listen_port_restarts_the_engine_in_place() {
    init_testing();
    let old = free_port();
    let (root, paths) = portable_root(old, None);
    let runtime = Runtime::new().unwrap();
    let app = start(&paths, picks(Vec::new())).unwrap();
    let id = add_paused(app.client(), &runtime, &root, "alpha", 1);
    let client = app.client().clone();
    let new = free_port();

    let rows = run_scenario(
        app,
        &runtime,
        SNAPSHOT_DEADLINE,
        |mut snapshots, driver| async move {
            wait_for_state(&mut snapshots, |state| *state == TorrentState::Paused).await;
            driver.click("Preferences…").await.unwrap();
            driver.select_tab("Connection").await.unwrap();
            driver
                .set_text("Listen port", &new.to_string())
                .await
                .unwrap();
            driver.click("Apply").await.unwrap();

            // The pause reply comes after the queued save and restart on the same actor.
            client.pause(id).await.unwrap();
            let _peer =
                TcpStream::connect((Ipv6Addr::LOCALHOST, new.get())).expect("new port listens");
            let _released =
                TcpListener::bind((Ipv6Addr::UNSPECIFIED, old.get())).expect("old port released");
            assert_eq!(snapshots.borrow()[0].status.id, id);
            assert_eq!(names(&shown_rows(&driver, 1).await), ["alpha"]);
        },
    );
    assert_eq!(names(&rows), ["alpha"]);
}

#[test]
fn saving_only_a_speed_limit_keeps_the_existing_peer_connection() {
    init_testing();
    let port = free_port();
    let (root, paths) = portable_root(port, None);
    let runtime = Runtime::new().unwrap();
    let app = start(&paths, picks(Vec::new())).unwrap();
    let id = add_paused(app.client(), &runtime, &root, "alpha", 1);
    let client = app.client().clone();

    run_scenario(
        app,
        &runtime,
        SNAPSHOT_DEADLINE,
        |mut snapshots, driver| async move {
            wait_for_state(&mut snapshots, |state| *state == TorrentState::Paused).await;
            let peer = TcpStream::connect((Ipv6Addr::LOCALHOST, port.get())).unwrap();
            peer.set_nonblocking(true).unwrap();
            driver.click("Preferences…").await.unwrap();
            driver.select_tab("Speed").await.unwrap();
            driver
                .set_text("Download limit (KiB/s)", "256")
                .await
                .unwrap();
            driver.click("Apply").await.unwrap();
            client.pause(id).await.unwrap();
            assert_eq!(
                peer.peek(&mut [0])
                    .expect_err("the peer still awaits its handshake")
                    .kind(),
                std::io::ErrorKind::WouldBlock
            );
        },
    );
    assert_eq!(
        SettingsFile::load_logged(&paths)
            .unwrap()
            .speed
            .download_limit,
        NonZeroU32::new(256)
    );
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
    let app = start(&paths, picks(picked)).expect("start desktop app");

    run_scenario(
        app,
        &runtime,
        SNAPSHOT_DEADLINE,
        |mut snapshots, driver| async move {
            driver
                .click("Add torrent file…")
                .await
                .expect("click Add torrent file…");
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
fn start_paused_preference_applies_to_torrent_files() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let app =
        start(&paths, picks(vec![write_torrent(root.path(), "a", 1)])).expect("start desktop app");

    run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, driver| async move {
        driver.click("Preferences…").await.unwrap();
        driver.select_tab("Downloads").await.unwrap();
        driver.toggle("Start torrents paused").await.unwrap();
        driver.click("Apply").await.unwrap();
        driver.click("Add torrent file…").await.unwrap();
        wait_for_shown_state(&driver, |state| state == Activity::Paused.label()).await;
    });
    let saved = SettingsFile::load_logged(&paths).expect("load saved preferences");
    assert!(saved.downloads.start_paused);
}

#[test]
fn start_paused_setting_applies_to_magnets() {
    init_testing();
    let (_root, paths) = portable_root(free_port(), None);
    let mut settings = SettingsFile::load_logged(&paths).expect("load settings");
    settings.downloads.start_paused = true;
    SettingsFile::new(&paths)
        .save(&settings)
        .expect("save settings");
    let runtime = Runtime::new().expect("test runtime");
    let app = start(&paths, picks(Vec::new())).expect("start desktop app");
    let id = TorrentId::from_info_hash([1; 20]);

    run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, driver| async move {
        driver.click("Add magnet link…").await.unwrap();
        driver
            .set_text("Magnet links", &format!("magnet:?xt=urn:btih:{id}"))
            .await
            .unwrap();
        driver.click("Add").await.unwrap();
        wait_for_shown_state(&driver, |state| state == Activity::Paused.label()).await;
    });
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
    let app = start(&paths, picks(picked)).expect("start desktop app");

    let rows = run_scenario(
        app,
        &runtime,
        SNAPSHOT_DEADLINE,
        |mut snapshots, driver| async move {
            driver
                .click("Add torrent file…")
                .await
                .expect("click Add torrent file…");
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
fn corrupt_torrent_add_shows_a_status_bar_failure() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let corrupt = root.path().join("corrupt.torrent");
    fs::write(&corrupt, b"not a torrent").expect("write corrupt torrent file");
    let app = start(&paths, picks(vec![corrupt])).expect("start desktop app");

    run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, driver| async move {
        driver
            .click("Add torrent file…")
            .await
            .expect("click Add torrent file…");
        let failure = loop {
            if let Some(text) = driver
                .text_value("Action failure")
                .await
                .expect("read status bar")
            {
                break text;
            }
        };
        assert!(
            failure.starts_with("Could not add torrent file: "),
            "{failure}"
        );
        assert!(
            failure.contains("corrupt.torrent: the engine failed: "),
            "{failure}"
        );
    });
}

#[test]
fn toolbar_resumes_and_pauses_the_selected_torrent() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let app = start(&paths, picks(Vec::new())).expect("start desktop app");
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
    let app = start(&paths, picks(Vec::new())).expect("start desktop app");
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
    let app = start(&paths, picks(Vec::new())).expect("start desktop app");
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

    let app = start(&paths, picks(Vec::new())).expect("restart desktop app");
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
    let app = start(&paths, picks(Vec::new())).expect("start desktop app");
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

    let app = start(&paths, picks(Vec::new())).expect("restart desktop app");
    let rows = run_until(app, &runtime, SNAPSHOT_DEADLINE, |torrents| {
        torrents.len() == 2
    });
    assert_eq!(names(&rows), ["b", "a"]);
}

#[test]
fn edited_column_layout_is_saved_and_restored_after_restart() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let app = start(&paths, picks(Vec::new())).expect("start desktop app");
    add_paused(app.client(), &runtime, &root, "example", 2);

    let edited = run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, driver| async move {
        let before = shown_rows(&driver, 1).await;
        driver
            .open_header_menu("Name")
            .await
            .expect("open the column menu");
        driver.toggle("Size").await.expect("hide Size");
        driver.click("Done").await.expect("close the column menu");
        let mut expected = before;
        expected[0].remove(column(ColumnId::SIZE));
        assert_eq!(
            driver.cell_texts().await.expect("read edited rows"),
            expected
        );
    });
    let saved = SettingsFile::load_logged(&paths).expect("reload settings from disk");
    let size = &saved.table.columns[column(ColumnId::SIZE)];
    assert_eq!(size.id, "size");
    assert!(!size.visible);

    let app = start(&paths, picks(Vec::new())).expect("restart desktop app");
    let restored = run_until(app, &runtime, SNAPSHOT_DEADLINE, |torrents| {
        torrents.len() == 1
    });
    // Engine activity may differ while the restored torrent initializes.
    assert_eq!(restored[0].len(), edited[0].len());
    assert_eq!(restored[0][..2], edited[0][..2]);
}

#[test]
fn selected_torrent_stays_selected_after_sorting() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("test runtime");
    let app = start(&paths, picks(Vec::new())).expect("start desktop app");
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
fn queue_shows_the_second_running_add_as_queued() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let file = SettingsFile::new(&paths);
    let mut settings = SettingsFile::load_logged(&paths).unwrap();
    settings.queue.max_downloads = NonZeroU16::MIN;
    file.save(&settings).unwrap();
    let runtime = Runtime::new().unwrap();
    let app = start(&paths, picks(Vec::new())).unwrap();
    for (name, length) in [("alpha", 1), ("beta", 2)] {
        runtime
            .block_on(app.client().add(
                AddSource::TorrentFile(small_torrent(name, length)),
                AddOptions {
                    save_path: root.path().join("downloads"),
                    create_subfolder: false,
                    start_mode: StartMode::Running,
                },
            ))
            .unwrap();
    }
    run_scenario(
        app,
        &runtime,
        SNAPSHOT_DEADLINE,
        |mut snapshots, driver| async move {
            snapshots
                .wait_for(|rows| {
                    rows.len() == 2
                        && rows[0].status.state == TorrentState::Running
                        && rows[1].status.state == TorrentState::Queued
                })
                .await
                .unwrap();
            loop {
                let rows = shown_rows(&driver, 2).await;
                if rows[1][column(ColumnId::STATE)] == "Queued" {
                    assert_eq!(names(&rows), ["alpha", "beta"]);
                    assert_eq!(rows[1][column(ColumnId::QUEUE_POSITION)], "2");
                    break;
                }
            }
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
    let app = start(&paths, picks(Vec::new())).expect("start desktop app");
    let id = runtime
        .block_on(app.client().add(
            AddSource::TorrentFile(torrent.as_bytes().expect("torrent serialises").to_vec()),
            AddOptions {
                save_path: root.path().join("downloads"),
                create_subfolder: false,
                start_mode: StartMode::Running,
            },
        ))
        .expect("add running torrent");
    let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, port.get()));
    let _seeder = runtime.block_on(connect_peer(seed_dir.path(), &torrent, peer));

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

#[test]
fn add_peers_dialog_connects_only_after_valid_submission() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().unwrap();
    let seed_dir = tempfile::tempdir().unwrap();
    let (content, torrent) = runtime.block_on(payload_torrent(seed_dir.path()));
    let (_seeder, peer) = runtime.block_on(listening_seed(seed_dir.path(), &torrent));
    let app = start(&paths, picks(Vec::new())).unwrap();
    let client = app.client().clone();
    let id = runtime
        .block_on(client.add(
            AddSource::TorrentFile(torrent.as_bytes().unwrap().to_vec()),
            AddOptions {
                save_path: root.path().join("downloads"),
                create_subfolder: false,
                start_mode: StartMode::Running,
            },
        ))
        .unwrap();
    run_scenario(
        app,
        &runtime,
        DOWNLOAD_DEADLINE,
        |mut snapshots, driver| async move {
            snapshots
                .wait_for(|torrents| {
                    torrents.iter().any(|torrent| {
                        torrent.status.id == id && torrent.status.state == TorrentState::Running
                    })
                })
                .await
                .unwrap();
            shown_rows(&driver, 1).await;
            driver.open_row_menu(PAYLOAD_NAME).await.unwrap();
            driver.click_menu_item("Add peers…").await.unwrap();
            driver
                .set_text("Peer addresses", &format!("{peer}\nnot-an-address"))
                .await
                .unwrap();
            driver.click("Add").await.unwrap();
            assert!(
                driver
                    .editor_text("Peer addresses")
                    .await
                    .unwrap()
                    .is_some()
            );
            assert_eq!(client.details(id).await.unwrap().peers.len(), 0);
            assert_eq!(snapshots.borrow()[0].status.done, 0);
            driver
                .set_text("Peer addresses", &peer.to_string())
                .await
                .unwrap();
            driver.click("Add").await.unwrap();
            assert!(
                driver
                    .editor_text("Peer addresses")
                    .await
                    .unwrap()
                    .is_none()
            );
            snapshots
                .wait_for(|torrents| {
                    torrents.iter().any(|torrent| {
                        let status = &torrent.status;
                        status.id == id && status.size > 0 && status.done == status.size
                    })
                })
                .await
                .unwrap();
        },
    );
    assert_eq!(
        fs::read(root.path().join("downloads").join(PAYLOAD_NAME)).unwrap(),
        content
    );
}

#[test]
fn seeding_ratio_goal_pauses_after_uploading_to_a_loopback_peer() {
    init_testing();
    let port = free_port();
    let (_root, paths) = portable_root(port, None);
    let file = SettingsFile::new(&paths);
    let mut settings = SettingsFile::load_logged(&paths).unwrap();
    settings.seeding.ratio = Some("0.01".parse().unwrap());
    file.save(&settings).unwrap();
    let runtime = Runtime::new().expect("peer runtime");
    let (_, torrent) = runtime.block_on(payload_torrent(&settings.downloads.dir));
    let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, port.get()));
    let receiver = tempfile::tempdir().unwrap();
    let app = start(&paths, picks(Vec::new())).expect("start desktop app");
    let id = runtime
        .block_on(app.client().add(
            AddSource::TorrentFile(torrent.as_bytes().expect("torrent serialises").to_vec()),
            AddOptions {
                save_path: settings.downloads.dir,
                create_subfolder: false,
                start_mode: StartMode::Running,
            },
        ))
        .expect("add seed");
    let rows = run_scenario(
        app,
        &runtime,
        DOWNLOAD_DEADLINE,
        |mut snapshots, driver| async move {
            wait_for_shown_state(&driver, |state| state == Activity::Seeding.label()).await;
            let _downloader = connect_peer(receiver.path(), &torrent, peer).await;
            snapshots
                .wait_for(|torrents| {
                    matches!(torrents.as_slice(), [torrent]
                        if torrent.status.id == id && torrent.uploaded > 0
                        && torrent.status.state == TorrentState::Paused)
                })
                .await
                .expect("seed paused after uploading");
            wait_for_shown_state(&driver, |state| state == Activity::Paused.label()).await;
        },
    );
    assert_eq!(rows[0][column(ColumnId::PROGRESS)], "100.0%");
    assert_eq!(rows[0][column(ColumnId::STATE)], "Paused");
    let db = torrentide_core::Database::open(&paths).unwrap();
    assert!(db.torrents().unwrap()[0].goal_reached);
}

#[test]
fn magnet_dialog_download_from_a_peer_reaches_seeding() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().expect("seeder runtime");
    let seed_dir = tempfile::tempdir().expect("seeder dir");
    let (content, torrent) = runtime.block_on(payload_torrent(seed_dir.path()));
    let (_seeder, peer) = runtime.block_on(listening_seed(seed_dir.path(), &torrent));
    let id = TorrentId::from_info_hash(torrent.info_hash().0);
    let link = format!("magnet:?xt=urn:btih:{id}&x.pe={peer}");
    let app = start(&paths, picks(Vec::new())).expect("start desktop app");

    let rows = run_scenario(
        app,
        &runtime,
        DOWNLOAD_DEADLINE,
        |mut snapshots, driver| async move {
            driver
                .click("Add magnet link…")
                .await
                .expect("open magnet dialog");
            driver
                .set_text("Magnet links", &link)
                .await
                .expect("enter magnet link");
            driver.click("Add").await.expect("submit magnet link");
            snapshots
                .wait_for(|torrents| {
                    matches!(torrents.as_slice(), [torrent] if torrent.status.id == id
                    && torrent.status.state == TorrentState::Running
                    && torrent.status.size > 0
                    && torrent.status.done >= torrent.status.size)
                })
                .await
                .expect("download completed");
            wait_for_shown_state(&driver, |state| state == Activity::Seeding.label()).await;
        },
    );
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

#[test]
fn completion_notifies_when_enabled_in_preferences() {
    completion_notification(true);
}

#[test]
fn completion_stays_quiet_when_disabled_in_preferences() {
    completion_notification(false);
}

fn completion_notification(enabled: bool) {
    init_testing();
    let (_root, paths) = portable_root(free_port(), None);
    let file = SettingsFile::new(&paths);
    let mut settings = SettingsFile::load_logged(&paths).unwrap();
    settings.behaviour.notify_on_finish = !enabled;
    file.save(&settings).unwrap();

    let runtime = Runtime::new().unwrap();
    let seed_dir = tempfile::tempdir().unwrap();
    let (_, torrent) = runtime.block_on(payload_torrent(seed_dir.path()));
    let (_seeder, peer) = runtime.block_on(listening_seed(seed_dir.path(), &torrent));
    let id = TorrentId::from_info_hash(torrent.info_hash().0);
    let link = format!("magnet:?xt=urn:btih:{id}&x.pe={peer}");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let names = Arc::clone(&recorded);
    let app = start_recording(&paths, picks(Vec::new()), move |name| {
        names.lock().unwrap().push(name.to_owned());
        Ok(())
    })
    .unwrap();
    run_scenario(
        app,
        &runtime,
        DOWNLOAD_DEADLINE,
        |mut snapshots, driver| async move {
            driver.click("Preferences…").await.unwrap();
            driver
                .toggle("Notify when a download finishes")
                .await
                .unwrap();
            driver.click("Apply").await.unwrap();
            driver.click("Add magnet link…").await.unwrap();
            driver.set_text("Magnet links", &link).await.unwrap();
            driver.click("Add").await.unwrap();
            wait_for_state(&mut snapshots, |state| *state == TorrentState::Running).await;
            wait_for_shown_state(&driver, |state| state == Activity::Seeding.label()).await;
        },
    );
    let expected: &[&str] = if enabled { &[PAYLOAD_NAME] } else { &[] };
    assert_eq!(*recorded.lock().unwrap(), expected);
    assert_eq!(
        SettingsFile::load_logged(&paths)
            .unwrap()
            .behaviour
            .notify_on_finish,
        enabled
    );
}

async fn open_details(driver: &Driver, name: &str) {
    shown_rows(driver, 1).await;
    driver.select_row(name).await.unwrap();
    driver.click("Details").await.unwrap();
}

// The pane fills the Options tab once the client answers, which the scenario cannot observe.
async fn wait_for_editor(driver: &Driver, label: &str, text: &str) {
    while driver.editor_text(label).await.unwrap().as_deref() != Some(text) {}
}

async fn wait_for_overrides(client: &Client, id: TorrentId, expected: &TorrentOverrides) {
    while client.details(id).await.unwrap().overrides != *expected {}
}

#[test]
fn download_first_rules_and_file_edits_survive_restart() {
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let settings_file = SettingsFile::new(&paths);
    let mut settings = SettingsFile::load_logged(&paths).unwrap();
    settings.downloads.download_first = vec!["mkv".parse().unwrap()];
    settings_file.save(&settings).unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    let runtime = Runtime::new().unwrap();
    let torrent = runtime.block_on(multi_file_torrent(&source));
    let app = start(&paths, picks(Vec::new())).unwrap();
    let client = app.client().clone();
    let id = runtime
        .block_on(client.add(
            AddSource::TorrentFile(torrent.as_bytes().unwrap().to_vec()),
            AddOptions {
                save_path: settings.downloads.dir,
                create_subfolder: false,
                start_mode: StartMode::Paused,
            },
        ))
        .unwrap();
    run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, driver| async move {
        let files = client.details(id).await.unwrap().files;
        let mkv = files
            .iter()
            .find(|file| file.path.ends_with(MULTI_FILE_NAMES[1]))
            .unwrap();
        assert!(mkv.download_first);
        assert_eq!(files.iter().filter(|file| file.download_first).count(), 1);
        let label = format!("Priority for {}", mkv.path.display());
        open_details(&driver, "source").await;
        driver.select_tab("Files").await.unwrap();
        // Cycle from positive priority (+1 from extension rule) -> Low (-10) -> Normal (0).
        loop {
            match driver.click(&label).await {
                Ok(()) => break,
                Err(torrentide_gui::DriveError::NotFound(_)) => {}
                Err(error) => panic!("{error}"),
            }
        }
        driver.click(&label).await.unwrap();
        while client
            .details(id)
            .await
            .unwrap()
            .files
            .iter()
            .any(|file| file.download_first)
        {}
    });

    let app = start(&paths, picks(Vec::new())).unwrap();
    let client = app.client().clone();
    run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, _| async move {
        let files = client.details(id).await.unwrap().files;
        assert_eq!(files.len(), MULTI_FILE_NAMES.len());
        assert!(files.iter().all(|file| !file.download_first));
    });
}

#[test]
fn preferences_accent_color_persists_to_settings() {
    init_testing();
    let (_root, paths) = portable_root(free_port(), None);
    let app = start(&paths, picks(Vec::new())).unwrap();
    let runtime = Runtime::new().unwrap();
    run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, driver| async move {
        driver.click("Preferences…").await.unwrap();
        driver.choose("Accent colour", "Purple").await.unwrap();
        driver.click("Apply").await.unwrap();
        driver.click("Close").await.unwrap();
    });
    let saved = SettingsFile::load_logged(&paths).unwrap();
    assert_eq!(
        saved.appearance.accent,
        torrentide_core::AccentColor::Purple
    );
}

#[test]
fn torrent_options_persist_across_restart_until_cleared() {
    const DOWNLOAD: &str = "Torrent download limit (KiB/s)";
    const RATIO_GOAL: &str = "Torrent seeding ratio goal";
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().unwrap();
    let app = start(&paths, picks(Vec::new())).unwrap();
    let id = add_paused(app.client(), &runtime, &root, "alpha", 1);
    let client = app.client().clone();
    let edited = TorrentOverrides {
        speed: Speed {
            download_limit: NonZeroU32::new(48),
            upload_limit: None,
        },
        ratio: Goal::Disabled,
        ..TorrentOverrides::default()
    };
    let expected = edited.clone();
    run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, driver| async move {
        let saved = TorrentOverrides {
            speed: Speed {
                download_limit: NonZeroU32::new(16),
                upload_limit: None,
            },
            ..TorrentOverrides::default()
        };
        client.set_overrides(id, saved).await.unwrap();
        open_details(&driver, "alpha").await;
        driver.select_tab("Options").await.unwrap();
        wait_for_editor(&driver, DOWNLOAD, "16").await;
        driver.set_text(DOWNLOAD, "48").await.unwrap();
        driver.choose(RATIO_GOAL, "No goal").await.unwrap();
        driver.click("Apply torrent options").await.unwrap();
        wait_for_overrides(&client, id, &expected).await;
    });

    let app = start(&paths, picks(Vec::new())).unwrap();
    let client = app.client().clone();
    run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, driver| async move {
        assert_eq!(client.details(id).await.unwrap().overrides, edited);
        open_details(&driver, "alpha").await;
        driver.select_tab("Options").await.unwrap();
        wait_for_editor(&driver, DOWNLOAD, "48").await;
        assert_eq!(
            driver.combo_value(RATIO_GOAL).await.unwrap().as_deref(),
            Some("No goal")
        );
        driver.set_text(DOWNLOAD, "").await.unwrap();
        driver.choose(RATIO_GOAL, "Use global").await.unwrap();
        driver.click("Apply torrent options").await.unwrap();
        wait_for_overrides(&client, id, &TorrentOverrides::default()).await;
    });

    let app = start(&paths, picks(Vec::new())).unwrap();
    let client = app.client().clone();
    run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, _| async move {
        assert_eq!(
            client.details(id).await.unwrap().overrides,
            TorrentOverrides::default()
        );
    });
}

#[test]
fn tracker_edits_from_the_details_pane_survive_restart() {
    const TRACKER: &str = "udp://tracker.example:6969/announce";
    init_testing();
    let (root, paths) = portable_root(free_port(), None);
    let runtime = Runtime::new().unwrap();
    let app = start(&paths, picks(Vec::new())).unwrap();
    let id = add_paused(app.client(), &runtime, &root, "alpha", 1);
    let client = app.client().clone();
    run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, driver| async move {
        open_details(&driver, "alpha").await;
        driver.select_tab("Trackers").await.unwrap();
        // Loading the torrent into the pane resets the editor, and applying is ignored before that.
        while client.details(id).await.unwrap().trackers.is_empty() {
            driver.set_text("Tracker URLs", TRACKER).await.unwrap();
            driver.click("Apply trackers").await.unwrap();
        }
    });

    let app = start(&paths, picks(Vec::new())).unwrap();
    let client = app.client().clone();
    run_scenario(app, &runtime, SNAPSHOT_DEADLINE, |_, _| async move {
        let urls: Vec<_> = client
            .details(id)
            .await
            .unwrap()
            .trackers
            .into_iter()
            .map(|tracker| tracker.url.to_string())
            .collect();
        assert_eq!(urls, [TRACKER]);
    });
}
