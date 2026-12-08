//! The client actor: publishing an engine's torrents and forwarding calls to it.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    future::{Ready, ready},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::time::{self, Instant};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};
use torrentide_core::instance::{
    Acquired, AddItem, Instance, OwnerGuard, Remote, Request, Response,
};
use torrentide_core::{
    AddOptions, AddSource, ClientError, ClientHandle, Database, DhtMode, Engine, EngineError, Goal,
    Magnet, Paths, Peer, PendingMagnet, Queue, QueueMove, RemoveMode, Settings, ShareRatio, Speed,
    StartMode, Torrent, TorrentFile, TorrentId, TorrentOverrides, TorrentState, TorrentStatus,
    Tracker, TrackerState, Url,
};

const TICK: Duration = Duration::from_secs(1);
/// A save path [`SharedEngine`] cannot add to.
const UNWRITABLE: &str = "unwritable";

async fn instance_client() -> (
    tempfile::TempDir,
    Paths,
    OwnerGuard,
    Remote,
    ClientHandle<SharedEngine>,
) {
    let root = tempfile::tempdir().unwrap();
    let paths = Paths::portable(root.path());
    let Acquired::Owner(owner) = Instance::acquire(&paths).unwrap() else {
        panic!("new data set already owned");
    };
    let Acquired::Running(remote) = Instance::acquire(&paths).unwrap() else {
        panic!("second acquire did not observe owner");
    };
    let handle = ClientHandle::spawn(
        SharedEngine::new(Vec::new()),
        Database::open(&paths).unwrap(),
        TICK,
        &Settings::first_run(&paths),
    )
    .await
    .unwrap();
    (root, paths, owner, remote, handle)
}

#[tokio::test]
async fn instance_round_trips_all_requests() {
    let (_root, paths, mut owner, remote, handle) = instance_client().await;
    owner.serve(handle.client().clone(), || false).unwrap();
    let mut settings = Settings::first_run(&paths);
    settings.downloads.start_paused = true;
    handle.client().apply(settings).await.unwrap();
    let add = remote
        .request(Request::Add {
            torrents: vec![AddItem::File { bytes: vec![7] }],
            start_mode: None,
        })
        .await
        .unwrap();
    let Response::Added { ids } = add else {
        panic!("expected Added, got {add:?}")
    };
    assert_eq!(ids, [id(7)]);
    let result = remote.request(Request::List).await.unwrap();
    let Response::Torrents(rows) = result else {
        panic!("expected Torrents, got {result:?}")
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, id(7));
    assert_eq!(rows[0].state, "paused");
    assert!(matches!(
        remote
            .request(Request::Resume { ids: ids.clone() })
            .await
            .unwrap(),
        Response::Ok
    ));
    let result = remote.request(Request::List).await.unwrap();
    assert!(matches!(result, Response::Torrents(rows) if rows[0].state == "running"));
    assert!(matches!(
        remote.request(Request::Pause { ids }).await.unwrap(),
        Response::Ok
    ));
    let result = remote.request(Request::List).await.unwrap();
    assert!(matches!(result, Response::Torrents(rows) if rows[0].state == "paused"));
    let urls = ["udp://b.example:1/announce", "http://a.example/announce"].map(String::from);
    assert!(matches!(
        remote
            .request(Request::SetTrackers {
                id: id(7),
                urls: urls.to_vec(),
            })
            .await
            .unwrap(),
        Response::Ok
    ));
    let result = remote
        .request(Request::Trackers { id: id(7) })
        .await
        .unwrap();
    let Response::Trackers(trackers) = result else {
        panic!("expected Trackers, got {result:?}")
    };
    let trackers: Vec<_> = trackers
        .iter()
        .map(|tracker| (tracker.url.as_str(), tracker.state.as_str()))
        .collect();
    assert_eq!(
        trackers,
        [
            (urls[1].as_str(), "not contacted"),
            (urls[0].as_str(), "not contacted")
        ]
    );
    let error = remote
        .request(Request::SetTrackers {
            id: id(7),
            urls: vec!["wss://c.example".into()],
        })
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid tracker URL wss://c.example: expected an http, https or udp tracker URL"
    );
    assert!(matches!(
        remote.request(Request::Show).await.unwrap(),
        Response::NoWindow
    ));
    owner.stop().await;
    handle.shutdown().await;
}

#[tokio::test]
async fn instance_rejects_wrong_version_without_blocking_other_connections() {
    let (_root, paths, mut owner, remote, handle) = instance_client().await;
    owner.serve(handle.client().clone(), || true).unwrap();
    time::timeout(Duration::from_secs(2), async {
        let mut stalled = UnixStream::connect(paths.state_dir().join("instance.sock")).await.unwrap();
        stalled.write_all(b"{\"version\":").await.unwrap();
        assert!(matches!(remote.request(Request::Show).await.unwrap(), Response::Ok));
        stalled.write_all(b"999,\"request\":\"Unknown\"}\n").await.unwrap();
        let mut response = String::new();
        BufReader::new(stalled).read_line(&mut response).await.unwrap();
        let result: Response = serde_json::from_str(&response).unwrap();
        assert!(matches!(result, Response::Error { message } if message.contains("protocol version 999")));
        assert!(matches!(remote.request(Request::List).await.unwrap(), Response::Torrents(rows) if rows.is_empty()));
    }).await.expect("independent connections remain responsive");
    owner.stop().await;
    let error = UnixStream::connect(paths.state_dir().join("instance.sock"))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
    handle.shutdown().await;
}

type Torrents = Arc<Mutex<Vec<TorrentStatus>>>;

/// An engine over a list the test can also change directly.
///
// A torrent file is one byte `b`; its id is `b` repeated. Adding to [`UNWRITABLE`] fails.
#[derive(Clone)]
struct SharedEngine(
    Torrents,
    Arc<Mutex<Option<PathBuf>>>,
    Restart,
    Arc<Mutex<PerTorrent>>,
);

/// What the client applied to each torrent. Every torrent has [`FILES`] files.
#[derive(Default)]
struct PerTorrent {
    limits: HashMap<TorrentId, Speed>,
    dht: HashMap<TorrentId, bool>,
    wanted: HashMap<TorrentId, HashSet<usize>>,
    first: HashMap<TorrentId, BTreeSet<usize>>,
    trackers: HashMap<TorrentId, Vec<Url>>,
}

const FILES: [&str; 2] = ["notes.txt", "movie.MKV"];

#[derive(Clone, Copy)]
enum Restart {
    Ready,
    Rollback,
    Fail,
    Stopped,
}

impl SharedEngine {
    fn new(torrents: Vec<TorrentStatus>) -> Self {
        Self(
            Arc::new(Mutex::new(torrents)),
            Arc::default(),
            Restart::Ready,
            Arc::default(),
        )
    }

    fn running(&self) -> Result<(), EngineError> {
        if matches!(self.2, Restart::Stopped) {
            return Err(EngineError::Stopped);
        }
        Ok(())
    }

    fn set_state(&self, id: TorrentId, state: TorrentState) -> Ready<Result<(), EngineError>> {
        if let Err(error) = self.running() {
            return ready(Err(error));
        }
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

    /// Whether the torrent has metadata; fails like a real engine for a missing torrent.
    fn resolved(&self, id: TorrentId) -> Result<bool, EngineError> {
        self.running()?;
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|torrent| torrent.id == id)
            .map(|torrent| torrent.state != TorrentState::FetchingMetadata)
            .ok_or(EngineError::UnknownTorrent(id))
    }

    fn with_metadata(&self, id: TorrentId) -> Result<(), EngineError> {
        if self.resolved(id)? {
            Ok(())
        } else {
            Err(EngineError::MetadataPending(id))
        }
    }

    fn limits(&self, id: TorrentId) -> Option<Speed> {
        self.3.lock().unwrap().limits.get(&id).cloned()
    }

    fn dht(&self, id: TorrentId) -> Option<bool> {
        self.3.lock().unwrap().dht.get(&id).copied()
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
    fn set_rate_limits(&self, _: &Speed) -> Result<(), EngineError> {
        self.running()
    }

    fn needs_restart(&self, _: &Settings) -> bool {
        true
    }

    fn reconfigure(&mut self, _: &Settings) -> impl Future<Output = Result<(), EngineError>> {
        if let Err(error) = self.running() {
            return ready(Err(error));
        }
        let mut torrents = self.0.lock().unwrap();
        if matches!(self.2, Restart::Fail) {
            torrents.clear();
            self.2 = Restart::Stopped;
            return ready(Err(EngineError::RestartFailed {
                source: "new session failed".into(),
                rollback: "old session failed".into(),
            }));
        }
        // A new session forgets per-torrent limits and file order.
        let mut per_torrent = self.3.lock().unwrap();
        per_torrent.limits.clear();
        per_torrent.first.clear();
        drop(per_torrent);
        torrents.retain(|torrent| torrent.id != magnet().id());
        for torrent in torrents.iter_mut() {
            torrent.session_uploaded = 0;
        }
        if matches!(self.2, Restart::Rollback) {
            return ready(Err(EngineError::Backend("new session failed".into())));
        }
        ready(Ok(()))
    }

    fn torrent_id(&self, source: &AddSource) -> Result<TorrentId, EngineError> {
        self.running()?;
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
            let state = if options.start_mode == StartMode::Paused {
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
        if let Err(error) = self.running() {
            return ready(Err(error));
        }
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

    fn set_torrent_limits(&self, id: TorrentId, limits: &Speed) -> Result<(), EngineError> {
        self.with_metadata(id)?;
        self.3.lock().unwrap().limits.insert(id, limits.clone());
        Ok(())
    }

    fn set_torrent_dht(
        &self,
        id: TorrentId,
        enabled: bool,
    ) -> impl Future<Output = Result<(), EngineError>> {
        ready(self.with_metadata(id).map(|()| {
            self.3.lock().unwrap().dht.insert(id, enabled);
        }))
    }

    fn is_private(&self, id: TorrentId) -> Result<bool, EngineError> {
        self.resolved(id).map(|_| false)
    }

    fn files(&self, id: TorrentId) -> Result<Vec<TorrentFile>, EngineError> {
        if !self.resolved(id)? {
            return Ok(Vec::new());
        }
        let per_torrent = self.3.lock().unwrap();
        let wanted = per_torrent.wanted.get(&id);
        let first = per_torrent.first.get(&id);
        Ok(FILES
            .iter()
            .enumerate()
            .map(|(index, name)| TorrentFile {
                index,
                path: PathBuf::from(name),
                size: 50,
                done: 0,
                wanted: wanted.is_none_or(|wanted| wanted.contains(&index)),
                download_first: first.is_some_and(|first| first.contains(&index)),
                priority: 0,
                piece_map: Vec::new(),
            })
            .collect())
    }

    fn set_wanted_files(
        &self,
        id: TorrentId,
        wanted: &HashSet<usize>,
    ) -> impl Future<Output = Result<(), EngineError>> {
        ready(self.with_metadata(id).map(|()| {
            self.3.lock().unwrap().wanted.insert(id, wanted.clone());
        }))
    }

    fn set_download_first(
        &self,
        id: TorrentId,
        files: &BTreeSet<usize>,
    ) -> Result<(), EngineError> {
        self.with_metadata(id)?;
        self.3.lock().unwrap().first.insert(id, files.clone());
        Ok(())
    }

    fn peers(&self, id: TorrentId) -> Result<Vec<Peer>, EngineError> {
        self.resolved(id).map(|_| Vec::new())
    }

    fn add_peers(
        &self,
        _: TorrentId,
        _: &[torrentide_core::PeerAddr],
    ) -> Result<usize, EngineError> {
        unreachable!("these scenarios don't use manual peer discovery")
    }

    fn trackers(&self, id: TorrentId) -> Result<Vec<Tracker>, EngineError> {
        self.resolved(id)?;
        let per_torrent = self.3.lock().unwrap();
        let mut trackers: Vec<_> = per_torrent
            .trackers
            .get(&id)
            .into_iter()
            .flatten()
            .map(|url| Tracker {
                url: url.clone(),
                state: TrackerState::NotContacted,
                next_announce: None,
            })
            .collect();
        trackers.sort_unstable_by(|a, b| a.url.cmp(&b.url));
        Ok(trackers)
    }

    fn set_trackers(
        &self,
        id: TorrentId,
        trackers: &[Url],
    ) -> impl Future<Output = Result<(), EngineError>> {
        ready(self.with_metadata(id).map(|()| {
            self.3
                .lock()
                .unwrap()
                .trackers
                .insert(id, trackers.to_vec());
        }))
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
        size: 100,
        done: 0,
        download_rate: 0,
        upload_rate: 0,
        session_uploaded: 0,
        session_downloaded: 0,
        connected_seeds: 0,
        connected_peers: 0,
        finished: false,
        tracker: None,
        save_path: None,
        private: false,
    }
}

fn torrent(byte: u8, state: TorrentState) -> Torrent {
    Torrent {
        status: status(byte, state),
        uploaded: 0,
        ratio: ShareRatio::new(0, 100),
        seeding_time: Duration::ZERO,
        queue_position: u32::from(byte - 1),
        added_at: 0,
        completed_at: None,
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
        create_subfolder: true,
        start_mode: StartMode::Paused,
    }
}

struct Fixture {
    engine: SharedEngine,
    handle: ClientHandle<SharedEngine>,
    paths: Paths,
    _root: tempfile::TempDir,
}

fn strip_timestamps(torrents: &[Torrent]) -> Vec<Torrent> {
    torrents
        .iter()
        .cloned()
        .map(|mut torrent| {
            torrent.added_at = 0;
            torrent.completed_at = None;
            torrent
        })
        .collect()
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
        strip_timestamps(&self.handle.client().snapshot().borrow())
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
        database.insert_torrent(row, 0, StartMode::Paused).unwrap();
    }
    let engine = SharedEngine::new(torrents);
    let handle = ClientHandle::spawn(engine.clone(), database, TICK, &Settings::first_run(&paths))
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
        strip_timestamps(&snapshot.borrow()),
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
                create_subfolder: true,
                start_mode: StartMode::Paused,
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
        .insert_magnet_torrent(&magnet, 123, "custom/é", StartMode::Paused)
        .unwrap();
    let engine = SharedEngine::new(Vec::new());

    let handle = ClientHandle::spawn(engine.clone(), database, TICK, &Settings::first_run(&paths))
        .await
        .unwrap();

    assert_eq!(
        strip_timestamps(&handle.client().snapshot().borrow()),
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
        .insert_magnet_torrent(&magnet, 123, "downloads", StartMode::Paused)
        .unwrap();
    let engine = SharedEngine::new(vec![status(1, TorrentState::Running)]);

    let handle = ClientHandle::spawn(engine, database, TICK, &Settings::first_run(&paths))
        .await
        .unwrap();

    assert_eq!(
        strip_timestamps(&handle.client().snapshot().borrow()),
        [torrent(1, TorrentState::Paused)]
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
    let handle = ClientHandle::spawn(engine, database, TICK, &Settings::first_run(&fixture.paths))
        .await
        .unwrap();

    let snapshot = handle.client().snapshot();
    let torrents = snapshot.borrow();
    assert_eq!(torrents[0].status.session_uploaded, 0);
    assert_eq!(torrents[0].uploaded, uploaded);
}

#[tokio::test]
async fn reconfigure_restores_pending_magnets() {
    for restart in [Restart::Ready, Restart::Rollback] {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::portable(root.path());
        let mut database = Database::open(&paths).unwrap();
        database
            .insert_magnet_torrent(&magnet(), 123, "custom", StartMode::Paused)
            .unwrap();
        let mut engine = SharedEngine::new(Vec::new());
        engine.2 = restart;
        let handle =
            ClientHandle::spawn(engine.clone(), database, TICK, &Settings::first_run(&paths))
                .await
                .unwrap();
        *engine.1.lock().unwrap() = None;
        let client = handle.client();
        let result = client.apply(Settings::first_run(&paths)).await;
        assert_eq!(result.is_err(), matches!(restart, Restart::Rollback));
        assert_eq!(
            strip_timestamps(&client.snapshot().borrow()),
            [torrent(1, TorrentState::Paused)]
        );
        assert_eq!(
            engine.1.lock().unwrap().as_deref(),
            Some(Path::new("custom"))
        );
        assert_eq!(
            Database::open(&paths)
                .unwrap()
                .pending_magnets()
                .unwrap()
                .len(),
            1
        );
        handle.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn reconfigure_keeps_lifetime_uploads_including_bytes_since_the_last_poll() {
    let fixture = spawn(vec![status(2, TorrentState::Running)]).await;
    let client = fixture.handle.client();
    fixture.engine.set_session_uploaded(id(2), 100);
    client
        .apply(Settings::first_run(&fixture.paths))
        .await
        .unwrap();
    let snapshot = client.snapshot();
    assert_eq!(snapshot.borrow()[0].status.session_uploaded, 0);
    assert_eq!(snapshot.borrow()[0].uploaded, 100);
    fixture.engine.set_session_uploaded(id(2), 25);
    client.resume(id(2)).await.unwrap();
    assert_eq!(snapshot.borrow()[0].uploaded, 125);
}

#[tokio::test]
async fn reconfigure_failed_rollback_leaves_the_actor_answering_requests() {
    let root = tempfile::tempdir().unwrap();
    let paths = Paths::portable(root.path());
    let database = Database::open(&paths).unwrap();
    let mut engine = SharedEngine::new(vec![status(2, TorrentState::Running)]);
    engine.2 = Restart::Fail;
    let handle = ClientHandle::spawn(engine, database, TICK, &Settings::first_run(&paths))
        .await
        .unwrap();
    let client = handle.client();
    assert!(matches!(
        client.apply(Settings::first_run(&paths)).await,
        Err(ClientError::Engine(EngineError::RestartFailed { .. }))
    ));
    assert!(client.snapshot().borrow().is_empty());
    assert!(matches!(
        client.pause(id(2)).await,
        Err(ClientError::Engine(EngineError::Stopped))
    ));
    assert!(matches!(
        client.add(torrent_file(3), options("downloads")).await,
        Err(ClientError::Engine(EngineError::Stopped))
    ));
    handle.shutdown().await;
}

fn one_download() -> Queue {
    Queue {
        max_downloads: std::num::NonZeroU16::MIN,
        ..Queue::default()
    }
}

fn states(handle: &ClientHandle<SharedEngine>) -> Vec<TorrentState> {
    handle
        .client()
        .snapshot()
        .borrow()
        .iter()
        .map(|torrent| torrent.status.state.clone())
        .collect()
}

#[tokio::test(start_paused = true)]
async fn queue_resume_waits_and_pause_frees_the_slot() {
    use TorrentState::{Paused, Queued, Running};

    let fixture = spawn(vec![status(2, Running), status(3, Paused)]).await;
    let client = fixture.handle.client();
    let mut settings = Settings::first_run(&fixture.paths);
    settings.queue = one_download();
    client.apply(settings.clone()).await.unwrap();
    client.resume(id(3)).await.unwrap();
    assert_eq!(states(&fixture.handle), [Running, Queued]);
    settings.queue.enabled = false;
    client.apply(settings).await.unwrap();
    assert_eq!(states(&fixture.handle), [Running, Running]);
    let mut settings = Settings::first_run(&fixture.paths);
    settings.queue = one_download();
    client.apply(settings).await.unwrap();
    assert_eq!(states(&fixture.handle), [Running, Queued]);
    client.pause(id(2)).await.unwrap();
    assert_eq!(states(&fixture.handle), [Paused, Running]);
}

#[tokio::test(start_paused = true)]
async fn queue_move_switches_running_torrents_and_force_start_bypasses_the_cap() {
    use TorrentState::{Queued, Running};

    let fixture = spawn(vec![status(2, Running), status(3, Running)]).await;
    let client = fixture.handle.client();
    let mut settings = Settings::first_run(&fixture.paths);
    settings.queue = one_download();
    client.apply(settings).await.unwrap();
    client
        .move_in_queue(&[id(3)], QueueMove::Top)
        .await
        .unwrap();
    assert_eq!(fixture.rows(), [id(3), id(2)]);
    assert_eq!(states(&fixture.handle), [Running, Queued]);
    client.force_start(id(2)).await.unwrap();
    assert_eq!(states(&fixture.handle), [Running, Running]);
    client.resume(id(2)).await.unwrap();
    assert_eq!(states(&fixture.handle), [Running, Queued]);
}

#[tokio::test(start_paused = true)]
async fn queue_intent_survives_restart_and_upgrade_keeps_legacy_pauses() {
    use TorrentState::{Paused, Queued, Running};

    let root = tempfile::tempdir().unwrap();
    let paths = Paths::portable(root.path());
    drop(Database::open(&paths).unwrap());
    let connection = rusqlite::Connection::open(Database::file_path(&paths)).unwrap();
    connection
        .execute(
            "INSERT INTO torrent (info_hash, queue_position, added_at) VALUES (?1, 0, 0)",
            [id(1).info_hash()],
        )
        .unwrap();
    drop(connection);
    let engine = SharedEngine::new(vec![
        status(1, Paused),
        status(2, Running),
        status(3, Running),
        status(4, Running),
    ]);
    let database = Database::open(&paths).unwrap();
    let mut settings = Settings::first_run(&paths);
    settings.queue = one_download();
    let handle = ClientHandle::spawn(engine, database, TICK, &settings)
        .await
        .unwrap();
    assert_eq!(states(&handle), [Paused, Running, Queued, Queued]);
    handle.client().force_start(id(4)).await.unwrap();
    let engine = handle.shutdown().await;
    let database = Database::open(&paths).unwrap();
    let handle = ClientHandle::spawn(engine, database, TICK, &settings)
        .await
        .unwrap();
    assert_eq!(states(&handle), [Paused, Running, Queued, Running]);
    handle.client().pause(id(2)).await.unwrap();
    assert_eq!(states(&handle), [Paused, Paused, Running, Running]);
}

fn seed_status(byte: u8, state: TorrentState) -> TorrentStatus {
    let mut status = status(byte, state);
    status.done = status.size;
    status
}

#[tokio::test(start_paused = true)]
async fn finished_fires_once_for_a_peer_download_not_for_existing_data() {
    use tokio::sync::broadcast::error::TryRecvError;

    let existing = seed_status(1, TorrentState::Running);
    let fixture = spawn(vec![
        existing.clone(),
        status(2, TorrentState::FetchingMetadata),
        status(3, TorrentState::Checking),
    ])
    .await;
    let mut finished = fixture.handle.client().finished();
    assert_eq!(finished.try_recv(), Err(TryRecvError::Empty));

    let mut checking = seed_status(2, TorrentState::Checking);
    checking.name = Some("payload".into());
    *fixture.engine.0.lock().unwrap() = vec![
        existing,
        checking.clone(),
        seed_status(3, TorrentState::Running),
    ];
    after_tick(&fixture.handle, TICK).await;
    assert_eq!(finished.try_recv(), Err(TryRecvError::Empty));

    let mut done = checking.clone();
    done.state = TorrentState::Running;
    done.session_downloaded = done.size;
    fixture.engine.0.lock().unwrap()[1] = done.clone();
    after_tick(&fixture.handle, TICK).await;
    let event = finished.try_recv().expect("download completed");
    assert_eq!(event.id, id(2));
    assert_eq!(event.name, "payload");

    fixture.engine.0.lock().unwrap()[1] = checking;
    after_tick(&fixture.handle, TICK).await;
    fixture.engine.0.lock().unwrap()[1] = done;
    after_tick(&fixture.handle, TICK).await;
    assert_eq!(finished.try_recv(), Err(TryRecvError::Empty));
    let rows = Database::open(&fixture.paths).unwrap().torrents().unwrap();
    assert!(rows.iter().all(|row| row.completed_at.is_some()));
}

async fn after_tick(handle: &ClientHandle<SharedEngine>, elapsed: Duration) {
    time::advance(elapsed).await;
    // A request makes a synchronous refresh observable even if a timer is also ready.
    handle
        .client()
        .move_in_queue(&[], QueueMove::Top)
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn seeding_ratio_goal_pauses_and_releases_the_next_queue_slot() {
    use TorrentState::{Paused, Queued, Running};

    let fixture = spawn(vec![seed_status(2, Running), seed_status(3, Paused)]).await;
    let mut settings = Settings::first_run(&fixture.paths);
    settings.queue.max_seeds = std::num::NonZeroU16::MIN;
    settings.seeding.ratio = Some("0.50".parse().unwrap());
    let client = fixture.handle.client();
    client.apply(settings).await.unwrap();
    client.resume(id(3)).await.unwrap();
    assert_eq!(states(&fixture.handle), [Running, Queued]);
    fixture.engine.set_session_uploaded(id(2), 49);
    after_tick(&fixture.handle, TICK).await;
    assert_eq!(states(&fixture.handle), [Running, Queued]);
    fixture.engine.set_session_uploaded(id(2), 50);
    let mut published = client.snapshot();
    time::timeout(
        TICK * 2,
        published.wait_for(|torrents| torrents[0].status.state == Paused),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(states(&fixture.handle), [Paused, Running]);
    assert_eq!(fixture.published()[0].ratio, ShareRatio::new(1, 2));
    let rows = Database::open(&fixture.paths).unwrap().torrents().unwrap();
    assert!(rows[0].goal_reached);
    assert_eq!(rows[0].stopped, Some(true));
    assert_eq!(rows[0].uploaded, 50);
}

#[tokio::test(start_paused = true)]
async fn seeding_time_goal_excludes_paused_queued_and_downloading_time() {
    use TorrentState::{Paused, Queued, Running};

    let fixture = spawn(vec![status(2, Running), seed_status(3, Paused)]).await;
    let mut settings = Settings::first_run(&fixture.paths);
    settings.queue.max_active = std::num::NonZeroU16::MIN;
    settings.seeding.minutes = Some(std::num::NonZeroU32::MIN);
    let client = fixture.handle.client();
    client.apply(settings).await.unwrap();
    after_tick(&fixture.handle, Duration::from_secs(90)).await;
    assert_eq!(fixture.published()[0].seeding_time, Duration::ZERO);
    assert_eq!(fixture.published()[1].seeding_time, Duration::ZERO);
    client.resume(id(3)).await.unwrap();
    after_tick(&fixture.handle, Duration::from_secs(90)).await;
    assert_eq!(states(&fixture.handle), [Running, Queued]);
    assert_eq!(fixture.published()[1].seeding_time, Duration::ZERO);
    client.pause(id(2)).await.unwrap();
    after_tick(&fixture.handle, Duration::from_secs(35)).await;
    client.pause(id(3)).await.unwrap();
    after_tick(&fixture.handle, Duration::from_secs(90)).await;
    assert_eq!(fixture.published()[1].seeding_time, Duration::from_secs(35));
    client.resume(id(3)).await.unwrap();
    after_tick(&fixture.handle, Duration::from_secs(24)).await;
    assert_eq!(states(&fixture.handle), [Paused, Running]);
    after_tick(&fixture.handle, TICK).await;
    assert_eq!(states(&fixture.handle), [Paused, Paused]);
    assert_eq!(fixture.published()[1].seeding_time, Duration::from_secs(60));
}

#[tokio::test(start_paused = true)]
async fn seeding_progress_and_goal_exemption_survive_restarts_and_limit_changes() {
    let fixture = spawn(vec![seed_status(2, TorrentState::Running)]).await;
    let mut settings = Settings::first_run(&fixture.paths);
    settings.seeding.minutes = Some(std::num::NonZeroU32::MIN);
    after_tick(&fixture.handle, Duration::from_secs(25)).await;
    fixture
        .handle
        .client()
        .apply(settings.clone())
        .await
        .unwrap();
    assert_eq!(fixture.published()[0].seeding_time, Duration::from_secs(25));
    let engine = fixture.handle.shutdown().await;
    let db = Database::open(&fixture.paths).unwrap();
    assert_eq!(
        db.torrents().unwrap()[0].seeding_time,
        Duration::from_secs(25)
    );
    time::advance(Duration::from_secs(90)).await;
    let handle = ClientHandle::spawn(engine, db, TICK, &settings)
        .await
        .unwrap();
    after_tick(&handle, Duration::from_secs(35)).await;
    assert_eq!(states(&handle), [TorrentState::Paused]);
    let engine = handle.shutdown().await;
    let db = Database::open(&fixture.paths).unwrap();
    assert!(db.torrents().unwrap()[0].goal_reached);
    let handle = ClientHandle::spawn(engine, db, TICK, &settings)
        .await
        .unwrap();
    handle.client().resume(id(2)).await.unwrap();
    settings.seeding.ratio = Some("0.01".parse().unwrap());
    handle.client().apply(settings).await.unwrap();
    after_tick(&handle, Duration::from_secs(120)).await;
    assert_eq!(states(&handle), [TorrentState::Running]);
    assert_eq!(
        handle.client().snapshot().borrow()[0].seeding_time,
        Duration::from_secs(180)
    );
}

#[tokio::test(start_paused = true)]
async fn seeding_goals_do_not_pause_forced_seeds_or_unlimited_seeds() {
    let fixture = spawn(vec![seed_status(2, TorrentState::Running)]).await;
    let client = fixture.handle.client();
    fixture.engine.set_session_uploaded(id(2), 500);
    let db = Database::open(&fixture.paths).unwrap();
    time::timeout(Duration::from_secs(62), async {
        let mut checks = time::interval(TICK);
        loop {
            checks.tick().await;
            let rows = db.torrents().unwrap();
            if rows[0].uploaded == 500 && rows[0].seeding_time >= Duration::from_secs(60) {
                assert!(!rows[0].goal_reached);
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(states(&fixture.handle), [TorrentState::Running]);
    client.force_start(id(2)).await.unwrap();
    let mut settings = Settings::first_run(&fixture.paths);
    settings.seeding.minutes = Some(std::num::NonZeroU32::MIN);
    settings.seeding.ratio = Some("1.00".parse().unwrap());
    client.apply(settings).await.unwrap();
    after_tick(&fixture.handle, TICK).await;
    assert_eq!(states(&fixture.handle), [TorrentState::Running]);
    assert!(!db.torrents().unwrap()[0].goal_reached);
}

fn limited(upload: u32) -> TorrentOverrides {
    TorrentOverrides {
        speed: Speed {
            download_limit: None,
            upload_limit: std::num::NonZeroU32::new(upload),
        },
        dht: DhtMode::Disabled,
        ..TorrentOverrides::default()
    }
}

#[tokio::test(start_paused = true)]
async fn overrides_beat_global_settings_and_clearing_falls_back() {
    let fixture = spawn(vec![status(1, TorrentState::Running)]).await;
    let client = fixture.handle.client();
    assert_eq!(fixture.engine.limits(id(1)), Some(Speed::default()));
    assert_eq!(fixture.engine.dht(id(1)), Some(true));

    client.set_overrides(id(1), limited(10)).await.unwrap();
    assert_eq!(fixture.engine.limits(id(1)), Some(limited(10).speed));
    assert_eq!(fixture.engine.dht(id(1)), Some(false));
    assert_eq!(client.details(id(1)).await.unwrap().overrides, limited(10));

    client
        .set_overrides(id(1), TorrentOverrides::default())
        .await
        .unwrap();
    assert_eq!(fixture.engine.limits(id(1)), Some(Speed::default()));
    assert_eq!(fixture.engine.dht(id(1)), Some(true));
    assert_eq!(
        client.details(id(1)).await.unwrap().overrides,
        TorrentOverrides::default()
    );
}

#[tokio::test(start_paused = true)]
async fn a_torrent_cannot_use_the_dht_while_it_is_off_globally() {
    let fixture = spawn(vec![status(2, TorrentState::Running)]).await;
    let client = fixture.handle.client();
    let overrides = TorrentOverrides {
        dht: DhtMode::Enabled,
        ..TorrentOverrides::default()
    };
    client.set_overrides(id(2), overrides).await.unwrap();
    assert_eq!(fixture.engine.dht(id(2)), Some(true));

    let mut settings = Settings::first_run(&fixture.paths);
    settings.bittorrent.dht = false;
    client.apply(settings).await.unwrap();

    assert_eq!(fixture.engine.dht(id(2)), Some(false));
}

#[tokio::test(start_paused = true)]
async fn overrides_survive_restart_and_are_applied_again() {
    let fixture = spawn(vec![status(1, TorrentState::Running)]).await;
    fixture
        .handle
        .client()
        .set_overrides(id(1), limited(10))
        .await
        .unwrap();
    let engine = fixture.handle.shutdown().await;
    *engine.3.lock().unwrap() = PerTorrent::default();

    let database = Database::open(&fixture.paths).unwrap();
    let handle = ClientHandle::spawn(
        engine.clone(),
        database,
        TICK,
        &Settings::first_run(&fixture.paths),
    )
    .await
    .unwrap();

    assert_eq!(engine.limits(id(1)), Some(limited(10).speed));
    assert_eq!(engine.dht(id(1)), Some(false));
    assert_eq!(
        handle.client().details(id(1)).await.unwrap().overrides,
        limited(10)
    );
}

#[tokio::test(start_paused = true)]
async fn a_session_restart_gets_the_torrent_limits_again() {
    let fixture = spawn(vec![status(2, TorrentState::Running)]).await;
    let client = fixture.handle.client();
    client.set_overrides(id(2), limited(10)).await.unwrap();

    client
        .apply(Settings::first_run(&fixture.paths))
        .await
        .unwrap();

    assert_eq!(fixture.engine.limits(id(2)), Some(limited(10).speed));
}

#[tokio::test(start_paused = true)]
async fn removing_a_torrent_drops_its_overrides() {
    let fixture = spawn(vec![status(1, TorrentState::Running)]).await;
    let client = fixture.handle.client();
    client.set_overrides(id(1), limited(10)).await.unwrap();

    client.remove(id(1), RemoveMode::KeepFiles).await.unwrap();
    client
        .add(torrent_file(1), options("downloads"))
        .await
        .unwrap();

    assert_eq!(
        client.details(id(1)).await.unwrap().overrides,
        TorrentOverrides::default()
    );
    assert_eq!(
        Database::open(&fixture.paths)
            .unwrap()
            .torrent_overrides()
            .unwrap(),
        HashMap::new()
    );
}

#[tokio::test(start_paused = true)]
async fn overrides_of_an_unknown_torrent_are_refused() {
    let fixture = spawn(Vec::new()).await;

    let error = fixture
        .handle
        .client()
        .set_overrides(id(1), limited(10))
        .await
        .unwrap_err();

    assert!(
        matches!(error, ClientError::Engine(EngineError::UnknownTorrent(missing)) if missing == id(1)),
        "{error:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn overrides_reach_a_magnet_once_its_metadata_arrives() {
    let fixture = spawn(vec![status(1, TorrentState::FetchingMetadata)]).await;
    let client = fixture.handle.client();

    client.set_overrides(id(1), limited(10)).await.unwrap();
    assert_eq!(fixture.engine.limits(id(1)), None);

    fixture.engine.0.lock().unwrap()[0].state = TorrentState::Running;
    after_tick(&fixture.handle, TICK).await;

    assert_eq!(fixture.engine.limits(id(1)), Some(limited(10).speed));
}

#[tokio::test(start_paused = true)]
async fn torrent_seeding_goals_beat_the_global_goal() {
    use TorrentState::{Paused, Running};

    let fixture = spawn(vec![seed_status(2, Running), seed_status(3, Running)]).await;
    let client = fixture.handle.client();
    let mut settings = Settings::first_run(&fixture.paths);
    settings.seeding.ratio = Some("0.50".parse().unwrap());
    client.apply(settings).await.unwrap();
    let no_goal = TorrentOverrides {
        ratio: Goal::Disabled,
        ..TorrentOverrides::default()
    };
    let higher_goal = TorrentOverrides {
        ratio: Goal::Value("1".parse().unwrap()),
        ..TorrentOverrides::default()
    };
    client.set_overrides(id(2), no_goal).await.unwrap();
    client.set_overrides(id(3), higher_goal).await.unwrap();

    fixture.engine.set_session_uploaded(id(2), 100);
    fixture.engine.set_session_uploaded(id(3), 50);
    after_tick(&fixture.handle, TICK).await;
    assert_eq!(states(&fixture.handle), [Running, Running]);

    fixture.engine.set_session_uploaded(id(3), 100);
    after_tick(&fixture.handle, TICK).await;
    assert_eq!(states(&fixture.handle), [Running, Paused]);
}

#[tokio::test(start_paused = true)]
async fn toggling_a_file_keeps_the_other_files_choice() {
    let fixture = spawn(vec![status(1, TorrentState::Running)]).await;
    let client = fixture.handle.client();
    let wanted = || async {
        client
            .details(id(1))
            .await
            .unwrap()
            .files
            .iter()
            .map(|file| file.wanted)
            .collect::<Vec<_>>()
    };

    client.set_file_wanted(id(1), 0, false).await.unwrap();
    assert_eq!(wanted().await, [false, true]);
    client.set_file_wanted(id(1), 1, false).await.unwrap();
    assert_eq!(wanted().await, [false, false]);
    client.set_file_wanted(id(1), 0, true).await.unwrap();
    assert_eq!(wanted().await, [true, false]);
}

fn download_first(fixture: &Fixture, id: TorrentId) -> Option<BTreeSet<usize>> {
    fixture.engine.3.lock().unwrap().first.get(&id).cloned()
}

#[tokio::test(start_paused = true)]
async fn added_torrents_download_files_with_a_chosen_extension_first() {
    let fixture = spawn(vec![status(2, TorrentState::Running)]).await;
    let client = fixture.handle.client();
    let mut settings = Settings::first_run(&fixture.paths);
    settings.downloads.download_first = vec!["mkv".parse().unwrap()];
    client.apply(settings.clone()).await.unwrap();

    client
        .add(torrent_file(3), options("downloads"))
        .await
        .unwrap();

    let files = client.details(id(3)).await.unwrap().files;
    let first: Vec<_> = files.iter().map(|file| file.download_first).collect();
    assert_eq!(first, [false, true]);
    assert_eq!(download_first(&fixture, id(2)), None);
    client.apply(settings).await.unwrap();
    assert_eq!(download_first(&fixture, id(3)), Some(BTreeSet::from([1])));
}

#[tokio::test(start_paused = true)]
async fn download_first_choices_survive_restart() {
    let fixture = spawn(vec![status(1, TorrentState::Running)]).await;
    let client = fixture.handle.client();
    client
        .set_file_download_first(id(1), 0, true)
        .await
        .unwrap();
    client
        .set_file_download_first(id(1), 1, true)
        .await
        .unwrap();
    client
        .set_file_download_first(id(1), 1, false)
        .await
        .unwrap();
    let engine = fixture.handle.shutdown().await;
    *engine.3.lock().unwrap() = PerTorrent::default();

    let database = Database::open(&fixture.paths).unwrap();
    let handle = ClientHandle::spawn(
        engine.clone(),
        database,
        TICK,
        &Settings::first_run(&fixture.paths),
    )
    .await
    .unwrap();

    assert_eq!(
        engine.3.lock().unwrap().first.get(&id(1)),
        Some(&BTreeSet::from([0]))
    );
    handle
        .client()
        .remove(id(1), RemoveMode::KeepFiles)
        .await
        .unwrap();
    assert_eq!(
        Database::open(&fixture.paths)
            .unwrap()
            .download_first_files()
            .unwrap(),
        HashMap::new()
    );
}

#[tokio::test(start_paused = true)]
async fn download_first_waits_for_metadata() {
    let fixture = spawn(vec![status(1, TorrentState::FetchingMetadata)]).await;

    let error = fixture
        .handle
        .client()
        .set_file_download_first(id(1), 0, true)
        .await
        .unwrap_err();

    assert!(
        matches!(error, ClientError::Engine(EngineError::MetadataPending(pending)) if pending == id(1)),
        "{error:?}"
    );
}
