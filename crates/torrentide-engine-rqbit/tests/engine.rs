//! `RqbitEngine` against isolated sessions, with peer connections limited to loopback.

use std::{
    collections::{BTreeSet, HashSet},
    fs,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener},
    num::{NonZeroU16, NonZeroU32},
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};

use librqbit::{
    CreateTorrentResult, DhtSessionConfig, ListenerOptions, ManagedTorrent, Session,
    SessionOptions, SessionPersistenceConfig, dht::Id20,
};
use torrentide_core::{
    AddOptions, AddSource, ClientHandle, Database, Engine, EngineError, Magnet, Paths, RemoveMode,
    Settings, Speed, StartMode, TorrentId, TorrentState, TorrentStatus, Tracker, TrackerState,
    Transport, Url,
};
use torrentide_engine_rqbit::RqbitEngine;
use torrentide_testkit::{
    HttpTracker, MULTI_FILE_NAMES, PAYLOAD_NAME, TrackerReply, connect_peer, isolated_session,
    listening_seed, multi_file_torrent, payload_torrent,
};

struct Fixture {
    engine: RqbitEngine,
    torrent_file: Vec<u8>,
    id: TorrentId,
    payload_size: u64,
    dir: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let (payload, torrent) = payload_torrent(dir.path()).await;
    Fixture {
        engine: RqbitEngine::new(isolated_session(dir.path(), None).await),
        torrent_file: torrent.as_bytes().unwrap().to_vec(),
        id: TorrentId::from_info_hash(torrent.info_hash().0),
        payload_size: u64::try_from(payload.len()).unwrap(),
        dir,
    }
}

fn add_paused(fixture: &Fixture) -> impl Future<Output = Result<TorrentId, EngineError>> {
    fixture.engine.add(
        AddSource::TorrentFile(fixture.torrent_file.clone()),
        AddOptions {
            save_path: fixture.dir.path().to_owned(),
            create_subfolder: false,
            start_mode: StartMode::Paused,
        },
    )
}

fn payload_exists(dir: &Path) -> bool {
    dir.join(PAYLOAD_NAME).try_exists().unwrap()
}

fn status(engine: &RqbitEngine, id: TorrentId) -> Option<TorrentStatus> {
    engine.snapshot().into_iter().find(|status| status.id == id)
}

fn state(engine: &RqbitEngine, id: TorrentId) -> Option<TorrentState> {
    status(engine, id).map(|status| status.state)
}

/// Polls until the torrent reaches `expected`: the hash check runs in the background.
// TODO: wait on engine events instead of polling once the engine reports them.
async fn wait_for_state(engine: &RqbitEngine, id: TorrentId, expected: TorrentState) {
    wait_for_status(engine, id, Duration::from_secs(10), |s| s.state == expected).await;
}

async fn wait_for_status(
    engine: &RqbitEngine,
    id: TorrentId,
    deadline: Duration,
    ready: impl Fn(&TorrentStatus) -> bool,
) -> TorrentStatus {
    tokio::time::timeout(deadline, async {
        loop {
            if let Some(status) = status(engine, id).filter(&ready) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "torrent {id} did not reach expected status: {:?}",
            status(engine, id)
        )
    })
}

#[tokio::test]
async fn add_returns_the_info_hash() {
    let fixture = fixture().await;

    assert_eq!(add_paused(&fixture).await.unwrap(), fixture.id);
}

#[tokio::test]
async fn torrent_id_is_the_id_add_returns() {
    let fixture = fixture().await;

    let id = fixture
        .engine
        .torrent_id(&AddSource::TorrentFile(fixture.torrent_file.clone()))
        .unwrap();

    assert_eq!(fixture.engine.snapshot(), Vec::new());
    assert_eq!(id, fixture.id);
    assert_eq!(add_paused(&fixture).await.unwrap(), id);
}

#[tokio::test]
async fn torrent_id_rejects_invalid_metadata() {
    let fixture = fixture().await;

    let error = fixture
        .engine
        .torrent_id(&AddSource::TorrentFile(b"not bencode".to_vec()))
        .unwrap_err();

    assert!(matches!(error, EngineError::Backend(_)));
}

#[tokio::test(flavor = "multi_thread")]
async fn adds_magnet_before_fetching_metadata_from_peer() {
    let seed_dir = tempfile::tempdir().unwrap();
    let (payload, torrent) = payload_torrent(seed_dir.path()).await;
    let (_seeder, addr) = listening_seed(seed_dir.path(), &torrent).await;
    let id = TorrentId::from_info_hash(torrent.info_hash().0);
    let magnet: Magnet = format!("magnet:?xt=urn:btih:{id}&dn=wrong-name&x.pe={addr}")
        .parse()
        .unwrap();

    let leech_dir = tempfile::tempdir().unwrap();
    let engine = RqbitEngine::new(isolated_session(leech_dir.path(), None).await);
    let magnet_id = magnet.id();
    let source = AddSource::Magnet(magnet);
    assert_eq!(engine.torrent_id(&source).unwrap(), magnet_id);
    let added = add_magnet(&engine, leech_dir.path(), source, StartMode::Running)
        .await
        .unwrap();

    assert_eq!(added, id);
    let first = status(&engine, id).expect("magnet visible immediately");
    let size = u64::try_from(payload.len()).unwrap();
    if first.state == TorrentState::FetchingMetadata {
        assert_eq!(first.name.as_deref(), Some("wrong-name"));
        assert_eq!(first.size, 0);
    } else {
        assert_eq!(first.name.as_deref(), Some(PAYLOAD_NAME));
        assert_eq!(first.size, size);
    }
    wait_for_metadata(&engine, id, size).await;
    engine.stop().await;
}

async fn wait_for_metadata(engine: &RqbitEngine, id: TorrentId, size: u64) {
    wait_for_status(engine, id, Duration::from_secs(60), |s| {
        s.state != TorrentState::FetchingMetadata
            && s.name.as_deref() == Some(PAYLOAD_NAME)
            && s.size == size
    })
    .await;
}

async fn add_magnet(
    engine: &RqbitEngine,
    path: &Path,
    source: AddSource,
    start_mode: StartMode,
) -> Result<TorrentId, EngineError> {
    tokio::time::timeout(
        Duration::from_secs(5),
        engine.add(
            source,
            AddOptions {
                save_path: path.to_owned(),
                create_subfolder: false,
                start_mode,
            },
        ),
    )
    .await
    .expect("adding a magnet does not wait for peers")
}

#[tokio::test]
async fn magnet_without_peer_source_fails() {
    let dir = tempfile::tempdir().unwrap();
    let engine = RqbitEngine::new(isolated_session(dir.path(), None).await);
    let id = TorrentId::from_info_hash([1; 20]);
    let magnet = format!("magnet:?xt=urn:btih:{id}&dn=Pending")
        .parse()
        .unwrap();
    let added = add_magnet(
        &engine,
        dir.path(),
        AddSource::Magnet(magnet),
        StartMode::Running,
    )
    .await
    .unwrap();

    assert_eq!(added, id);
    let failed = wait_for_status(&engine, id, Duration::from_secs(10), |s| {
        matches!(&s.state, TorrentState::Failed(error) if error.contains("no known way to resolve peers"))
    })
    .await;
    assert_eq!(failed.name.as_deref(), Some("Pending"));
}

#[tokio::test(flavor = "multi_thread")]
async fn magnet_added_paused_waits_for_resume() {
    let seed_dir = tempfile::tempdir().unwrap();
    let (payload, torrent) = payload_torrent(seed_dir.path()).await;
    let (_seeder, addr) = listening_seed(seed_dir.path(), &torrent).await;
    let id = TorrentId::from_info_hash(torrent.info_hash().0);
    let magnet = format!("magnet:?xt=urn:btih:{id}&x.pe={addr}")
        .parse()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let engine = RqbitEngine::new(isolated_session(dir.path(), None).await);

    assert_eq!(
        add_magnet(
            &engine,
            dir.path(),
            AddSource::Magnet(magnet),
            StartMode::Paused
        )
        .await
        .unwrap(),
        id
    );
    let paused = status(&engine, id).unwrap();
    assert_eq!(paused.state, TorrentState::Paused);
    assert_eq!(paused.name, None);
    assert_eq!(paused.size, 0);

    engine.resume(id).await.unwrap();
    wait_for_metadata(&engine, id, u64::try_from(payload.len()).unwrap()).await;
    engine.stop().await;
}

fn unresponsive_peer() -> (TcpListener, Magnet) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let id = TorrentId::from_info_hash([1; 20]);
    let addr = listener.local_addr().unwrap();
    let magnet = format!("magnet:?xt=urn:btih:{id}&x.pe={addr}")
        .parse()
        .unwrap();
    (listener, magnet)
}

#[tokio::test]
async fn pending_magnet_can_be_paused_and_removed() {
    let (_listener, magnet) = unresponsive_peer();
    let dir = tempfile::tempdir().unwrap();
    let engine = RqbitEngine::new(isolated_session(dir.path(), None).await);
    let id = add_magnet(
        &engine,
        dir.path(),
        AddSource::Magnet(magnet),
        StartMode::Running,
    )
    .await
    .unwrap();

    assert_eq!(state(&engine, id), Some(TorrentState::FetchingMetadata));
    engine.pause(id).await.unwrap();
    assert_eq!(state(&engine, id), Some(TorrentState::Paused));
    engine.resume(id).await.unwrap();
    assert_eq!(state(&engine, id), Some(TorrentState::FetchingMetadata));
    engine.remove(id, RemoveMode::KeepFiles).await.unwrap();
    assert_eq!(status(&engine, id), None);
    assert!(matches!(
        engine.remove(id, RemoveMode::KeepFiles).await,
        Err(EngineError::UnknownTorrent(missing)) if missing == id
    ));
}

#[tokio::test]
async fn adding_a_pending_magnet_twice_is_rejected() {
    let (_listener, magnet) = unresponsive_peer();
    let dir = tempfile::tempdir().unwrap();
    let engine = RqbitEngine::new(isolated_session(dir.path(), None).await);
    let id = add_magnet(
        &engine,
        dir.path(),
        AddSource::Magnet(magnet.clone()),
        StartMode::Running,
    )
    .await
    .unwrap();
    assert!(matches!(
        add_magnet(&engine, dir.path(), AddSource::Magnet(magnet), StartMode::Running).await,
        Err(EngineError::AlreadyAdded(duplicate)) if duplicate == id
    ));
    engine.stop().await;
}

#[tokio::test]
async fn adding_a_torrent_twice_is_rejected() {
    let fixture = fixture().await;
    add_paused(&fixture).await.unwrap();

    let error = add_paused(&fixture).await.unwrap_err();

    assert!(matches!(error, EngineError::AlreadyAdded(id) if id == fixture.id));
}

#[tokio::test]
async fn removing_an_unknown_torrent_is_rejected() {
    let fixture = fixture().await;

    let error = fixture
        .engine
        .remove(fixture.id, RemoveMode::KeepFiles)
        .await
        .unwrap_err();

    assert!(matches!(error, EngineError::UnknownTorrent(id) if id == fixture.id));
}

#[tokio::test]
async fn remove_keeping_files_forgets_the_torrent_only() {
    let fixture = fixture().await;
    add_paused(&fixture).await.unwrap();

    fixture
        .engine
        .remove(fixture.id, RemoveMode::KeepFiles)
        .await
        .unwrap();

    assert!(payload_exists(fixture.dir.path()));
    assert_eq!(add_paused(&fixture).await.unwrap(), fixture.id);
}

#[tokio::test]
async fn remove_deleting_files_deletes_the_payload() {
    let fixture = fixture().await;
    add_paused(&fixture).await.unwrap();

    fixture
        .engine
        .remove(fixture.id, RemoveMode::DeleteFiles)
        .await
        .unwrap();

    assert!(!payload_exists(fixture.dir.path()));
}

#[tokio::test]
async fn torrent_added_paused_is_checked_then_paused() {
    let fixture = fixture().await;

    add_paused(&fixture).await.unwrap();

    wait_for_state(&fixture.engine, fixture.id, TorrentState::Paused).await;
}

#[tokio::test]
async fn snapshot_reports_name_size_and_progress() {
    let fixture = fixture().await;
    let id = add_paused(&fixture).await.unwrap();
    wait_for_state(&fixture.engine, id, TorrentState::Paused).await;

    fixture.engine.resume(id).await.unwrap();
    wait_for_state(&fixture.engine, id, TorrentState::Running).await;
    let running = status(&fixture.engine, id).expect("running torrent in snapshot");
    assert_eq!(running.name.as_deref(), Some(PAYLOAD_NAME));
    assert_eq!(running.size, fixture.payload_size);
    assert_eq!(running.done, fixture.payload_size);

    fixture.engine.pause(id).await.unwrap();
    wait_for_state(&fixture.engine, id, TorrentState::Paused).await;
    let paused = status(&fixture.engine, id).expect("paused torrent in snapshot");
    assert_eq!(paused.download_rate, 0);
    assert_eq!(paused.upload_rate, 0);
    assert_eq!(paused.session_uploaded, 0);
}

#[tokio::test]
async fn resume_runs_and_pause_stops_the_torrent() {
    let fixture = fixture().await;
    add_paused(&fixture).await.unwrap();
    wait_for_state(&fixture.engine, fixture.id, TorrentState::Paused).await;

    fixture.engine.resume(fixture.id).await.unwrap();
    wait_for_state(&fixture.engine, fixture.id, TorrentState::Running).await;

    fixture.engine.pause(fixture.id).await.unwrap();
    wait_for_state(&fixture.engine, fixture.id, TorrentState::Paused).await;
}

#[tokio::test]
async fn pause_and_resume_are_idempotent() {
    let fixture = fixture().await;
    add_paused(&fixture).await.unwrap();
    wait_for_state(&fixture.engine, fixture.id, TorrentState::Paused).await;

    fixture.engine.pause(fixture.id).await.unwrap();
    assert_eq!(
        state(&fixture.engine, fixture.id),
        Some(TorrentState::Paused)
    );

    fixture.engine.resume(fixture.id).await.unwrap();
    wait_for_state(&fixture.engine, fixture.id, TorrentState::Running).await;
    fixture.engine.resume(fixture.id).await.unwrap();
    assert_eq!(
        state(&fixture.engine, fixture.id),
        Some(TorrentState::Running)
    );
}

#[tokio::test]
async fn pausing_or_resuming_an_unknown_torrent_is_rejected() {
    let fixture = fixture().await;

    let pause = fixture.engine.pause(fixture.id).await.unwrap_err();
    let resume = fixture.engine.resume(fixture.id).await.unwrap_err();

    assert!(matches!(pause, EngineError::UnknownTorrent(id) if id == fixture.id));
    assert!(matches!(resume, EngineError::UnknownTorrent(id) if id == fixture.id));
}

fn test_setup() -> (tempfile::TempDir, Paths, Settings) {
    let root = tempfile::tempdir().expect("temp dir");
    let paths = Paths::portable(root.path());
    let mut settings = Settings::first_run(&paths);
    settings.downloads.dir = paths.data_dir().join("downloads");
    settings.bittorrent.dht = false;
    settings.bittorrent.lsd = false;
    settings.connection.port_forwarding = false;
    fs::create_dir_all(&settings.downloads.dir).expect("downloads dir created");
    (root, paths, settings)
}

fn reserved_port() -> (TcpListener, NonZeroU16) {
    let listener = TcpListener::bind((Ipv6Addr::UNSPECIFIED, 0)).unwrap();
    let port = NonZeroU16::new(listener.local_addr().unwrap().port()).unwrap();
    (listener, port)
}

async fn add_seed(engine: &RqbitEngine, settings: &Settings) -> TorrentId {
    let (_, torrent) = payload_torrent(&settings.downloads.dir).await;
    let id = engine
        .add(
            AddSource::TorrentFile(torrent.as_bytes().unwrap().to_vec()),
            AddOptions {
                save_path: settings.downloads.dir.clone(),
                create_subfolder: false,
                start_mode: StartMode::Paused,
            },
        )
        .await
        .unwrap();
    wait_for_state(engine, id, TorrentState::Paused).await;
    id
}

#[tokio::test]
async fn reconfigure_restores_torrents_and_releases_each_previous_port() {
    let (_root, paths, mut settings) = test_setup();
    settings.connection.listen_port = reserved_port().1;
    let mut engine = RqbitEngine::start(&paths, &settings).await.unwrap();
    let id = add_seed(&engine, &settings).await;
    let mut released = Vec::new();
    for mode in [
        TorrentState::Paused,
        TorrentState::Running,
        TorrentState::Paused,
    ] {
        match mode {
            TorrentState::Paused => engine.pause(id).await.unwrap(),
            TorrentState::Running => engine.resume(id).await.unwrap(),
            _ => unreachable!("only persisted start modes are tested"),
        }
        let previous = settings.connection.listen_port;
        settings.connection.listen_port = reserved_port().1;
        engine.reconfigure(&settings).await.unwrap();
        released.push(
            TcpListener::bind((Ipv6Addr::UNSPECIFIED, previous.get()))
                .expect("old listen port released"),
        );
        wait_for_state(&engine, id, mode).await;
        assert_eq!(engine.snapshot().len(), 1);
    }
    engine.stop().await;
    TcpListener::bind((Ipv6Addr::UNSPECIFIED, settings.connection.listen_port.get()))
        .expect("last listen port released");
}

#[tokio::test]
async fn reconfigure_to_an_occupied_port_restores_the_previous_session() {
    let (_root, paths, mut settings) = test_setup();
    let original = reserved_port().1;
    settings.connection.listen_port = original;
    let mut engine = RqbitEngine::start(&paths, &settings).await.unwrap();
    let id = add_seed(&engine, &settings).await;
    let (_occupied, port) = reserved_port();
    settings.connection.listen_port = port;

    let error = engine.reconfigure(&settings).await.unwrap_err();

    assert!(matches!(error, EngineError::Backend(_)));
    assert_eq!(
        TcpListener::bind((Ipv6Addr::UNSPECIFIED, original.get()))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AddrInUse
    );
    wait_for_state(&engine, id, TorrentState::Paused).await;
    engine.resume(id).await.unwrap();
    wait_for_state(&engine, id, TorrentState::Running).await;
    engine.pause(id).await.unwrap();
    wait_for_state(&engine, id, TorrentState::Paused).await;
    engine.stop().await;
}

#[tokio::test]
async fn reconfigure_accepts_live_rate_limits() {
    let (_root, paths, mut settings) = test_setup();
    settings.connection.listen_port = reserved_port().1;
    let mut engine = RqbitEngine::start(&paths, &settings).await.unwrap();
    let limits = Speed {
        download_limit: NonZeroU32::new(700),
        upload_limit: NonZeroU32::new(300),
    };
    engine.set_rate_limits(&limits).unwrap();
    settings.connection.listen_port = reserved_port().1;
    engine.reconfigure(&settings).await.unwrap();
    // The engine's unit test checks the actual values using librqbit's getters.
    engine.set_rate_limits(&Speed::default()).unwrap();
    engine.stop().await;
}

#[tokio::test]
async fn restart_restores_the_torrents() {
    let (_root, paths, settings) = test_setup();
    let (payload, torrent) = payload_torrent(&settings.downloads.dir).await;
    let payload_size = u64::try_from(payload.len()).unwrap();
    let torrent_file = torrent.as_bytes().expect("torrent bytes").to_vec();
    let expected_id = TorrentId::from_info_hash(torrent.info_hash().0);

    let engine = RqbitEngine::start(&paths, &settings)
        .await
        .expect("engine starts");
    let id = engine
        .add(
            AddSource::TorrentFile(torrent_file),
            AddOptions {
                save_path: settings.downloads.dir.clone(),
                create_subfolder: false,
                start_mode: StartMode::Paused,
            },
        )
        .await
        .expect("torrent added");
    assert_eq!(id, expected_id);
    wait_for_state(&engine, id, TorrentState::Paused).await;

    engine.stop().await;

    let engine = RqbitEngine::start(&paths, &settings)
        .await
        .expect("engine restarts");
    wait_for_state(&engine, id, TorrentState::Paused).await;
    let restored = status(&engine, id).expect("restored torrent in snapshot");
    assert_eq!(restored.state, TorrentState::Paused);
    assert_eq!(restored.size, payload_size);
    assert_eq!(restored.done, payload_size);
    engine.stop().await;
}

#[tokio::test]
async fn restart_restores_a_paused_pending_magnet() {
    let (_root, paths, settings) = test_setup();
    let start_engine = || async {
        let session = Session::new_with_opts(
            settings.downloads.dir.clone(),
            SessionOptions {
                dht: None,
                disable_local_service_discovery: true,
                listen: None,
                persistence: Some(SessionPersistenceConfig::Json {
                    folder: Some(paths.data_dir().join("engine")),
                }),
                ..SessionOptions::default()
            },
        )
        .await
        .expect("isolated persistent session starts");
        RqbitEngine::new(session)
    };
    let tick = Duration::from_secs(1);
    let magnet: Magnet =
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=My%20Download"
            .parse()
            .expect("valid magnet");
    let expected_id = magnet.id();

    let engine = start_engine().await;
    let database = Database::open(&paths).expect("database opens");
    let handle = ClientHandle::spawn(engine, database, tick, &settings)
        .await
        .expect("client starts");
    handle
        .client()
        .add(
            AddSource::Magnet(magnet),
            AddOptions {
                save_path: settings.downloads.dir.clone(),
                create_subfolder: false,
                start_mode: StartMode::Paused,
            },
        )
        .await
        .expect("paused magnet added");
    handle.shutdown().await.stop().await;

    let engine = start_engine().await;
    assert_eq!(
        engine.snapshot(),
        [],
        "the engine did not save the pending magnet"
    );
    let database = Database::open(&paths).expect("database reopens");
    let handle = ClientHandle::spawn(engine, database, tick, &settings)
        .await
        .expect("client restarts");

    let torrents = handle.client().snapshot();
    assert_eq!(torrents.borrow().len(), 1);
    let restored = torrents.borrow()[0].status.clone();
    assert_eq!(restored.id, expected_id);
    assert_eq!(restored.state, TorrentState::Paused);
    assert_eq!(restored.name.as_deref(), Some("My Download"));
    handle.shutdown().await.stop().await;
}

#[tokio::test]
async fn removed_torrent_stays_removed_after_restart() {
    let (_root, paths, settings) = test_setup();
    let (_, torrent) = payload_torrent(&settings.downloads.dir).await;
    let torrent_file = torrent.as_bytes().expect("torrent bytes").to_vec();
    let expected_id = TorrentId::from_info_hash(torrent.info_hash().0);

    let engine = RqbitEngine::start(&paths, &settings)
        .await
        .expect("engine starts");
    let id = engine
        .add(
            AddSource::TorrentFile(torrent_file),
            AddOptions {
                save_path: settings.downloads.dir.clone(),
                create_subfolder: false,
                start_mode: StartMode::Paused,
            },
        )
        .await
        .expect("torrent added");
    assert_eq!(id, expected_id);

    engine
        .remove(id, RemoveMode::KeepFiles)
        .await
        .expect("torrent removed");
    assert_eq!(engine.snapshot(), []);

    engine.stop().await;

    let engine = RqbitEngine::start(&paths, &settings)
        .await
        .expect("engine restarts");
    assert_eq!(engine.snapshot(), []);
    engine.stop().await;
}

/// A session reachable over loopback, wrapped by an engine; the session shows librqbit's
/// side of what the engine applied.
async fn listening_engine(dir: &Path) -> (RqbitEngine, Arc<Session>, SocketAddr) {
    let session = isolated_session(
        dir,
        Some(ListenerOptions {
            listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
            ..ListenerOptions::default()
        }),
    )
    .await;
    let addr = session.listen_addr().expect("session listens");
    (RqbitEngine::new(Arc::clone(&session)), session, addr)
}

/// A session with a DHT that knows no other node and saves nothing, so it never leaves the
/// machine or touches the user's cache directory.
async fn dht_session(dir: &Path) -> Arc<Session> {
    Session::new_with_opts(
        dir.to_owned(),
        SessionOptions {
            dht: Some(DhtSessionConfig {
                bootstrap_addrs: Some(Vec::new()),
                port: None,
                persistence: None,
            }),
            disable_local_service_discovery: true,
            ..SessionOptions::default()
        },
    )
    .await
    .unwrap()
}

async fn add_in(
    engine: &RqbitEngine,
    torrent: &CreateTorrentResult,
    dir: &Path,
    start_mode: StartMode,
) -> TorrentId {
    let id = engine
        .add(
            AddSource::TorrentFile(torrent.as_bytes().unwrap().to_vec()),
            AddOptions {
                save_path: dir.to_owned(),
                create_subfolder: false,
                start_mode,
            },
        )
        .await
        .unwrap();
    let state = match start_mode {
        StartMode::Running => TorrentState::Running,
        StartMode::Paused => TorrentState::Paused,
    };
    wait_for_state(engine, id, state).await;
    id
}

fn managed(session: &Session, id: TorrentId) -> Arc<ManagedTorrent> {
    session.get(Id20::new(id.info_hash()).into()).unwrap()
}

async fn wait_until<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Some(value) = poll() {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"))
}

fn file_index(engine: &RqbitEngine, id: TorrentId, name: &str) -> usize {
    engine
        .files(id)
        .unwrap()
        .into_iter()
        .find(|file| file.path == Path::new(name))
        .unwrap()
        .index
}

#[tokio::test]
async fn torrent_limits_apply_to_a_running_torrent_until_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let (_, torrent) = payload_torrent(dir.path()).await;
    let session = isolated_session(dir.path(), None).await;
    let engine = RqbitEngine::new(Arc::clone(&session));
    let id = add_in(&engine, &torrent, dir.path(), StartMode::Running).await;
    let torrent = managed(&session, id);
    let limits = &torrent.shared().ratelimits;

    let speed = Speed {
        download_limit: None,
        upload_limit: NonZeroU32::new(300),
    };
    engine.set_torrent_limits(id, &speed).unwrap();
    engine.pause(id).await.unwrap();
    engine.resume(id).await.unwrap();

    assert_eq!(limits.get_upload_bps(), NonZeroU32::new(300 * 1024));
    assert_eq!(limits.get_download_bps(), None);
    engine.set_torrent_limits(id, &Speed::default()).unwrap();
    assert_eq!(limits.get_upload_bps(), None);
    engine.stop().await;
}

#[tokio::test]
async fn a_magnet_without_metadata_has_no_files_or_peers_to_configure() {
    let (_listener, magnet) = unresponsive_peer();
    let dir = tempfile::tempdir().unwrap();
    let engine = RqbitEngine::new(isolated_session(dir.path(), None).await);
    let id = add_magnet(
        &engine,
        dir.path(),
        AddSource::Magnet(magnet),
        StartMode::Running,
    )
    .await
    .unwrap();

    assert_eq!(engine.files(id).unwrap(), []);
    assert_eq!(engine.peers(id).unwrap(), []);
    assert!(!engine.is_private(id).unwrap());
    assert_eq!(engine.trackers(id).unwrap(), []);
    let pending = |error| matches!(error, EngineError::MetadataPending(pending) if pending == id);
    assert!(pending(
        engine
            .set_torrent_limits(id, &Speed::default())
            .unwrap_err()
    ));
    assert!(pending(
        engine.set_torrent_dht(id, false).await.unwrap_err()
    ));
    assert!(pending(
        engine
            .set_wanted_files(id, &HashSet::new())
            .await
            .unwrap_err()
    ));
    assert!(pending(engine.set_trackers(id, &[]).await.unwrap_err()));
    assert!(pending(
        engine.set_download_first(id, &BTreeSet::new()).unwrap_err()
    ));
    engine.stop().await;
}

#[tokio::test]
async fn details_of_an_unknown_torrent_are_rejected() {
    let fixture = fixture().await;

    let files = fixture.engine.files(fixture.id).unwrap_err();
    let peers = fixture.engine.peers(fixture.id).unwrap_err();
    let trackers = fixture.engine.trackers(fixture.id).unwrap_err();

    assert!(matches!(files, EngineError::UnknownTorrent(id) if id == fixture.id));
    assert!(matches!(peers, EngineError::UnknownTorrent(id) if id == fixture.id));
    assert!(matches!(trackers, EngineError::UnknownTorrent(id) if id == fixture.id));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unwanted_file_is_not_downloaded() {
    let seed_dir = tempfile::tempdir().unwrap();
    let torrent = multi_file_torrent(seed_dir.path()).await;
    let dir = tempfile::tempdir().unwrap();
    let (engine, _session, addr) = listening_engine(dir.path()).await;
    let id = add_in(&engine, &torrent, dir.path(), StartMode::Paused).await;
    let [first, second] = MULTI_FILE_NAMES.map(|name| file_index(&engine, id, name));

    engine
        .set_wanted_files(id, &HashSet::from([first]))
        .await
        .unwrap();
    engine.resume(id).await.unwrap();
    let _seeder = connect_peer(seed_dir.path(), &torrent, addr).await;

    let files = wait_until("the wanted file is downloaded", || {
        let files = engine.files(id).unwrap();
        files[first].done.eq(&files[first].size).then_some(files)
    })
    .await;
    assert!(files[first].wanted);
    assert!(!files[second].wanted);
    assert_eq!(files[second].done, 0);
    let unwanted = fs::read(dir.path().join(MULTI_FILE_NAMES[1])).unwrap_or_default();
    assert_ne!(
        unwanted,
        fs::read(seed_dir.path().join(MULTI_FILE_NAMES[1])).unwrap()
    );
    engine.stop().await;
}

#[tokio::test]
async fn every_file_can_be_unwanted() {
    let dir = tempfile::tempdir().unwrap();
    let torrent = multi_file_torrent(dir.path()).await;
    let download_dir = tempfile::tempdir().unwrap();
    let engine = RqbitEngine::new(isolated_session(download_dir.path(), None).await);
    let id = add_in(&engine, &torrent, download_dir.path(), StartMode::Paused).await;

    engine.set_wanted_files(id, &HashSet::new()).await.unwrap();
    engine.resume(id).await.unwrap();

    wait_for_state(&engine, id, TorrentState::Running).await;
    assert!(engine.files(id).unwrap().iter().all(|file| !file.wanted));
    let skipped = status(&engine, id).unwrap();
    assert_eq!(skipped.size, 0);
    assert_eq!(skipped.done, 0);
    assert!(skipped.finished);
    assert!(skipped.is_complete());
    engine
        .set_wanted_files(id, &HashSet::from([0]))
        .await
        .unwrap();
    assert!(engine.files(id).unwrap()[0].wanted);
    assert!(!status(&engine, id).unwrap().is_complete());
    engine.stop().await;
}

#[tokio::test]
async fn download_first_files_are_reported_and_kept_across_pause_and_resume() {
    let dir = tempfile::tempdir().unwrap();
    let torrent = multi_file_torrent(dir.path()).await;
    let download_dir = tempfile::tempdir().unwrap();
    let session = isolated_session(download_dir.path(), None).await;
    let engine = RqbitEngine::new(Arc::clone(&session));
    let id = add_in(&engine, &torrent, download_dir.path(), StartMode::Paused).await;
    let mkv = file_index(&engine, id, MULTI_FILE_NAMES[1]);
    let first = || -> Vec<_> {
        engine
            .files(id)
            .unwrap()
            .into_iter()
            .filter(|file| file.download_first)
            .map(|file| file.index)
            .collect()
    };

    engine
        .set_download_first(id, &BTreeSet::from([mkv]))
        .unwrap();
    engine.resume(id).await.unwrap();
    engine.pause(id).await.unwrap();

    assert_eq!(first(), [mkv]);
    assert_eq!(managed(&session, id).preferred_files(), [mkv]);
    let error = engine
        .set_download_first(id, &BTreeSet::from([usize::MAX]))
        .unwrap_err();
    assert!(matches!(error, EngineError::Backend(_)), "{error:?}");
    engine.set_download_first(id, &BTreeSet::new()).unwrap();
    assert_eq!(first(), Vec::<usize>::new());
    engine.stop().await;
}

#[tokio::test]
async fn an_out_of_range_file_is_rejected() {
    let fixture = fixture().await;
    let id = add_paused(&fixture).await.unwrap();
    wait_for_state(&fixture.engine, id, TorrentState::Paused).await;

    let error = fixture
        .engine
        .set_wanted_files(id, &HashSet::from([1]))
        .await
        .unwrap_err();

    assert!(matches!(error, EngineError::Backend(_)));
}

#[tokio::test(flavor = "multi_thread")]
async fn peers_lists_a_connected_peer() {
    let dir = tempfile::tempdir().unwrap();
    let (_, torrent) = payload_torrent(dir.path()).await;
    let (engine, _session, addr) = listening_engine(dir.path()).await;
    let id = add_in(&engine, &torrent, dir.path(), StartMode::Running).await;
    assert_eq!(engine.peers(id).unwrap(), []);

    let leech_dir = tempfile::tempdir().unwrap();
    let _leecher = connect_peer(leech_dir.path(), &torrent, addr).await;

    let peer = wait_until("the leecher is listed", || {
        engine.peers(id).unwrap().into_iter().next()
    })
    .await;
    assert!(peer.address.ip().is_loopback());
    assert_eq!(peer.transport, Some(Transport::Tcp));
    engine.stop().await;
}

#[tokio::test]
async fn changing_a_running_torrents_dht_restarts_it() {
    let dir = tempfile::tempdir().unwrap();
    let (_, torrent) = payload_torrent(dir.path()).await;
    let session = dht_session(dir.path()).await;
    let engine = RqbitEngine::new(Arc::clone(&session));
    let id = add_in(&engine, &torrent, dir.path(), StartMode::Running).await;
    let managed = managed(&session, id);
    let before = managed.live().unwrap();
    assert!(managed.shared().is_dht_enabled());

    engine.set_torrent_dht(id, false).await.unwrap();
    wait_for_state(&engine, id, TorrentState::Running).await;
    let after = managed.live().unwrap();
    engine.set_torrent_dht(id, false).await.unwrap();

    assert!(!managed.shared().is_dht_enabled());
    assert!(!Arc::ptr_eq(&before, &after));
    assert!(Arc::ptr_eq(&after, &managed.live().unwrap()));
    engine.stop().await;
}

#[tokio::test]
async fn a_paused_torrent_takes_its_dht_choice_when_it_starts() {
    let fixture = fixture().await;
    let session = dht_session(fixture.dir.path()).await;
    let engine = RqbitEngine::new(Arc::clone(&session));
    let id = add_in(
        &engine,
        &payload_torrent(fixture.dir.path()).await.1,
        fixture.dir.path(),
        StartMode::Paused,
    )
    .await;

    engine.set_torrent_dht(id, false).await.unwrap();

    assert!(!managed(&session, id).shared().is_dht_enabled());
    assert_eq!(state(&engine, id), Some(TorrentState::Paused));
    engine.stop().await;
}

#[tokio::test]
async fn without_a_session_dht_a_running_torrent_is_not_restarted() {
    let dir = tempfile::tempdir().unwrap();
    let (_, torrent) = payload_torrent(dir.path()).await;
    let session = isolated_session(dir.path(), None).await;
    let engine = RqbitEngine::new(Arc::clone(&session));
    let id = add_in(&engine, &torrent, dir.path(), StartMode::Running).await;
    let managed = managed(&session, id);
    let before = managed.live().unwrap();

    engine.set_torrent_dht(id, false).await.unwrap();

    assert!(!managed.shared().is_dht_enabled());
    assert!(Arc::ptr_eq(&before, &managed.live().unwrap()));
    engine.stop().await;
}

async fn running_with_tracker(reply: TrackerReply) -> (RqbitEngine, TorrentId, HttpTracker, Url) {
    let dir = tempfile::tempdir().unwrap();
    let (_, torrent) = payload_torrent(dir.path()).await;
    let engine = RqbitEngine::new(isolated_session(dir.path(), None).await);
    let id = add_in(&engine, &torrent, dir.path(), StartMode::Running).await;
    let tracker = HttpTracker::start(reply).await;
    let url = Url::parse(tracker.url()).unwrap();
    engine
        .set_trackers(id, std::slice::from_ref(&url))
        .await
        .unwrap();
    (engine, id, tracker, url)
}

async fn announced(engine: &RqbitEngine, id: TorrentId) -> Tracker {
    wait_until("the tracker answers", || {
        let [tracker] = <[_; 1]>::try_from(engine.trackers(id).unwrap()).unwrap();
        (tracker.state != TrackerState::Updating).then_some(tracker)
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tracker_added_to_a_running_torrent_is_announced_to() {
    let (engine, id, tracker, url) = running_with_tracker(TrackerReply::Peers(Vec::new())).await;

    let listed = announced(&engine, id).await;

    assert!(tracker.announces() > 0);
    assert_eq!(listed.url, url);
    assert_eq!(
        listed.state,
        TrackerState::Working {
            seeders: Some(1),
            leechers: Some(0),
            peers: 0,
            warning: None,
        }
    );
    assert!(
        listed
            .next_announce
            .is_some_and(|due| due > SystemTime::now())
    );
    engine.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rejecting_tracker_shows_its_reason() {
    let reason = "torrent not registered";
    let (engine, id, _tracker, _) = running_with_tracker(TrackerReply::Reject(reason.into())).await;

    let listed = announced(&engine, id).await;

    assert_eq!(listed.state, TrackerState::Rejected(reason.into()));
    engine.stop().await;
}

#[tokio::test]
async fn a_paused_torrents_new_tracker_is_not_contacted() {
    let fixture = fixture().await;
    let id = add_paused(&fixture).await.unwrap();
    wait_for_state(&fixture.engine, id, TorrentState::Paused).await;
    let url = Url::parse("http://127.0.0.1:9/announce").unwrap();

    fixture
        .engine
        .set_trackers(id, std::slice::from_ref(&url))
        .await
        .unwrap();

    assert_eq!(
        fixture.engine.trackers(id).unwrap(),
        [Tracker {
            url,
            state: TrackerState::NotContacted,
            next_announce: None,
        }]
    );
    fixture.engine.set_trackers(id, &[]).await.unwrap();
    assert_eq!(fixture.engine.trackers(id).unwrap(), []);
}

#[tokio::test(flavor = "multi_thread")]
async fn pausing_a_torrent_marks_its_announced_tracker_stopped() {
    let (engine, id, tracker, url) = running_with_tracker(TrackerReply::Peers(Vec::new())).await;
    let listed = announced(&engine, id).await;
    assert!(matches!(listed.state, TrackerState::Working { .. }));

    engine.pause(id).await.unwrap();
    wait_for_state(&engine, id, TorrentState::Paused).await;

    assert_eq!(
        engine.trackers(id).unwrap(),
        [Tracker {
            url,
            state: TrackerState::Stopped,
            next_announce: None,
        }]
    );
    let queries = tracker.queries();
    assert!(
        queries.iter().any(|query| query.contains("event=stopped")),
        "expected a stopped announce, got {queries:?}"
    );
    engine.stop().await;
}

#[tokio::test]
async fn info_reports_save_path_and_piece_layout() {
    let fixture = fixture().await;
    let id = add_paused(&fixture).await.unwrap();
    wait_for_state(&fixture.engine, id, TorrentState::Paused).await;

    let info = fixture.engine.info(id).unwrap();

    assert_eq!(info.save_path.as_deref(), Some(fixture.dir.path()));
    assert!(info.piece_length.is_some_and(|len| len > 0));
    assert!(info.piece_count.is_some_and(|count| count > 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn reannounce_triggers_an_immediate_announce() {
    let (engine, id, tracker, url) = running_with_tracker(TrackerReply::Peers(Vec::new())).await;
    let listed = announced(&engine, id).await;
    assert!(matches!(listed.state, TrackerState::Working { .. }));
    let before = tracker.queries().len();

    engine.reannounce(id, Some(&url)).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tracker.queries().len() <= before {
        assert!(
            tokio::time::Instant::now() < deadline,
            "reannounce did not trigger another tracker query"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    engine.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn recheck_detects_corrupted_file_on_disk() {
    let fixture = fixture().await;
    let id = add_paused(&fixture).await.unwrap();
    wait_for_state(&fixture.engine, id, TorrentState::Paused).await;
    assert_eq!(
        status(&fixture.engine, id).unwrap().done,
        fixture.payload_size
    );

    let file = fixture.dir.path().join(PAYLOAD_NAME);
    let mut bytes = fs::read(&file).unwrap();
    bytes[0] ^= 0xff;
    fs::write(&file, bytes).unwrap();

    fixture.engine.recheck(id).await.unwrap();
    wait_for_state(&fixture.engine, id, TorrentState::Paused).await;
    assert!(
        status(&fixture.engine, id).unwrap().done < fixture.payload_size,
        "recheck should detect the corrupted piece"
    );
    fixture.engine.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn move_data_relocates_files_updates_save_path_and_preserves_running_state() {
    let fixture = fixture().await;
    let id = fixture
        .engine
        .add(
            AddSource::TorrentFile(fixture.torrent_file.clone()),
            AddOptions {
                save_path: fixture.dir.path().to_owned(),
                create_subfolder: false,
                start_mode: StartMode::Running,
            },
        )
        .await
        .unwrap();
    wait_for_state(&fixture.engine, id, TorrentState::Running).await;
    let target = tempfile::tempdir().unwrap();

    fixture.engine.move_data(id, target.path()).await.unwrap();
    wait_for_state(&fixture.engine, id, TorrentState::Running).await;

    assert!(!payload_exists(fixture.dir.path()));
    assert!(payload_exists(target.path()));
    assert_eq!(
        fixture.engine.info(id).unwrap().save_path.as_deref(),
        Some(target.path())
    );
    assert_eq!(
        status(&fixture.engine, id).unwrap().done,
        fixture.payload_size
    );
    fixture.engine.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn multi_file_torrent_creates_named_subfolder_and_reports_piece_map() {
    let source = tempfile::tempdir().unwrap();
    let torrent = multi_file_torrent(source.path()).await;
    let torrent_name =
        std::str::from_utf8(torrent.as_info().info.data.name.as_ref().unwrap().as_ref())
            .unwrap()
            .to_owned();
    let dest = tempfile::tempdir().unwrap();
    let engine = RqbitEngine::new(isolated_session(dest.path(), None).await);

    let id = engine
        .add(
            AddSource::TorrentFile(torrent.as_bytes().unwrap().to_vec()),
            AddOptions {
                save_path: dest.path().to_owned(),
                create_subfolder: true,
                start_mode: StartMode::Paused,
            },
        )
        .await
        .unwrap();
    wait_for_state(&engine, id, TorrentState::Paused).await;

    let expected_folder = dest.path().join(&torrent_name);
    assert_eq!(
        engine.info(id).unwrap().save_path.as_deref(),
        Some(expected_folder.as_path())
    );
    let files = engine.files(id).unwrap();
    assert_eq!(files.len(), MULTI_FILE_NAMES.len());
    assert!(files.iter().all(|file| !file.piece_map.is_empty()));
    engine.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn started_session_announces_native_peer_id_and_user_agent() {
    let (root, paths, mut settings) = test_setup();
    settings.connection.listen_port = reserved_port().1;
    let engine = RqbitEngine::start(&paths, &settings).await.unwrap();
    let (_, torrent) = payload_torrent(root.path()).await;
    let id = add_in(
        &engine,
        &torrent,
        &settings.downloads.dir,
        StartMode::Running,
    )
    .await;
    let tracker = HttpTracker::start(TrackerReply::Peers(Vec::new())).await;
    let url = Url::parse(tracker.url()).unwrap();
    engine
        .set_trackers(id, std::slice::from_ref(&url))
        .await
        .unwrap();

    let request = wait_until("the tracker receives an announce", || {
        tracker.requests().into_iter().next()
    })
    .await;

    let expected_peer_prefix = format!(
        "peer_id=-TD{}{}{}0-",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH"),
    );
    assert!(
        request.contains(&expected_peer_prefix),
        "expected {expected_peer_prefix} in announce request:\n{request}"
    );
    let expected_ua = format!("user-agent: torrentide/{}", env!("CARGO_PKG_VERSION"));
    assert!(
        request
            .lines()
            .any(|line| line.to_ascii_lowercase() == expected_ua),
        "expected `{expected_ua}` header in announce request:\n{request}"
    );
    engine.stop().await;
}
