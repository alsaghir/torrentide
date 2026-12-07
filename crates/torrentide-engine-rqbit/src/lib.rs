//! BitTorrent engine for Torrentide, backed by librqbit.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt, fs, io,
    net::{Ipv6Addr, SocketAddr},
    num::NonZeroU32,
    ops::Range,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, AnnounceResult, DhtSessionConfig,
    ListenerOptions, ManagedTorrent, PieceState as RqbitPieceState, Session, SessionOptions,
    SessionPersistenceConfig, TorrentStats, TorrentStatsState, TrackerStatus,
    dht::{DhtPersistenceConfig, Id20},
    limits::{Limits, LimitsConfig},
};
use tokio::task::{self, JoinHandle};
use torrentide_core::{
    AddOptions, AddSource, BoxError, Engine, EngineError, Magnet, Paths, Peer, PeerAddr,
    PieceState, RemoveMode, Settings, Speed, StartMode, TorrentFile, TorrentId, TorrentInfo,
    TorrentState, TorrentStatus, Tracker, TrackerState, Transport,
};
use url::Url;

/// The librqbit session's torrent list and fastresume data, under [`Paths::data_dir`].
const SESSION_DIR_NAME: &str = "engine";
/// The DHT routing table, under [`Paths::state_dir`]: losing it only slows the next bootstrap.
const DHT_FILE_NAME: &str = "dht.json";

/// [`Engine`] backed by a librqbit [`Session`].
pub struct RqbitEngine {
    session: Option<Arc<Session>>,
    startup: Option<(Paths, Settings)>,
    pending: Arc<Mutex<HashMap<TorrentId, Pending>>>,
}

/// Maximum segments in a per-file piece progress bar.
const MAX_PIECE_BUCKETS: usize = 32;

struct Pending {
    magnet: Magnet,
    output_folder: String,
    create_subfolder: bool,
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
        let session = start_session(paths, settings, rate_limits(&settings.speed))
            .await
            .map_err(EngineError::Backend)?;
        Ok(Self {
            startup: Some((paths.clone(), settings.clone())),
            ..Self::new(session)
        })
    }

    /// Stops the session and background tasks.
    ///
    /// # Panics
    ///
    /// If a metadata task panicked while holding the pending map or during shutdown.
    pub async fn stop(mut self) {
        self.stop_session().await;
    }

    async fn stop_session(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        let tasks = {
            let mut pending = self.pending.lock().unwrap();
            let mut tasks = Vec::new();
            for entry in pending.values_mut() {
                if let Some(task) = entry.task.take() {
                    if matches!(entry.state, PendingState::Fetching) {
                        task.abort();
                    }
                    tasks.push(task);
                }
            }
            tasks
        };
        for task in tasks {
            wait_for_task(task).await;
        }
        self.pending.lock().unwrap().clear();
        session.stop().await;
    }

    /// Wraps an existing session without any pending magnets or restart configuration.
    #[must_use]
    pub fn new(session: Arc<Session>) -> Self {
        Self {
            session: Some(session),
            startup: None,
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn session(&self) -> Result<&Arc<Session>, EngineError> {
        self.session.as_ref().ok_or(EngineError::Stopped)
    }

    fn torrent(session: &Session, id: TorrentId) -> Result<Arc<ManagedTorrent>, EngineError> {
        session
            .get(Id20::new(id.info_hash()).into())
            .ok_or(EngineError::UnknownTorrent(id))
    }

    /// The torrent, or `None` while it is a magnet whose metadata is not added yet.
    fn resolved(&self, id: TorrentId) -> Result<Option<Arc<ManagedTorrent>>, EngineError> {
        let session = self.session()?;
        if self.pending.lock().unwrap().contains_key(&id) {
            return Ok(None);
        }
        Self::torrent(session, id).map(Some)
    }

    fn with_metadata(&self, id: TorrentId) -> Result<Arc<ManagedTorrent>, EngineError> {
        self.resolved(id)?.ok_or(EngineError::MetadataPending(id))
    }

    fn spawn_fetch(
        &self,
        session: &Arc<Session>,
        magnet: &Magnet,
        output_folder: &str,
        create_subfolder: bool,
    ) -> JoinHandle<()> {
        let session = Arc::clone(session);
        let pending = Arc::clone(&self.pending);
        let id = magnet.id();
        let uri = canonical_uri(magnet);
        let peers = magnet.peers().to_vec();
        let trackers = (!magnet.trackers().is_empty())
            .then(|| magnet.trackers().iter().map(ToString::to_string).collect());
        let output_folder = output_folder.to_owned();
        let magnet_name = magnet.name().map(str::to_owned);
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
            let resolved_folder = subfolder_for_info(
                Path::new(&output_folder),
                create_subfolder,
                &metadata.info,
                magnet_name.as_deref(),
            );
            let final_folder = resolved_folder
                .to_str()
                .map_or(output_folder.as_str(), |s| s);
            let result = session
                .add_torrent(
                    AddTorrent::from_bytes(metadata.torrent_bytes),
                    Some(AddTorrentOptions {
                        // Resolved magnet metadata has no announce list.
                        trackers,
                        ..add_options(final_folder, StartMode::Running, Some(initial_peers))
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

async fn start_session(
    paths: &Paths,
    settings: &Settings,
    ratelimits: LimitsConfig,
) -> Result<Arc<Session>, BoxError> {
    let mut options = session_options(paths, settings);
    options.ratelimits = ratelimits;
    // A failed constructor can already have spawned tasks holding the session alive.
    let guard = options
        .cancellation_token
        .get_or_insert_default()
        .clone()
        .drop_guard();
    let session = Session::new_with_opts(settings.downloads.dir.clone(), options).await?;
    guard.disarm();
    Ok(session)
}

fn rate_limits(speed: &Speed) -> LimitsConfig {
    fn bytes_per_second(limit: NonZeroU32) -> NonZeroU32 {
        // Keep larger values finite when librqbit cannot represent them exactly.
        limit.saturating_mul(NonZeroU32::new(1024).expect("a kibibyte is nonzero"))
    }
    LimitsConfig {
        download_bps: speed.download_limit.map(bytes_per_second),
        upload_bps: speed.upload_limit.map(bytes_per_second),
    }
}

fn set_limits(rates: &Limits, speed: &Speed) {
    let limits = rate_limits(speed);
    if rates.get_download_bps() != limits.download_bps {
        rates.set_download_bps(limits.download_bps);
    }
    if rates.get_upload_bps() != limits.upload_bps {
        rates.set_upload_bps(limits.upload_bps);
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
            enable_upnp_port_forwarding: settings.connection.port_forwarding,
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
    let (download_rate, upload_rate, connected_seeds, connected_peers) =
        stats.live.as_ref().map_or((0, 0, 0, 0), |live| {
            (
                live.download_speed.as_bytes(),
                live.upload_speed.as_bytes(),
                live.snapshot.peer_stats.live_seeders,
                live.snapshot.peer_stats.live,
            )
        });
    TorrentStatus {
        id: torrent_id(torrent),
        name: torrent.name(),
        size: stats.total_bytes,
        done: stats.progress_bytes,
        download_rate,
        upload_rate,
        session_uploaded: stats.uploaded_bytes,
        session_downloaded: torrent.live().map_or(0, |live| live.get_downloaded_bytes()),
        connected_seeds,
        connected_peers,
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

fn is_private(torrent: &ManagedTorrent) -> Result<bool, EngineError> {
    torrent
        .with_metadata(|metadata| metadata.info.info().private)
        .map_err(backend)
}

fn transport(kind: Option<impl fmt::Display>) -> Result<Option<Transport>, EngineError> {
    // librqbit does not export its connection kind, only its display name.
    match kind.map(|kind| kind.to_string()).as_deref() {
        None => Ok(None),
        Some("tcp") => Ok(Some(Transport::Tcp)),
        Some("uTP") => Ok(Some(Transport::Utp)),
        Some("socks") => Ok(Some(Transport::Socks)),
        Some(other) => Err(backend(format!("unknown connection kind {other}"))),
    }
}

fn tracker_state(status: Option<&TrackerStatus>, live: bool) -> TrackerState {
    match status {
        None if live => TrackerState::Updating,
        None => TrackerState::NotContacted,
        // The announcer stops when the torrent is not live, so a prior outcome is stale.
        Some(_) if !live => TrackerState::Stopped,
        // A due announce is in flight, so its previous outcome is stale.
        Some(status) if status.next_announce <= SystemTime::now() => TrackerState::Updating,
        Some(status) => match &status.last_result {
            AnnounceResult::Ok(announced) => TrackerState::Working {
                seeders: announced.seeders,
                leechers: announced.leechers,
                peers: announced.peers,
                warning: announced.warning.clone(),
            },
            AnnounceResult::Rejected(reason) => TrackerState::Rejected(reason.clone()),
            AnnounceResult::Failed(error) => TrackerState::Failed(error.clone()),
        },
    }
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
    start_mode: StartMode,
    initial_peers: Option<Vec<SocketAddr>>,
) -> AddTorrentOptions {
    AddTorrentOptions {
        paused: start_mode == StartMode::Paused,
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
    fn set_rate_limits(&self, limits: &Speed) -> Result<(), EngineError> {
        set_limits(&self.session()?.ratelimits, limits);
        Ok(())
    }

    fn needs_restart(&self, settings: &Settings) -> bool {
        self.startup.as_ref().is_some_and(|(_, running)| {
            settings.connection != running.connection || settings.bittorrent != running.bittorrent
        })
    }

    async fn reconfigure(&mut self, settings: &Settings) -> Result<(), EngineError> {
        let limits = self.session()?.ratelimits.get_config();
        if self.startup.is_none() {
            return Err(backend("a session created externally cannot be restarted"));
        }
        self.stop_session().await;
        let Some((paths, previous)) = &mut self.startup else {
            return Err(EngineError::Stopped);
        };
        match start_session(paths, settings, limits).await {
            Ok(session) => {
                self.session = Some(session);
                *previous = settings.clone();
                Ok(())
            }
            Err(source) => match start_session(paths, previous, limits).await {
                Ok(session) => {
                    self.session = Some(session);
                    Err(EngineError::Backend(source))
                }
                Err(rollback) => Err(EngineError::RestartFailed { source, rollback }),
            },
        }
    }

    fn torrent_id(&self, source: &AddSource) -> Result<TorrentId, EngineError> {
        self.session()?;
        match source {
            AddSource::TorrentFile(bytes) => {
                let torrent = librqbit::torrent_from_bytes(bytes).map_err(backend)?;
                Ok(TorrentId::from_info_hash(torrent.info_hash.0))
            }
            AddSource::Magnet(magnet) => Ok(magnet.id()),
        }
    }

    async fn add(&self, source: AddSource, options: AddOptions) -> Result<TorrentId, EngineError> {
        let session = self.session()?;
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
                if pending.contains_key(&id) || Self::torrent(session, id).is_ok() {
                    return Err(EngineError::AlreadyAdded(id));
                }
                let mut entry = Pending {
                    magnet,
                    output_folder: output_folder.to_owned(),
                    create_subfolder: options.create_subfolder,
                    // Like qBittorrent, don't contact peers until a paused magnet is resumed.
                    state: PendingState::Paused,
                    task: None,
                };
                if options.start_mode == StartMode::Running {
                    entry.task = Some(self.spawn_fetch(
                        session,
                        &entry.magnet,
                        &entry.output_folder,
                        entry.create_subfolder,
                    ));
                    entry.state = PendingState::Fetching;
                }
                pending.insert(id, entry);
                return Ok(id);
            }
        };
        let target_folder = if options.create_subfolder {
            let parsed = librqbit::torrent_from_bytes(&bytes).map_err(backend)?;
            let info = parsed.info.data.validate().map_err(backend)?;
            subfolder_for_info(&options.save_path, true, &info, None)
        } else {
            options.save_path.clone()
        };
        let target_str = utf8_folder(&target_folder)?;
        let response = session
            .add_torrent(
                AddTorrent::from_bytes(bytes),
                Some(add_options(&target_str, options.start_mode, None)),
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
        let session = self.session()?;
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
        let torrent = Self::torrent(session, id)?;
        // librqbit rejects pausing twice. `is_paused` is the requested state, so it also
        // covers a check that will pause when it finishes.
        if torrent.is_paused() {
            return Ok(());
        }
        session.pause(&torrent).await.map_err(backend)
    }

    async fn resume(&self, id: TorrentId) -> Result<(), EngineError> {
        let session = self.session()?;
        {
            let mut pending = self.pending.lock().unwrap();
            if let Some(entry) = pending.get_mut(&id) {
                match entry.state {
                    PendingState::Paused | PendingState::Failed(_) => {
                        entry.task = Some(self.spawn_fetch(
                            session,
                            &entry.magnet,
                            &entry.output_folder,
                            entry.create_subfolder,
                        ));
                        entry.state = PendingState::Fetching;
                    }
                    PendingState::Fetching | PendingState::Adding => {}
                }
                return Ok(());
            }
        }
        let torrent = Self::torrent(session, id)?;
        // librqbit rejects resuming a live torrent.
        if matches!(torrent.stats().state, TorrentStatsState::Live) {
            return Ok(());
        }
        session.unpause(&torrent).await.map_err(backend)
    }

    async fn remove(&self, id: TorrentId, mode: RemoveMode) -> Result<(), EngineError> {
        let session = self.session()?;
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
        let torrent = Self::torrent(session, id)?;
        session
            .delete(torrent.id().into(), mode == RemoveMode::DeleteFiles)
            .await
            .map_err(backend)
    }

    fn snapshot(&self) -> Vec<TorrentStatus> {
        let Some(session) = &self.session else {
            return Vec::new();
        };
        let pending = self.pending.lock().unwrap();
        session.with_torrents(|torrents| {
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
                session_downloaded: 0,
                connected_seeds: 0,
                connected_peers: 0,
                state: match &entry.state {
                    PendingState::Fetching | PendingState::Adding => TorrentState::FetchingMetadata,
                    PendingState::Paused => TorrentState::Paused,
                    PendingState::Failed(error) => TorrentState::Failed(error.clone()),
                },
            }));
            statuses
        })
    }

    fn set_torrent_limits(&self, id: TorrentId, limits: &Speed) -> Result<(), EngineError> {
        set_limits(&self.with_metadata(id)?.shared().ratelimits, limits);
        Ok(())
    }

    async fn set_torrent_dht(&self, id: TorrentId, enabled: bool) -> Result<(), EngineError> {
        let session = self.session()?;
        let torrent = self.with_metadata(id)?;
        if torrent.shared().is_dht_enabled() == enabled {
            return Ok(());
        }
        torrent.shared().set_dht_enabled(enabled);
        // Peer discovery is built when a torrent starts, so only a running torrent that can
        // use the session's DHT must restart.
        if torrent.live().is_none() || session.get_dht().is_none() || is_private(&torrent)? {
            return Ok(());
        }
        session.pause(&torrent).await.map_err(backend)?;
        session.unpause(&torrent).await.map_err(backend)
    }

    fn is_private(&self, id: TorrentId) -> Result<bool, EngineError> {
        self.resolved(id)?
            .map_or(Ok(false), |torrent| is_private(&torrent))
    }

    fn files(&self, id: TorrentId) -> Result<Vec<TorrentFile>, EngineError> {
        let Some(torrent) = self.resolved(id)? else {
            return Ok(Vec::new());
        };
        let progress = torrent.stats().file_progress;
        let wanted = torrent.only_files();
        let first = torrent.preferred_files();
        let pieces = torrent.piece_states();
        torrent
            .with_metadata(|metadata| {
                metadata
                    .file_infos
                    .iter()
                    .enumerate()
                    .filter(|(_, file)| !file.attrs.padding)
                    .map(|(index, file)| TorrentFile {
                        index,
                        path: file.relative_filename.clone(),
                        size: file.len,
                        done: progress.get(index).copied().unwrap_or(0),
                        wanted: wanted.as_ref().is_none_or(|wanted| wanted.contains(&index)),
                        download_first: first.contains(&index),
                        priority: 0,
                        piece_map: downsample_pieces(
                            pieces.as_deref(),
                            file.piece_range.clone(),
                            MAX_PIECE_BUCKETS,
                        ),
                    })
                    .collect()
            })
            .map_err(backend)
    }

    async fn set_wanted_files(
        &self,
        id: TorrentId,
        wanted: &HashSet<usize>,
    ) -> Result<(), EngineError> {
        let session = self.session()?;
        let torrent = self.with_metadata(id)?;
        session
            .update_only_files(&torrent, wanted)
            .await
            .map_err(backend)
    }

    fn set_download_first(
        &self,
        id: TorrentId,
        files: &BTreeSet<usize>,
    ) -> Result<(), EngineError> {
        let files: Vec<_> = files.iter().copied().collect();
        self.set_file_order(id, &files)
    }

    fn set_file_order(&self, id: TorrentId, ordered: &[usize]) -> Result<(), EngineError> {
        self.with_metadata(id)?
            .set_preferred_files(ordered)
            .map_err(backend)
    }

    fn peers(&self, id: TorrentId) -> Result<Vec<Peer>, EngineError> {
        let Some(live) = self.resolved(id)?.and_then(|torrent| torrent.live()) else {
            return Ok(Vec::new());
        };
        #[expect(
            clippy::default_trait_access,
            reason = "librqbit does not export the filter type; its default lists live peers"
        )]
        let snapshot = live.per_peer_stats_snapshot(Default::default());
        snapshot
            .peers
            .into_iter()
            .map(|(address, stats)| {
                Ok(Peer {
                    address: address.parse().map_err(backend)?,
                    client: stats.client_name,
                    transport: transport(stats.conn_kind)?,
                    downloaded: stats.counters.fetched_bytes,
                    uploaded: stats.counters.uploaded_bytes,
                })
            })
            .collect()
    }

    fn add_peers(&self, id: TorrentId, peers: &[PeerAddr]) -> Result<usize, EngineError> {
        let not_running = || EngineError::TorrentNotRunning(id);
        let torrent = self.resolved(id)?.ok_or_else(not_running)?;
        if torrent.live().is_none() {
            return Err(not_running());
        }
        if is_private(&torrent)? {
            return Err(EngineError::PrivateTorrent(id));
        }
        torrent
            .add_peers(peers.iter().copied().map(SocketAddr::from))
            .map_err(|error| match error {
                librqbit::Error::TorrentIsNotLive => not_running(),
                error => backend(error),
            })
    }

    fn trackers(&self, id: TorrentId) -> Result<Vec<Tracker>, EngineError> {
        let Some(torrent) = self.resolved(id)? else {
            return Ok(Vec::new());
        };
        let live = torrent.live().is_some();
        let mut statuses = torrent.shared().tracker_statuses();
        let mut trackers: Vec<_> = torrent
            .shared()
            .trackers()
            .into_iter()
            .map(|url| {
                let status = statuses.remove(&url);
                Tracker {
                    state: tracker_state(status.as_ref(), live),
                    next_announce: status.filter(|_| live).map(|status| status.next_announce),
                    url,
                }
            })
            .collect();
        trackers.sort_unstable_by(|a, b| a.url.cmp(&b.url));
        Ok(trackers)
    }

    async fn set_trackers(&self, id: TorrentId, trackers: &[Url]) -> Result<(), EngineError> {
        let session = self.session()?;
        let torrent = self.with_metadata(id)?;
        session
            .update_trackers(&torrent, trackers.iter().cloned().collect())
            .await
            .map_err(backend)
    }

    fn checking_paused(&self, id: TorrentId) -> bool {
        self.session()
            .and_then(|session| Self::torrent(session, id))
            .is_ok_and(|torrent| torrent.is_paused())
    }

    fn info(&self, id: TorrentId) -> Result<TorrentInfo, EngineError> {
        let session = self.session()?;
        if let Some(entry) = self.pending.lock().unwrap().get(&id) {
            return Ok(TorrentInfo {
                save_path: Some(PathBuf::from(&entry.output_folder)),
                ..TorrentInfo::default()
            });
        }
        let torrent = Self::torrent(session, id)?;
        let save_path = Some(torrent.output_folder().to_path_buf());
        let (piece_length, piece_count, comment) = torrent
            .with_metadata(|metadata| {
                let lengths = metadata.info.lengths();
                let comment = (!metadata.torrent_bytes.is_empty())
                    .then(|| {
                        librqbit::torrent_from_bytes(&metadata.torrent_bytes)
                            .ok()
                            .and_then(|parsed| parsed.comment)
                            .and_then(|bytes| {
                                std::str::from_utf8(bytes.as_ref()).ok().map(str::to_owned)
                            })
                    })
                    .flatten();
                (
                    Some(lengths.default_piece_length()),
                    Some(lengths.total_pieces()),
                    comment,
                )
            })
            .unwrap_or((None, None, None));
        Ok(TorrentInfo {
            save_path,
            piece_length,
            piece_count,
            comment,
        })
    }

    fn reannounce(&self, id: TorrentId, tracker: Option<&Url>) -> Result<(), EngineError> {
        let torrent = self.with_metadata(id)?;
        torrent.shared().reannounce(tracker.cloned());
        Ok(())
    }

    async fn recheck(&self, id: TorrentId) -> Result<(), EngineError> {
        let session = self.session()?;
        let torrent = self.with_metadata(id)?;
        let saved = SavedTorrent::capture(&torrent)?;
        let output_folder = utf8_folder(&saved.output_folder)?;
        session
            .delete(torrent.id().into(), false)
            .await
            .map_err(backend)?;
        saved.restore(session, output_folder).await
    }

    async fn move_data(&self, id: TorrentId, destination: &Path) -> Result<(), EngineError> {
        let session = self.session()?;
        let torrent = self.with_metadata(id)?;
        let saved = SavedTorrent::capture(&torrent)?;
        if same_directory(&saved.output_folder, destination) {
            return Ok(());
        }
        let dest_str = utf8_folder(destination)?;
        let source_str = utf8_folder(&saved.output_folder)?;
        session
            .delete(torrent.id().into(), false)
            .await
            .map_err(backend)?;
        let source = saved.output_folder.clone();
        let dest = destination.to_path_buf();
        let paths = saved.relative_paths.clone();
        let moved = task::spawn_blocking(move || move_torrent_files(&source, &dest, &paths))
            .await
            .map_err(backend)?;
        if let Err(error) = moved {
            // Best-effort restore at the original folder so the torrent is not lost on I/O failure.
            let _ = saved.restore(session, source_str).await;
            return Err(backend(error));
        }
        saved.restore(session, dest_str).await
    }
}

struct SavedTorrent {
    torrent_bytes: Vec<u8>,
    output_folder: PathBuf,
    relative_paths: Vec<PathBuf>,
    only_files: Option<Vec<usize>>,
    trackers: Vec<String>,
    was_paused: bool,
    dht_enabled: bool,
}

impl SavedTorrent {
    fn capture(torrent: &ManagedTorrent) -> Result<Self, EngineError> {
        let (torrent_bytes, relative_paths) = torrent
            .with_metadata(|metadata| {
                let paths = metadata
                    .file_infos
                    .iter()
                    .map(|file| file.relative_filename.clone())
                    .collect();
                (metadata.torrent_bytes.to_vec(), paths)
            })
            .map_err(backend)?;
        Ok(Self {
            torrent_bytes,
            output_folder: torrent.output_folder().to_path_buf(),
            relative_paths,
            only_files: torrent.only_files(),
            trackers: torrent
                .shared()
                .trackers()
                .into_iter()
                .map(Into::into)
                .collect(),
            was_paused: torrent.is_paused(),
            dht_enabled: torrent.shared().is_dht_enabled(),
        })
    }

    async fn restore(
        self,
        session: &Arc<Session>,
        output_folder: String,
    ) -> Result<(), EngineError> {
        let options = AddTorrentOptions {
            paused: self.was_paused,
            output_folder: Some(output_folder),
            overwrite: true,
            only_files: self.only_files,
            trackers: Some(self.trackers),
            disable_dht: !self.dht_enabled,
            ..AddTorrentOptions::default()
        };
        session
            .add_torrent(AddTorrent::from_bytes(self.torrent_bytes), Some(options))
            .await
            .map_err(backend)?;
        Ok(())
    }
}

fn utf8_folder(path: &Path) -> Result<String, EngineError> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        backend(format!(
            "librqbit needs a UTF-8 save path: {}",
            path.display()
        ))
    })
}

fn same_directory(first: &Path, second: &Path) -> bool {
    if first == second {
        return true;
    }
    matches!(
        (fs::canonicalize(first), fs::canonicalize(second)),
        (Ok(a), Ok(b)) if a == b
    )
}

fn subfolder_for_info<B: AsRef<[u8]>>(
    base: &Path,
    create_subfolder: bool,
    info: &librqbit::ValidatedTorrentMetaV1Info<B>,
    fallback_name: Option<&str>,
) -> PathBuf {
    if !create_subfolder || info.iter_file_details().take(2).count() < 2 {
        return base.to_path_buf();
    }
    let name = info
        .name()
        .map(std::borrow::Cow::into_owned)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            fallback_name
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        });
    let Some(name) = name else {
        return base.to_path_buf();
    };
    let candidate = Path::new(&name);
    let valid = !candidate.as_os_str().is_empty()
        && candidate
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
    if valid {
        base.join(candidate)
    } else {
        base.to_path_buf()
    }
}

fn downsample_pieces(
    pieces: Option<&[RqbitPieceState]>,
    range: Range<u32>,
    max_buckets: usize,
) -> Vec<PieceState> {
    let Some(pieces) = pieces else {
        return Vec::new();
    };
    let start = range.start as usize;
    let end = (range.end as usize).min(pieces.len());
    if start >= end || max_buckets == 0 {
        return Vec::new();
    }
    let slice = &pieces[start..end];
    let buckets = slice.len().min(max_buckets);
    let mut result = Vec::with_capacity(buckets);
    for bucket in 0..buckets {
        let from = bucket * slice.len() / buckets;
        let to = ((bucket + 1) * slice.len() / buckets).max(from + 1);
        let window = &slice[from..to];
        let mut have = 0usize;
        let mut downloading = false;
        for &state in window {
            match state {
                RqbitPieceState::Have => have += 1,
                RqbitPieceState::Downloading => downloading = true,
                RqbitPieceState::Missing => {}
            }
        }
        let state = if downloading {
            PieceState::Downloading
        } else if have * 2 >= window.len() {
            PieceState::Have
        } else {
            PieceState::Missing
        };
        result.push(state);
    }
    result
}

fn move_torrent_files(
    source: &Path,
    destination: &Path,
    relative_paths: &[PathBuf],
) -> io::Result<()> {
    fs::create_dir_all(destination)?;
    for rel in relative_paths {
        let from = source.join(rel);
        if !from.exists() {
            continue;
        }
        let to = destination.join(rel);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        if let Err(error) = fs::rename(&from, &to) {
            if error.kind() == io::ErrorKind::CrossesDevices {
                fs::copy(&from, &to)?;
                fs::remove_file(&from)?;
            } else {
                return Err(error);
            }
        }
        // Clean up empty subdirectories strictly inside `source`, never `source` itself.
        let mut dir = from.parent();
        while let Some(current) = dir {
            if current == source || !current.starts_with(source) {
                break;
            }
            if fs::remove_dir(current).is_err() {
                break;
            }
            dir = current.parent();
        }
    }
    Ok(())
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

    #[test]
    fn upnp_follows_the_setting() {
        let paths = Paths::portable(Path::new("/portable/torrentide"));
        let mut settings = settings(&paths, false);
        for enabled in [false, true] {
            settings.connection.port_forwarding = enabled;
            assert_eq!(
                session_options(&paths, &settings)
                    .listen
                    .unwrap()
                    .enable_upnp_port_forwarding,
                enabled
            );
        }
    }

    #[tokio::test]
    async fn reconfigure_carries_live_limits_instead_of_reloading_saved_values() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::portable(root.path());
        let listener = std::net::TcpListener::bind((Ipv6Addr::UNSPECIFIED, 0)).unwrap();
        let mut settings = settings(&paths, false);
        settings.connection.listen_port = listener.local_addr().unwrap().port().try_into().unwrap();
        settings.connection.port_forwarding = false;
        settings.bittorrent.lsd = false;
        settings.speed.download_limit = NonZeroU32::new(100);
        drop(listener);
        let mut engine = RqbitEngine::start(&paths, &settings).await.unwrap();
        let limits = &engine.session().unwrap().ratelimits;
        assert_eq!(limits.get_download_bps(), NonZeroU32::new(102_400));
        assert_eq!(limits.get_upload_bps(), None);

        engine
            .set_rate_limits(&Speed {
                download_limit: None,
                upload_limit: NonZeroU32::new(300),
            })
            .unwrap();
        let before = engine.session().unwrap().ratelimits.get_config();
        assert_eq!(before.download_bps, None);
        assert_eq!(before.upload_bps, NonZeroU32::new(307_200));

        engine.reconfigure(&settings).await.unwrap();
        assert_eq!(engine.session().unwrap().ratelimits.get_config(), before);
        engine.stop().await;
    }
}
