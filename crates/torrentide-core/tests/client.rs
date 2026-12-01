//! The client actor: publishing an engine's torrents and forwarding calls to it.

use std::{
    future::{Ready, ready},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::time::{self, Instant};
use torrentide_core::{
    AddOptions, AddSource, ClientError, ClientHandle, Database, Engine, EngineError, Magnet, Paths,
    PendingMagnet, RemoveMode, Torrent, TorrentId, TorrentState, TorrentStatus,
};

const TICK: Duration = Duration::from_secs(1);
/// A save path [`SharedEngine`] cannot add to.
const UNWRITABLE: &str = "unwritable";

type Torrents = Arc<Mutex<Vec<TorrentStatus>>>;

/// An engine over a list the test can also change directly.
///
// A torrent file is one byte `b`; its id is `b` repeated. Adding to [`UNWRITABLE`] fails.
#[derive(Clone)]
struct SharedEngine(Torrents, Arc<Mutex<Option<PathBuf>>>);

impl SharedEngine {
    fn new(torrents: Vec<TorrentStatus>) -> Self {
        Self(Arc::new(Mutex::new(torrents)), Arc::default())
    }

    fn set_state(&self, id: TorrentId, state: TorrentState) -> Ready<Result<(), EngineError>> {
        let mut torrents = self.0.lock().unwrap();
        ready(match torrents.iter_mut().find(|torrent| torrent.id == id) {
            Some(torrent) => {
                torrent.state = state;
                if torrent.state == TorrentState::Paused {
                    torrent.session_uploaded = 0;
                }
                Ok(())
            }
            None => Err(EngineError::UnknownTorrent(id)),
        })
    }

    fn set_session_uploaded(&self, id: TorrentId, uploaded: u64) {
        self.0
            .lock()
            .unwrap()
            .iter_mut()
            .find(|torrent| torrent.id == id)
            .expect("torrent is in the fake engine")
            .session_uploaded = uploaded;
    }
}

impl Engine for SharedEngine {
    fn torrent_id(&self, source: &AddSource) -> Result<TorrentId, EngineError> {
        Ok(match source {
            AddSource::TorrentFile(bytes) => id(bytes[0]),
            AddSource::Magnet(magnet) => magnet.id(),
        })
    }

    fn add(
        &self,
        source: AddSource,
        options: AddOptions,
    ) -> impl Future<Output = Result<TorrentId, EngineError>> {
        let id = match self.torrent_id(&source) {
            Ok(id) => id,
            Err(error) => return ready(Err(error)),
        };
        let mut torrents = self.0.lock().unwrap();
        ready(if torrents.iter().any(|torrent| torrent.id == id) {
            Err(EngineError::AlreadyAdded(id))
        } else if options.save_path == Path::new(UNWRITABLE) {
            Err(EngineError::Backend("the save path is unwritable".into()))
        } else {
            let state = if options.start_paused {
                TorrentState::Paused
            } else {
                TorrentState::Running
            };
            torrents.push(status_for(id, state));
            *self.1.lock().unwrap() = Some(options.save_path);
            Ok(id)
        })
    }

    fn pause(&self, id: TorrentId) -> impl Future<Output = Result<(), EngineError>> {
        self.set_state(id, TorrentState::Paused)
    }

    fn resume(&self, id: TorrentId) -> impl Future<Output = Result<(), EngineError>> {
        self.set_state(id, TorrentState::Running)
    }

    fn remove(
        &self,
        id: TorrentId,
        _: RemoveMode,
    ) -> impl Future<Output = Result<(), EngineError>> {
        let mut torrents = self.0.lock().unwrap();
        let before = torrents.len();
        torrents.retain(|torrent| torrent.id != id);
        ready(if torrents.len() < before {
            Ok(())
        } else {
            Err(EngineError::UnknownTorrent(id))
        })
    }

    fn snapshot(&self) -> Vec<TorrentStatus> {
        self.0.lock().unwrap().clone()
    }
}

fn id(byte: u8) -> TorrentId {
    TorrentId::from_info_hash([byte; 20])
}

fn status(byte: u8, state: TorrentState) -> TorrentStatus {
    status_for(id(byte), state)
}

fn status_for(id: TorrentId, state: TorrentState) -> TorrentStatus {
    TorrentStatus {
        id,
        state,
        name: None,
        size: 0,
        done: 0,
        download_rate: 0,
        upload_rate: 0,
        session_uploaded: 0,
    }
}

fn torrent(byte: u8, state: TorrentState) -> Torrent {
    Torrent {
        status: status(byte, state),
        uploaded: 0,
    }
}

fn torrent_file(byte: u8) -> AddSource {
    AddSource::TorrentFile(vec![byte])
}

fn magnet() -> Magnet {
    format!("magnet:?xt=urn:btih:{}&dn=Example", id(1))
        .parse()
        .unwrap()
}

fn options(save_path: &str) -> AddOptions {
    AddOptions {
        save_path: PathBuf::from(save_path),
        start_paused: true,
    }
}

struct Fixture {
    engine: SharedEngine,
    handle: ClientHandle<SharedEngine>,
    paths: Paths,
    _root: tempfile::TempDir,
}

impl Fixture {
    /// The torrent rows on disk, read through a second connection.
    fn rows(&self) -> Vec<TorrentId> {
        Database::open(&self.paths)
            .unwrap()
            .torrents()
            .unwrap()
            .into_iter()
            .map(|record| record.id)
            .collect()
    }

    fn published(&self) -> Vec<Torrent> {
        self.handle.client().snapshot().borrow().clone()
    }

    fn pending(&self) -> Vec<PendingMagnet> {
        Database::open(&self.paths)
            .unwrap()
            .pending_magnets()
            .unwrap()
    }
}

/// Spawns a client whose engine has `torrents` and whose database has a row for each of `rows`.
async fn spawn_with_rows(torrents: Vec<TorrentStatus>, rows: &[TorrentId]) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let paths = Paths::portable(root.path());
    let database = Database::open(&paths).unwrap();
    for &row in rows {
        database.insert_torrent(row, 0).unwrap();
    }
    let engine = SharedEngine::new(torrents);
    let handle = ClientHandle::spawn(engine.clone(), database, TICK)
        .await
        .unwrap();
    Fixture {
        engine,
        handle,
        paths,
        _root: root,
    }
}

async fn spawn(torrents: Vec<TorrentStatus>) -> Fixture {
    spawn_with_rows(torrents, &[]).await
}

#[tokio::test(start_paused = true)]
async fn the_snapshot_starts_with_the_engine_torrents() {
    let fixture = spawn(vec![status(1, TorrentState::Running)]).await;

    assert_eq!(fixture.published(), vec![torrent(1, TorrentState::Running)]);
}

#[tokio::test(start_paused = true)]
async fn spawn_gives_each_engine_torrent_a_row_and_drops_stale_rows() {
    let fixture = spawn_with_rows(vec![status(1, TorrentState::Running)], &[id(2)]).await;

    assert_eq!(fixture.rows(), vec![id(1)]);
}

#[tokio::test(start_paused = true)]
async fn a_changed_engine_list_is_published_on_the_next_tick() {
    let fixture = spawn(vec![status(1, TorrentState::Running)]).await;
    let mut snapshot = fixture.handle.client().snapshot();
    let start = Instant::now();

    fixture
        .engine
        .0
        .lock()
        .unwrap()
        .push(status(2, TorrentState::Running));

    time::timeout(TICK * 2, snapshot.changed())
        .await
        .expect("published within two ticks")
        .unwrap();
    assert_eq!(start.elapsed(), TICK);
    assert_eq!(
        *snapshot.borrow(),
        vec![
            torrent(1, TorrentState::Running),
            torrent(2, TorrentState::Running)
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn an_unchanged_engine_list_wakes_no_one() {
    let fixture = spawn(vec![status(1, TorrentState::Running)]).await;
    let mut snapshot = fixture.handle.client().snapshot();

    let woken = time::timeout(TICK * 3, snapshot.changed()).await;

    assert!(woken.is_err(), "woken by an unchanged list");
}

#[tokio::test(start_paused = true)]
async fn an_added_torrent_is_published_before_add_returns() {
    let fixture = spawn(Vec::new()).await;
    let start = Instant::now();

    let added = fixture
        .handle
        .client()
        .add(torrent_file(1), options(""))
        .await
        .unwrap();

    assert_eq!(added, id(1));
    assert_eq!(start.elapsed(), Duration::ZERO, "no tick was needed");
    assert_eq!(fixture.published(), vec![torrent(1, TorrentState::Paused)]);
}

#[tokio::test(start_paused = true)]
async fn an_added_torrent_has_a_row_when_add_returns() {
    let fixture = spawn(Vec::new()).await;

    fixture
        .handle
        .client()
        .add(torrent_file(1), options(""))
        .await
        .unwrap();

    assert_eq!(fixture.rows(), vec![id(1)]);
    assert_eq!(fixture.pending(), []);
}

#[tokio::test]
async fn magnet_add_saves_its_uri_path_and_paused_state() {
    let fixture = spawn(Vec::new()).await;
    let magnet = magnet();
    fixture
        .handle
        .client()
        .add(AddSource::Magnet(magnet.clone()), options("downloads/é"))
        .await
        .unwrap();

    assert_eq!(
        fixture.pending(),
        [PendingMagnet {
            id: magnet.id(),
            uri: magnet.uri().to_owned(),
            save_path: PathBuf::from("downloads/é"),
            paused: true,
        }]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn magnet_add_rejects_non_utf8_paths_before_calling_the_engine() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    let fixture = spawn(Vec::new()).await;
    let error = fixture
        .handle
        .client()
        .add(
            AddSource::Magnet(magnet()),
            AddOptions {
                save_path: OsString::from_vec(vec![0xff]).into(),
                start_paused: true,
            },
        )
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        ClientError::Engine(EngineError::Backend(_))
    ));
    assert_eq!(fixture.engine.snapshot(), []);
    assert_eq!(fixture.rows(), []);
}

#[tokio::test]
async fn a_failed_magnet_add_cleans_up_its_saved_request() {
    let fixture = spawn(Vec::new()).await;
    let error = fixture
        .handle
        .client()
        .add(AddSource::Magnet(magnet()), options(UNWRITABLE))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        ClientError::Engine(EngineError::Backend(_))
    ));
    assert_eq!(fixture.rows(), []);
    assert_eq!(fixture.pending(), []);
}

#[tokio::test]
async fn pause_and_resume_save_the_pending_magnets_paused_state() {
    let fixture = spawn(Vec::new()).await;
    let client = fixture.handle.client();
    let id = client
        .add(AddSource::Magnet(magnet()), options("downloads"))
        .await
        .unwrap();

    client.resume(id).await.unwrap();
    assert!(!fixture.pending()[0].paused);
    client.pause(id).await.unwrap();
    assert!(fixture.pending()[0].paused);
}

#[tokio::test]
async fn spawn_restores_magnets_before_reconcile_can_replace_their_rows() {
    let root = tempfile::tempdir().unwrap();
    let paths = Paths::portable(root.path());
    let mut database = Database::open(&paths).unwrap();
    let magnet = magnet();
    database
        .insert_magnet_torrent(&magnet, 123, "custom/é", true)
        .unwrap();
    let engine = SharedEngine::new(Vec::new());

    let handle = ClientHandle::spawn(engine.clone(), database, TICK)
        .await
        .unwrap();

    assert_eq!(
        *handle.client().snapshot().borrow(),
        [torrent(1, TorrentState::Paused)]
    );
    assert_eq!(
        engine.1.lock().unwrap().as_deref(),
        Some(Path::new("custom/é"))
    );
    let database = Database::open(&paths).unwrap();
    assert_eq!(database.torrents().unwrap()[0].added_at, 123);
    assert_eq!(database.pending_magnets().unwrap().len(), 1);
}

#[tokio::test]
async fn spawn_forgets_pending_requests_for_torrents_the_engine_already_has() {
    let root = tempfile::tempdir().unwrap();
    let paths = Paths::portable(root.path());
    let mut database = Database::open(&paths).unwrap();
    let magnet = magnet();
    database
        .insert_magnet_torrent(&magnet, 123, "downloads", true)
        .unwrap();
    let engine = SharedEngine::new(vec![status(1, TorrentState::Running)]);

    let handle = ClientHandle::spawn(engine, database, TICK).await.unwrap();

    assert_eq!(
        *handle.client().snapshot().borrow(),
        [torrent(1, TorrentState::Running)]
    );
    let database = Database::open(&paths).unwrap();
    assert_eq!(database.torrents().unwrap()[0].added_at, 123);
    assert_eq!(database.pending_magnets().unwrap(), []);
}

#[tokio::test(start_paused = true)]
async fn a_failed_add_leaves_no_row() {
    let fixture = spawn(Vec::new()).await;

    let error = fixture
        .handle
        .client()
        .add(torrent_file(1), options(UNWRITABLE))
        .await
        .unwrap_err();

    assert!(
        matches!(error, ClientError::Engine(EngineError::Backend(_))),
        "{error:?}"
    );
    assert_eq!(fixture.rows(), Vec::new());
}

#[tokio::test(start_paused = true)]
async fn adding_a_torrent_the_engine_has_keeps_its_row() {
    let fixture = spawn(Vec::new()).await;
    // Added behind the client's back, so it has no row yet.
    fixture
        .engine
        .0
        .lock()
        .unwrap()
        .push(status(1, TorrentState::Running));

    let error = fixture
        .handle
        .client()
        .add(torrent_file(1), options(""))
        .await
        .unwrap_err();

    assert!(
        matches!(error, ClientError::Engine(EngineError::AlreadyAdded(known)) if known == id(1)),
        "{error:?}"
    );
    assert_eq!(fixture.rows(), vec![id(1)]);
}

#[tokio::test(start_paused = true)]
async fn pause_and_resume_are_published_before_they_return() {
    let fixture = spawn(vec![status(1, TorrentState::Running)]).await;
    let client = fixture.handle.client().clone();

    client.pause(id(1)).await.unwrap();
    assert_eq!(fixture.published(), vec![torrent(1, TorrentState::Paused)]);

    client.resume(id(1)).await.unwrap();
    assert_eq!(fixture.published(), vec![torrent(1, TorrentState::Running)]);
}

#[tokio::test(start_paused = true)]
async fn a_removed_torrent_is_gone_from_the_snapshot_when_remove_returns() {
    let fixture = spawn(vec![
        status(1, TorrentState::Running),
        status(2, TorrentState::Running),
    ])
    .await;

    fixture
        .handle
        .client()
        .remove(id(1), RemoveMode::KeepFiles)
        .await
        .unwrap();

    assert_eq!(fixture.published(), vec![torrent(2, TorrentState::Running)]);
}

#[tokio::test(start_paused = true)]
async fn a_removed_torrent_loses_its_row() {
    let fixture = spawn(vec![
        status(1, TorrentState::Running),
        status(2, TorrentState::Running),
    ])
    .await;

    fixture
        .handle
        .client()
        .remove(id(1), RemoveMode::KeepFiles)
        .await
        .unwrap();

    assert_eq!(fixture.rows(), vec![id(2)]);
}

#[tokio::test(start_paused = true)]
async fn engine_errors_reach_the_caller() {
    let fixture = spawn(Vec::new()).await;

    let error = fixture.handle.client().pause(id(9)).await.unwrap_err();

    assert!(
        matches!(error, ClientError::Engine(EngineError::UnknownTorrent(unknown)) if unknown == id(9)),
        "{error:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn shutdown_returns_the_engine() {
    let fixture = spawn(vec![status(1, TorrentState::Running)]).await;

    let engine = fixture.handle.shutdown().await;

    assert_eq!(engine.snapshot(), vec![status(1, TorrentState::Running)]);
}

#[tokio::test(start_paused = true)]
async fn a_client_clone_returns_stopped_after_shutdown() {
    let fixture = spawn(vec![status(1, TorrentState::Running)]).await;
    let client = fixture.handle.client().clone();

    fixture.handle.shutdown().await;

    let error = client.pause(id(1)).await.unwrap_err();
    assert!(matches!(error, ClientError::Stopped), "{error:?}");
}

#[tokio::test(start_paused = true)]
async fn lifetime_uploads_survive_an_engine_counter_reset_between_polls() {
    let fixture = spawn(vec![status(1, TorrentState::Running)]).await;
    let mut snapshot = fixture.handle.client().snapshot();

    for (session, lifetime) in [(100, 100), (30, 130)] {
        fixture.engine.set_session_uploaded(id(1), session);
        time::timeout(TICK * 2, snapshot.changed())
            .await
            .expect("published within two ticks")
            .unwrap();
        let torrents = snapshot.borrow();
        assert_eq!(torrents[0].status.session_uploaded, session);
        assert_eq!(torrents[0].uploaded, lifetime);
    }
}

#[tokio::test(start_paused = true)]
async fn pausing_keeps_uploads_made_since_the_last_poll() {
    let fixture = spawn(vec![status(1, TorrentState::Running)]).await;
    let start = Instant::now();

    fixture.engine.set_session_uploaded(id(1), 100);
    fixture.handle.client().pause(id(1)).await.unwrap();
    fixture.handle.client().resume(id(1)).await.unwrap();

    assert_eq!(start.elapsed(), Duration::ZERO, "no tick was needed");
    let published = fixture.published();
    assert_eq!(published[0].status.session_uploaded, 0);
    assert_eq!(published[0].uploaded, 100);
}

#[tokio::test(start_paused = true)]
async fn lifetime_uploads_are_saved_while_the_client_runs() {
    let fixture = spawn(vec![status(1, TorrentState::Running)]).await;
    let database = Database::open(&fixture.paths).unwrap();
    fixture.engine.set_session_uploaded(id(1), 100);

    time::timeout(Duration::from_secs(62), async {
        let mut checks = time::interval(TICK);
        loop {
            checks.tick().await;
            if database.torrents().unwrap()[0].uploaded == 100 {
                break;
            }
        }
    })
    .await
    .expect("upload totals are saved without shutting down");
}

#[tokio::test(start_paused = true)]
async fn lifetime_uploads_survive_shutdown_and_reopening() {
    let fixture = spawn(vec![status(1, TorrentState::Running)]).await;
    let mut snapshot = fixture.handle.client().snapshot();
    fixture.engine.set_session_uploaded(id(1), 100);
    time::timeout(TICK * 2, snapshot.changed())
        .await
        .expect("published within two ticks")
        .unwrap();
    let uploaded = snapshot.borrow()[0].uploaded;
    assert_eq!(uploaded, 100);

    let engine = fixture.handle.shutdown().await;
    engine.set_session_uploaded(id(1), 0);
    let database = Database::open(&fixture.paths).unwrap();
    let handle = ClientHandle::spawn(engine, database, TICK).await.unwrap();

    let snapshot = handle.client().snapshot();
    let torrents = snapshot.borrow();
    assert_eq!(torrents[0].status.session_uploaded, 0);
    assert_eq!(torrents[0].uploaded, uploaded);
}
