//! BitTorrent engine for Torrentide, backed by librqbit.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    net::{Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
};

use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, ListenerOptions,
    ManagedTorrent, Session, SessionOptions, SessionPersistenceConfig, TorrentStats,
    TorrentStatsState,
    dht::{DhtPersistenceConfig, Id20},
};
use tokio::task::{self, JoinHandle};
use torrentide_core::{
    AddOptions, AddSource, BoxError, Engine, EngineError, Magnet, Paths, RemoveMode, Settings,
    TorrentId, TorrentState, TorrentStatus,
};
use url::Url;

/// The librqbit session's torrent list and fastresume data, under [`Paths::data_dir`].
const SESSION_DIR_NAME: &str = "engine";
/// The DHT routing table, under [`Paths::state_dir`]: losing it only slows the next bootstrap.
const DHT_FILE_NAME: &str = "dht.json";

/// [`Engine`] backed by a librqbit [`Session`].
pub struct RqbitEngine {
    session: Arc<Session>,
    pending: Arc<Mutex<HashMap<TorrentId, Pending>>>,
}

struct Pending {
    magnet: Magnet,
    output_folder: String,
    state: PendingState,
    task: Option<JoinHandle<()>>,
}

enum PendingState {
    Fetching,
    Adding,
    Paused,
    Failed(String),
}

impl Pending {
    fn abort_fetch(&mut self) {
        // Call only with the map locked while Fetching: the task takes the same lock
        // to enter Adding, so abort cannot interrupt session registration.
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl RqbitEngine {
    /// Starts a session for `settings`, restoring the torrents of the last run.
    ///
    /// # Errors
    ///
    /// [`EngineError::Backend`] if librqbit cannot create or initialize the session.
    pub async fn start(paths: &Paths, settings: &Settings) -> Result<Self, EngineError> {
        let session = Session::new_with_opts(
            settings.downloads.dir.clone(),
            session_options(paths, settings),
        )
        .await
        .map_err(backend)?;
        Ok(Self::new(session))
    }

    /// Stops the session and background tasks.
    ///
    /// # Panics
    ///
    /// If a metadata task panicked while holding the pending map or during shutdown.
    pub async fn stop(&self) {
        let tasks = {
            let mut pending = self.pending.lock().unwrap();
            let mut tasks = Vec::new();
            for entry in pending.values_mut() {
                match entry.state {
                    PendingState::Fetching => entry.abort_fetch(),
                    PendingState::Adding => tasks.extend(entry.task.take()),
                    PendingState::Paused | PendingState::Failed(_) => {}
                }
            }
            tasks
        };
        for task in tasks {
            wait_for_task(task).await;
        }
        self.pending.lock().unwrap().clear();
        self.session.stop().await;
    }

    /// Wraps an existing session without any pending magnets.
    #[must_use]
    pub fn new(session: Arc<Session>) -> Self {
        Self {
            session,
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn torrent(&self, id: TorrentId) -> Result<Arc<ManagedTorrent>, EngineError> {
        self.session
            .get(Id20::new(id.info_hash()).into())
            .ok_or(EngineError::UnknownTorrent(id))
    }

    fn spawn_fetch(&self, magnet: &Magnet, output_folder: &str) -> JoinHandle<()> {
        let session = Arc::clone(&self.session);
        let pending = Arc::clone(&self.pending);
        let id = magnet.id();
        let uri = canonical_uri(magnet);
        let peers = magnet.peers().to_vec();
        let trackers = (!magnet.trackers().is_empty())
            .then(|| magnet.trackers().iter().map(ToString::to_string).collect());
        let output_folder = output_folder.to_owned();
        task::spawn(async move {
            let result = session
                .add_torrent(
                    AddTorrent::from_url(uri),
                    Some(AddTorrentOptions {
                        list_only: true,
                        output_folder: Some(output_folder.clone()),
                        initial_peers: (!peers.is_empty()).then(|| peers.clone()),
                        ..AddTorrentOptions::default()
                    }),
                )
                .await;
            let metadata = {
                let mut pending = pending.lock().unwrap();
                let Some(entry) = pending.get_mut(&id) else {
                    return;
                };
                // Abort cannot stop a running poll, and a retry may already own this entry.
                if !matches!(entry.state, PendingState::Fetching)
                    || entry
                        .task
                        .as_ref()
                        .is_none_or(|handle| handle.id() != task::id())
                {
                    return;
                }
                match result {
                    Ok(AddTorrentResponse::ListOnly(metadata)) => {
                        entry.state = PendingState::Adding;
                        metadata
                    }
                    Ok(_) => unreachable!("`list_only` returns metadata without registration"),
                    Err(error) => {
                        entry.state = PendingState::Failed(format!("{error:#}"));
                        entry.task = None;
                        return;
                    }
                }
            };
            let mut seen = HashSet::with_capacity(metadata.seen_peers.len() + peers.len());
            let initial_peers = metadata
                .seen_peers
                .into_iter()
                .chain(peers)
                .filter(|&peer| seen.insert(peer))
                .collect();
            let result = session
                .add_torrent(
                    AddTorrent::from_bytes(metadata.torrent_bytes),
                    Some(AddTorrentOptions {
                        // Resolved magnet metadata has no announce list.
                        trackers,
                        ..add_options(&output_folder, false, Some(initial_peers))
                    }),
                )
                .await;
            let mut pending = pending.lock().unwrap();
            match result {
                Ok(AddTorrentResponse::Added(..) | AddTorrentResponse::AlreadyManaged(..)) => {
                    pending.remove(&id);
                }
                Ok(AddTorrentResponse::ListOnly(_)) => unreachable!("`list_only` is not set"),
                Err(error) => {
                    if let Some(entry) = pending.get_mut(&id) {
                        entry.state = PendingState::Failed(format!("{error:#}"));
                        entry.task = None;
                    }
                }
            }
        })
    }
}

impl fmt::Debug for RqbitEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RqbitEngine").finish_non_exhaustive()
    }
}

/// librqbit options for `settings`; every file the session writes lives under `paths`.
fn session_options(paths: &Paths, settings: &Settings) -> SessionOptions {
    // librqbit's defaults would put both files in rqbit's own folders, outside `paths`.
    let dht = DhtSessionConfig {
        persistence: Some(DhtPersistenceConfig {
            config_filename: Some(paths.state_dir().join(DHT_FILE_NAME)),
            ..DhtPersistenceConfig::default()
        }),
        ..DhtSessionConfig::default()
    };
    SessionOptions {
        fastresume: true,
        persistence: Some(SessionPersistenceConfig::Json {
            folder: Some(paths.data_dir().join(SESSION_DIR_NAME)),
        }),
        listen: Some(ListenerOptions {
            listen_addr: (Ipv6Addr::UNSPECIFIED, settings.connection.listen_port.get()).into(),
            ..ListenerOptions::default()
        }),
        dht: settings.bittorrent.dht.then_some(dht),
        disable_local_service_discovery: !settings.bittorrent.lsd,
        ..SessionOptions::default()
    }
}

fn torrent_id(torrent: &ManagedTorrent) -> TorrentId {
    TorrentId::from_info_hash(torrent.info_hash().0)
}

fn status(torrent: &ManagedTorrent) -> TorrentStatus {
    let stats = torrent.stats();
    TorrentStatus {
        id: torrent_id(torrent),
        name: torrent.name(),
        size: stats.total_bytes,
        done: stats.progress_bytes,
        download_rate: stats
            .live
            .as_ref()
            .map_or(0, |live| live.download_speed.as_bytes()),
        upload_rate: stats
            .live
            .as_ref()
            .map_or(0, |live| live.upload_speed.as_bytes()),
        session_uploaded: stats.uploaded_bytes,
        state: torrent_state(stats),
    }
}

fn torrent_state(stats: TorrentStats) -> TorrentState {
    match stats.state {
        TorrentStatsState::Initializing { .. } => TorrentState::Checking,
        TorrentStatsState::Paused => TorrentState::Paused,
        TorrentStatsState::Live => TorrentState::Running,
        TorrentStatsState::Error => TorrentState::Failed(stats.error.unwrap_or_default()),
    }
}

fn backend(error: impl Into<BoxError>) -> EngineError {
    EngineError::Backend(error.into())
}

async fn wait_for_task(task: JoinHandle<()>) {
    if let Err(error) = task.await
        && error.is_panic()
    {
        std::panic::resume_unwind(error.into_panic());
    }
}

fn add_options(
    output_folder: &str,
    paused: bool,
    initial_peers: Option<Vec<SocketAddr>>,
) -> AddTorrentOptions {
    AddTorrentOptions {
        paused,
        output_folder: Some(output_folder.to_owned()),
        // Reuse verified files as librqbit does on restore (session_persistence/mod.rs:61).
        overwrite: true,
        initial_peers,
        ..AddTorrentOptions::default()
    }
}

// librqbit-core's magnet.rs requires a case-sensitive `urn:btih:` prefix and uppercase
// base32, and rejects other `xt` kinds except `urn:btmh:1220`. Re-encode our parsed link
// with a hex hash, keeping trackers in the URI because librqbit's session.rs `add_torrent`
// ignores per-add trackers for magnets.
fn canonical_uri(magnet: &Magnet) -> String {
    let mut uri = Url::parse("magnet:?").expect("the literal magnet URI is valid");
    {
        let mut pairs = uri.query_pairs_mut();
        pairs.append_pair("xt", &format!("urn:btih:{}", magnet.id()));
        if let Some(name) = magnet.name() {
            pairs.append_pair("dn", name);
        }
        for tracker in magnet.trackers() {
            pairs.append_pair("tr", tracker.as_str());
        }
    }
    uri.into()
}

impl Engine for RqbitEngine {
    fn torrent_id(&self, source: &AddSource) -> Result<TorrentId, EngineError> {
        match source {
            AddSource::TorrentFile(bytes) => {
                let torrent = librqbit::torrent_from_bytes(bytes).map_err(backend)?;
                Ok(TorrentId::from_info_hash(torrent.info_hash.0))
            }
            AddSource::Magnet(magnet) => Ok(magnet.id()),
        }
    }

    async fn add(&self, source: AddSource, options: AddOptions) -> Result<TorrentId, EngineError> {
        let output_folder = options.save_path.to_str().ok_or_else(|| {
            backend(format!(
                "librqbit needs a UTF-8 save path: {}",
                options.save_path.display()
            ))
        })?;
        let bytes = match source {
            AddSource::TorrentFile(bytes) => bytes,
            AddSource::Magnet(magnet) => {
                let id = magnet.id();
                let mut pending = self.pending.lock().unwrap();
                if pending.contains_key(&id) || self.torrent(id).is_ok() {
                    return Err(EngineError::AlreadyAdded(id));
                }
                let mut entry = Pending {
                    magnet,
                    output_folder: output_folder.to_owned(),
                    // Like qBittorrent, don't contact peers until a paused magnet is resumed.
                    state: PendingState::Paused,
                    task: None,
                };
                if !options.start_paused {
                    entry.task = Some(self.spawn_fetch(&entry.magnet, &entry.output_folder));
                    entry.state = PendingState::Fetching;
                }
                pending.insert(id, entry);
                return Ok(id);
            }
        };
        let response = self
            .session
            .add_torrent(
                AddTorrent::from_bytes(bytes),
                Some(add_options(output_folder, options.start_paused, None)),
            )
            .await
            .map_err(backend)?;
        match response {
            AddTorrentResponse::Added(_, torrent) => Ok(torrent_id(&torrent)),
            AddTorrentResponse::AlreadyManaged(_, torrent) => {
                Err(EngineError::AlreadyAdded(torrent_id(&torrent)))
            }
            AddTorrentResponse::ListOnly(_) => unreachable!("`list_only` is never set"),
        }
    }

    async fn pause(&self, id: TorrentId) -> Result<(), EngineError> {
        let adding = {
            let mut pending = self.pending.lock().unwrap();
            match pending.get_mut(&id) {
                Some(entry) => match &entry.state {
                    PendingState::Failed(error) => return Err(backend(error.clone())),
                    PendingState::Paused => return Ok(()),
                    PendingState::Adding => entry.task.take(),
                    PendingState::Fetching => {
                        entry.abort_fetch();
                        entry.state = PendingState::Paused;
                        return Ok(());
                    }
                },
                None => None,
            }
        };
        if let Some(task) = adding {
            wait_for_task(task).await;
        }
        let torrent = self.torrent(id)?;
        // librqbit rejects pausing twice. `is_paused` is the requested state, so it also
        // covers a check that will pause when it finishes.
        if torrent.is_paused() {
            return Ok(());
        }
        self.session.pause(&torrent).await.map_err(backend)
    }

    async fn resume(&self, id: TorrentId) -> Result<(), EngineError> {
        {
            let mut pending = self.pending.lock().unwrap();
            if let Some(entry) = pending.get_mut(&id) {
                match entry.state {
                    PendingState::Paused | PendingState::Failed(_) => {
                        entry.task = Some(self.spawn_fetch(&entry.magnet, &entry.output_folder));
                        entry.state = PendingState::Fetching;
                    }
                    PendingState::Fetching | PendingState::Adding => {}
                }
                return Ok(());
            }
        }
        let torrent = self.torrent(id)?;
        // librqbit rejects resuming a live torrent.
        if matches!(torrent.stats().state, TorrentStatsState::Live) {
            return Ok(());
        }
        self.session.unpause(&torrent).await.map_err(backend)
    }

    async fn remove(&self, id: TorrentId, mode: RemoveMode) -> Result<(), EngineError> {
        let adding = {
            let mut pending = self.pending.lock().unwrap();
            match pending.get_mut(&id) {
                Some(entry) => match entry.state {
                    PendingState::Adding => entry.task.take(),
                    PendingState::Fetching | PendingState::Paused | PendingState::Failed(_) => {
                        if matches!(entry.state, PendingState::Fetching) {
                            entry.abort_fetch();
                        }
                        pending.remove(&id);
                        return Ok(());
                    }
                },
                None => None,
            }
        };
        if let Some(task) = adding {
            wait_for_task(task).await;
        }
        // librqbit reports an unknown torrent only as an untyped error, so look it up first.
        let torrent = self.torrent(id)?;
        self.session
            .delete(torrent.id().into(), mode == RemoveMode::DeleteFiles)
            .await
            .map_err(backend)
    }

    fn snapshot(&self) -> Vec<TorrentStatus> {
        let pending = self.pending.lock().unwrap();
        self.session.with_torrents(|torrents| {
            let mut unmatched: HashMap<_, _> = pending.iter().collect();
            let mut statuses: Vec<_> = torrents
                .map(|(_, torrent)| {
                    let status = status(torrent);
                    unmatched.remove(&status.id);
                    status
                })
                .collect();
            statuses.extend(unmatched.into_iter().map(|(&id, entry)| TorrentStatus {
                id,
                name: entry.magnet.name().map(Into::into),
                size: 0,
                done: 0,
                download_rate: 0,
                upload_rate: 0,
                session_uploaded: 0,
                state: match &entry.state {
                    PendingState::Fetching | PendingState::Adding => TorrentState::FetchingMetadata,
                    PendingState::Paused => TorrentState::Paused,
                    PendingState::Failed(error) => TorrentState::Failed(error.clone()),
                },
            }));
            statuses
        })
    }
}

/// Why [`download`] failed.
#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    /// The session rejected the torrent: unreadable source, bad metadata or storage.
    #[error("adding the torrent failed")]
    Add(#[source] BoxError),
    /// `list_only` was set in the options, so nothing was added.
    #[error("the torrent was listed, not added")]
    ListOnly,
    /// The torrent was added but entered the error state.
    #[error("downloading the torrent failed")]
    Transfer(#[source] BoxError),
}

/// Adds `torrent` to `session` and waits until every selected file is on disk.
///
/// A torrent the session already manages is waited on, not added twice. A torrent
/// added paused is waited on until it is resumed.
///
/// # Errors
///
/// [`DownloadError`] if the torrent cannot be added or fails while downloading.
pub async fn download(
    session: &Arc<Session>,
    torrent: AddTorrent<'_>,
    options: AddTorrentOptions,
) -> Result<(), DownloadError> {
    let handle = session
        .add_torrent(torrent, Some(options))
        .await
        .map_err(|e| DownloadError::Add(e.into()))?
        .into_handle()
        .ok_or(DownloadError::ListOnly)?;
    handle
        .wait_until_completed()
        .await
        .map_err(|e| DownloadError::Transfer(e.into()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn canonical_magnet_is_accepted_by_librqbit() {
        let uri = concat!(
            "MAGNET:?xt=URN:BTIH:aerukz4jvpg66ajdivtytk6n54asgrlh&xt=urn:other:ignored",
            "&dn=My+File&tr=http%3A%2F%2Ft.example%2Fannounce&x.pe=127.0.0.1:1",
        );
        let magnet: Magnet = uri.parse().unwrap();

        assert!(librqbit::Magnet::parse(uri).is_err());
        let parsed = librqbit::Magnet::parse(&canonical_uri(&magnet)).unwrap();
        assert_eq!(parsed.as_id20(), Some(Id20::new(magnet.id().info_hash())));
        assert_eq!(parsed.name.as_deref(), Some("My File"));
        assert_eq!(parsed.trackers, ["http://t.example/announce"]);
    }

    fn settings(paths: &Paths, dht: bool) -> Settings {
        let mut settings = Settings::first_run(paths);
        settings.bittorrent.dht = dht;
        settings
    }

    #[test]
    fn session_files_stay_under_the_paths() {
        let paths = Paths::portable(Path::new("/portable/torrentide"));

        let options = session_options(&paths, &settings(&paths, true));

        let Some(SessionPersistenceConfig::Json {
            folder: Some(folder),
        }) = options.persistence
        else {
            panic!("session persistence is not a JSON folder");
        };
        assert_eq!(folder, paths.data_dir().join(SESSION_DIR_NAME));
        let dht_file = options
            .dht
            .and_then(|dht| dht.persistence)
            .and_then(|persistence| persistence.config_filename);
        assert_eq!(dht_file, Some(paths.state_dir().join(DHT_FILE_NAME)));
    }

    #[test]
    fn dht_follows_the_setting() {
        let paths = Paths::portable(Path::new("/portable/torrentide"));

        assert!(
            session_options(&paths, &settings(&paths, false))
                .dht
                .is_none()
        );
        assert!(
            session_options(&paths, &settings(&paths, true))
                .dht
                .is_some()
        );
    }
}
