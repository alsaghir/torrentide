//! Torrentide's client logic, independent of the BitTorrent engine and the UI.

mod client;
mod database;
pub mod instance;
pub mod logging;
mod magnet;
mod overrides;
mod paths;
mod peer_addr;
mod queue;
mod reconcile;
mod seeding;
mod settings;
mod tracker;

use std::{
    borrow::Cow,
    collections::{BTreeSet, HashSet},
    fmt,
    net::SocketAddr,
    path::PathBuf,
    str::FromStr,
    time::SystemTime,
};

pub use client::{Client, ClientError, ClientHandle, Finished, Torrent, TorrentDetails};
pub use database::{Database, DatabaseError, PendingMagnet, TorrentProgress, TorrentRecord};
pub use magnet::{LinkError, Magnet, MagnetError, magnet_uri, parse_links, prefill_links};
pub use overrides::{DhtMode, Goal, TorrentOverrides};
pub use paths::{APP_NAME, HomeNotFound, Paths};
pub use peer_addr::{PeerAddr, PeerAddrError};
pub use queue::QueueMove;
pub use reconcile::{Reconciled, reconcile};
pub use seeding::ShareRatio;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
pub use settings::{
    AccentColor, Appearance, Behaviour, BitTorrent, ColorScheme, ColumnLayout, Connection, Density,
    Downloads, Extension, ExtensionError, FontSize, FontSizeError, LoadedSettings, Log, LogLevel,
    Queue, Ratio, RatioError, Seeding, Settings, SettingsError, SettingsFile, SettingsFileError,
    SortDirection, Speed, Table, TableSort, WidgetStyle, WindowGeometry,
};
pub use tracker::{
    TrackerError, TrackerListError, parse_tracker, parse_trackers, tracker_name_from_url,
};
pub use url::Url;

/// An error from a dependency, kept as the `source` of a Torrentide error.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The error and its sources, outermost first: `cannot read x: No such file or directory`.
#[must_use]
pub fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// Identifies a torrent by its v1 info hash, which is the same across restarts and engines.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TorrentId([u8; 20]);

impl TorrentId {
    /// Constructs an ID from the raw 20-byte BitTorrent v1 info hash.
    #[must_use]
    pub const fn from_info_hash(info_hash: [u8; 20]) -> Self {
        Self(info_hash)
    }

    /// Returns the raw 20-byte hash rather than its hexadecimal representation.
    #[must_use]
    pub const fn info_hash(self) -> [u8; 20] {
        self.0
    }
}

/// Lowercase hex, as in magnet links.
impl fmt::Display for TorrentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// A torrent ID is not a 40-digit hexadecimal info hash.
#[derive(Debug, thiserror::Error)]
#[error("expected a 40-digit hexadecimal torrent ID")]
pub struct TorrentIdError;

impl FromStr for TorrentId {
    type Err = TorrentIdError;

    fn from_str(hash: &str) -> Result<Self, Self::Err> {
        if hash.len() != 40 {
            return Err(TorrentIdError);
        }
        magnet::decode_hex(hash).map(Self).ok_or(TorrentIdError)
    }
}

impl Serialize for TorrentId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for TorrentId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let hash = String::deserialize(deserializer)?;
        hash.parse().map_err(de::Error::custom)
    }
}

/// Where a torrent's metadata comes from.
#[derive(Debug)]
pub enum AddSource {
    /// The contents of a `.torrent` file.
    TorrentFile(Vec<u8>),
    /// A magnet link; the engine fetches the metadata from peers.
    Magnet(Magnet),
}

/// Options applied when adding a torrent.
#[derive(Clone, Debug)]
pub struct AddOptions {
    /// Directory the torrent's files are written to.
    pub save_path: PathBuf,
    /// Put multi-file torrents inside a subfolder named after the torrent.
    pub create_subfolder: bool,
    /// Whether the torrent starts immediately.
    pub start_mode: StartMode,
}

/// Initial activity of a newly added torrent.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub enum StartMode {
    /// Start fetching metadata, downloading or seeding immediately.
    Running,
    /// Do not contact peers until resumed.
    Paused,
}

impl From<&Downloads> for AddOptions {
    fn from(downloads: &Downloads) -> Self {
        Self {
            save_path: downloads.dir.clone(),
            create_subfolder: downloads.create_subfolder,
            start_mode: if downloads.start_paused {
                StartMode::Paused
            } else {
                StartMode::Running
            },
        }
    }
}

/// What happens to a removed torrent's downloaded files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoveMode {
    /// Remove the torrent from the client without deleting its data on disk.
    KeepFiles,
    /// Remove the torrent from the client and delete its data on disk.
    DeleteFiles,
}

/// The current activity of a torrent in the engine or client queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TorrentState {
    /// Fetching the metadata of a magnet link from peers.
    FetchingMetadata,
    /// Verifying the files already on disk.
    Checking,
    /// Moving downloaded files to a new folder.
    Moving,
    /// Not contacting peers until resumed.
    Paused,
    /// Waiting for a queue slot, set by the client and never by an engine.
    Queued,
    /// Downloading or seeding.
    Running,
    /// Stopped by an error; resuming retries.
    Failed(String),
}

impl TorrentState {
    /// Returns the unlocalized state label used by command-line clients.
    #[must_use]
    pub fn label(&self) -> Cow<'_, str> {
        match self {
            Self::FetchingMetadata => "fetching metadata".into(),
            Self::Checking => "checking".into(),
            Self::Moving => "moving".into(),
            Self::Paused => "paused".into(),
            Self::Queued => "queued".into(),
            Self::Running => "running".into(),
            Self::Failed(reason) => format!("failed: {reason}").into(),
        }
    }
}

/// Summary of a torrent's primary tracker for table columns.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackerSummary {
    /// Display name matching `BiglyBT`'s `Tracker Name` column.
    pub name: String,
    /// Human-readable tracker status (`Working`, `Updating`, `Stopped`, `Rejected`, `Failed`, `Not contacted`).
    pub status: String,
    /// Tracker-reported seeder count, if known.
    pub seeds: Option<u32>,
    /// Tracker-reported leecher count, if known.
    pub peers: Option<u32>,
}

/// A torrent as seen at one moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentStatus {
    /// The v1 info hash, available even before metadata is fetched.
    pub id: TorrentId,
    /// The torrent's activity when this snapshot was taken.
    pub state: TorrentState,
    /// The torrent's name from its metadata or magnet link, or `None` until known.
    pub name: Option<String>,
    /// Total bytes to download.
    pub size: u64,
    /// Bytes downloaded and verified, or bytes verified so far while checking.
    pub done: u64,
    /// Download rate in bytes per second; zero unless running.
    pub download_rate: u64,
    /// Upload rate in bytes per second; zero unless running.
    pub upload_rate: u64,
    /// Bytes uploaded since the engine last started this torrent.
    /// Resets to zero when it stops (including on pause or restart).
    pub session_uploaded: u64,
    /// Bytes downloaded and verified from peers since this torrent last started.
    pub session_downloaded: u64,
    /// Connected seeders; zero unless running.
    pub connected_seeds: u32,
    /// Connected peers (seeders and leechers); zero unless running.
    pub connected_peers: u32,
    /// Whether every wanted byte is complete according to the engine (also `true` when metadata
    /// is known and every file is skipped, so `size == 0` and `done == 0`).
    pub finished: bool,
    /// Primary tracker summary, if the torrent has at least one tracker.
    pub tracker: Option<TrackerSummary>,
    /// Directory where this torrent's files are stored, if known.
    pub save_path: Option<PathBuf>,
    /// Whether the torrent's private flag is set.
    pub private: bool,
}

impl TorrentStatus {
    /// Whether every wanted byte of this torrent is complete (including when all files are
    /// skipped after metadata is known).
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.done >= self.size && (self.size > 0 || self.finished)
    }
}

/// Static metadata and storage location of one torrent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TorrentInfo {
    /// Directory the torrent's files are written to, if known.
    pub save_path: Option<PathBuf>,
    /// Length of a regular piece in bytes, once metadata is known.
    pub piece_length: Option<u32>,
    /// Total number of pieces, once metadata is known.
    pub piece_count: Option<u32>,
    /// Optional comment from the `.torrent` file.
    pub comment: Option<String>,
}

/// Download progress state of a piece or sampled piece bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PieceState {
    /// Not downloaded and not currently requested.
    Missing,
    /// Currently being downloaded from a peer.
    Downloading,
    /// Downloaded and hash-verified.
    Have,
}

/// One file of a torrent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentFile {
    /// The file's position in the torrent's metadata, which identifies it to the engine.
    pub index: usize,
    /// Path relative to the torrent's save folder.
    pub path: PathBuf,
    /// Size in bytes.
    pub size: u64,
    /// Bytes downloaded and verified.
    pub done: u64,
    /// Whether the file is downloaded; unwanted files are skipped.
    pub wanted: bool,
    /// Whether the file is downloaded before the files that are not.
    pub download_first: bool,
    /// Numeric priority (`0` = normal, positive = higher, negative = lower).
    pub priority: i32,
    /// Downsampled piece progress across the file's piece range.
    pub piece_map: Vec<PieceState>,
}

/// How a peer connection is carried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// TCP.
    Tcp,
    /// uTP over UDP.
    Utp,
    /// TCP through a SOCKS proxy.
    Socks,
}

/// A peer connected to a torrent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    /// The peer's IP address and port.
    pub address: SocketAddr,
    /// The client software the peer announced, if any.
    pub client: Option<String>,
    /// How the connection is carried, once it is established.
    pub transport: Option<Transport>,
    /// Bytes received from this peer while connected.
    pub downloaded: u64,
    /// Bytes sent to this peer while connected.
    pub uploaded: u64,
}

/// One of a torrent's trackers and the outcome of announcing to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tracker {
    /// The announce URL.
    pub url: Url,
    /// The outcome of the latest announce.
    pub state: TrackerState,
    /// When the next announce is due; `None` unless the torrent is running.
    pub next_announce: Option<SystemTime>,
}

/// The outcome of announcing to a tracker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackerState {
    /// Never announced to, because the torrent has not run since the tracker was added.
    NotContacted,
    /// Previously announced to, but the torrent is not currently running.
    Stopped,
    /// An announce is due or in flight.
    Updating,
    /// The tracker answered the latest announce.
    Working {
        /// Peers with the whole torrent, if the tracker reported them.
        seeders: Option<u64>,
        /// Peers still downloading, if the tracker reported them.
        leechers: Option<u64>,
        /// Peer addresses the tracker returned.
        peers: usize,
        /// The tracker's warning message, if any.
        warning: Option<String>,
    },
    /// The tracker refused the announce, with its reason.
    Rejected(String),
    /// The tracker could not be reached or its answer could not be read.
    Failed(String),
}

impl TrackerState {
    /// Returns the unlocalized state label used by command-line clients.
    #[must_use]
    pub fn label(&self) -> Cow<'_, str> {
        match self {
            Self::NotContacted => "not contacted".into(),
            Self::Stopped => "stopped".into(),
            Self::Updating => "updating".into(),
            Self::Working { .. } => "working".into(),
            Self::Rejected(reason) => format!("rejected: {reason}").into(),
            Self::Failed(error) => format!("error: {error}").into(),
        }
    }
}

/// A torrent operation or engine session could not be completed.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// An add request matched a torrent already known to the engine.
    #[error("torrent {0} is already added")]
    AlreadyAdded(TorrentId),
    /// The requested ID did not match a torrent known to the engine.
    #[error("no torrent {0}")]
    UnknownTorrent(TorrentId),
    /// The request needs the torrent's metadata, which has not arrived yet.
    #[error("torrent {0} has no metadata yet")]
    MetadataPending(TorrentId),
    /// Peer discovery requires a live torrent.
    #[error(
        "torrent {0} is not running; resume it and wait until it is running before adding peers"
    )]
    TorrentNotRunning(TorrentId),
    /// Private torrents only discover peers through their trackers.
    #[error("cannot add peers to private torrent {0}; use its trackers")]
    PrivateTorrent(TorrentId),
    /// There is no running engine session.
    #[error("the engine is stopped")]
    Stopped,
    /// Neither the requested session nor its replacement using the previous settings started.
    #[error("the engine is stopped; restoring the previous settings also failed: {rollback}")]
    RestartFailed {
        /// Why the requested session failed to start.
        #[source]
        source: BoxError,
        /// Why the previous session could not be restored.
        rollback: BoxError,
    },
    /// A failure specific to the engine implementation.
    #[error("the engine failed")]
    Backend(#[source] BoxError),
}

/// Downloads and seeds torrents.
///
/// Futures are `Send` so callers can run them on a multi-threaded runtime; the engine is
/// `Send + Sync + 'static` so it can be shared with spawned tasks.
pub trait Engine: Send + Sync + 'static {
    /// Applies transfer limits in KiB/s without reconnecting peers.
    ///
    /// # Errors
    ///
    /// Returns an error if the engine cannot change its limits.
    fn set_rate_limits(&self, limits: &Speed) -> Result<(), EngineError>;

    /// Returns whether the running session must be restarted for these settings.
    fn needs_restart(&self, settings: &Settings) -> bool;

    /// Restarts the session with new settings, keeping the current transfer limits.
    ///
    /// A restart drops unresolved magnets and resets session upload counters.
    ///
    /// # Errors
    ///
    /// If startup fails, restores the old session and returns the original error.
    /// Returns [`EngineError::RestartFailed`] if rollback fails and the engine is stopped.
    fn reconfigure(
        &mut self,
        settings: &Settings,
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// The id `source` gets when it is added, without adding it.
    ///
    /// # Errors
    ///
    /// [`EngineError::Backend`] if the metadata is invalid.
    fn torrent_id(&self, source: &AddSource) -> Result<TorrentId, EngineError>;

    /// Adds a torrent and starts it unless the start mode is [`StartMode::Paused`].
    ///
    /// A magnet add returns once the engine tracks it. Its metadata is fetched in the
    /// background ([`TorrentState::FetchingMetadata`]), or deferred until resume when
    /// added paused. A fetch failure appears as [`TorrentState::Failed`]; resuming retries.
    ///
    /// # Errors
    ///
    /// [`EngineError::AlreadyAdded`] if the engine has the torrent already;
    /// [`EngineError::Backend`] if the metadata is invalid or the files cannot be prepared.
    fn add(
        &self,
        source: AddSource,
        options: AddOptions,
    ) -> impl Future<Output = Result<TorrentId, EngineError>> + Send;

    /// Stops fetching metadata, downloading or seeding; does nothing if already paused.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have it;
    /// [`EngineError::Backend`] if the engine cannot pause it in its current state.
    fn pause(&self, id: TorrentId) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Starts a paused or failed torrent; does nothing if already active.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have it;
    /// [`EngineError::Backend`] if the engine cannot start it.
    fn resume(&self, id: TorrentId) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Stops a torrent and forgets it.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have it;
    /// [`EngineError::Backend`] if its files cannot be deleted.
    fn remove(
        &self,
        id: TorrentId,
        mode: RemoveMode,
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// The status of every torrent the engine has, in no particular order.
    fn snapshot(&self) -> Vec<TorrentStatus>;

    /// Applies one torrent's own transfer limits in KiB/s, on top of the global limits.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have the torrent;
    /// [`EngineError::MetadataPending`] until it has its metadata.
    fn set_torrent_limits(&self, id: TorrentId, limits: &Speed) -> Result<(), EngineError>;

    /// Lets one torrent use the DHT, or stops it from doing so, restarting it if it is
    /// running so the change takes effect. Private torrents never use the DHT.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have the torrent;
    /// [`EngineError::MetadataPending`] until it has its metadata;
    /// [`EngineError::Backend`] if a running torrent cannot be restarted.
    fn set_torrent_dht(
        &self,
        id: TorrentId,
        enabled: bool,
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Whether the torrent is private, so peers come only from its trackers; `false` until
    /// its metadata is known.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have the torrent.
    fn is_private(&self, id: TorrentId) -> Result<bool, EngineError>;

    /// The torrent's files in metadata order; empty until its metadata is known.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have the torrent.
    fn files(&self, id: TorrentId) -> Result<Vec<TorrentFile>, EngineError>;

    /// Downloads only the files with these indexes. An empty set leaves nothing to download.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have the torrent;
    /// [`EngineError::MetadataPending`] until it has its metadata;
    /// [`EngineError::Backend`] if an index is out of range or the torrent is being checked.
    fn set_wanted_files(
        &self,
        id: TorrentId,
        wanted: &HashSet<usize>,
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Downloads these files, in index order, before the others; an empty set restores the
    /// usual order. The choice lasts until the session restarts.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have the torrent;
    /// [`EngineError::MetadataPending`] until it has its metadata;
    /// [`EngineError::Backend`] if an index is out of range.
    fn set_download_first(&self, id: TorrentId, files: &BTreeSet<usize>)
    -> Result<(), EngineError>;

    /// Downloads these files in the exact given priority order before the others.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have the torrent;
    /// [`EngineError::MetadataPending`] until it has its metadata;
    /// [`EngineError::Backend`] if an index is out of range.
    fn set_file_order(&self, id: TorrentId, ordered: &[usize]) -> Result<(), EngineError> {
        let files: BTreeSet<usize> = ordered.iter().copied().collect();
        self.set_download_first(id, &files)
    }

    /// The peers the torrent is connected to; empty unless it is running.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have the torrent.
    fn peers(&self, id: TorrentId) -> Result<Vec<Peer>, EngineError>;

    /// Queues manual endpoints for connection and returns the number of new peers.
    ///
    /// # Errors
    ///
    /// Returns an error if the torrent is unknown, not live, or private.
    fn add_peers(&self, id: TorrentId, peers: &[PeerAddr]) -> Result<usize, EngineError>;

    /// The torrent's own trackers sorted by URL; empty until its metadata is known.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have the torrent.
    fn trackers(&self, id: TorrentId) -> Result<Vec<Tracker>, EngineError>;

    /// Replaces the torrent's own trackers; a running torrent announces to added ones at once.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have the torrent;
    /// [`EngineError::MetadataPending`] until it has its metadata.
    fn set_trackers(
        &self,
        id: TorrentId,
        trackers: &[Url],
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Whether a torrent that still reports checking has been told to pause.
    fn checking_paused(&self, _id: TorrentId) -> bool {
        false
    }

    /// Static metadata and storage location of one torrent.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have the torrent.
    fn info(&self, _id: TorrentId) -> Result<TorrentInfo, EngineError> {
        Ok(TorrentInfo::default())
    }

    /// Wakes the announcer for `tracker`, or every tracker if `None`, to announce now.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have the torrent;
    /// [`EngineError::MetadataPending`] until it has its metadata.
    fn reannounce(&self, _id: TorrentId, _tracker: Option<&Url>) -> Result<(), EngineError> {
        Ok(())
    }

    /// Re-verifies every piece of a torrent's local files against its metadata hashes.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have the torrent;
    /// [`EngineError::MetadataPending`] until it has its metadata;
    /// [`EngineError::Backend`] if verification cannot be started.
    fn recheck(&self, _id: TorrentId) -> impl Future<Output = Result<(), EngineError>> + Send {
        async { Ok(()) }
    }

    /// Moves a torrent's downloaded files to `destination`, stopping it while files move and
    /// resuming it afterward if it was running.
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownTorrent`] if the engine does not have the torrent;
    /// [`EngineError::MetadataPending`] until it has its metadata;
    /// [`EngineError::Backend`] if moving files or re-registering the torrent fails.
    fn move_data(
        &self,
        _id: TorrentId,
        _destination: &std::path::Path,
    ) -> impl Future<Output = Result<(), EngineError>> + Send {
        async { Ok(()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_chain_joins_sources_outermost_first() {
        #[derive(Debug, thiserror::Error)]
        #[error("outer")]
        struct Outer(#[source] std::io::Error);

        let error = Outer(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"));
        assert_eq!(error_chain(&error), "outer: missing");
    }

    #[test]
    fn torrent_id_displays_as_lowercase_hex() {
        let mut info_hash = [0; 20];
        info_hash[0] = 0xab;
        info_hash[19] = 0x0f;
        assert_eq!(
            TorrentId::from_info_hash(info_hash).to_string(),
            "ab0000000000000000000000000000000000000f"
        );
    }
}
