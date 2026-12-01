//! Torrentide's client logic, independent of the BitTorrent engine and the UI.

mod client;
mod database;
pub mod instance;
pub mod logging;
mod magnet;
mod paths;
mod queue;
mod reconcile;
mod seeding;
mod settings;

use std::{borrow::Cow, fmt, path::PathBuf, str::FromStr};

pub use client::{Client, ClientError, ClientHandle, Finished, Torrent};
pub use database::{Database, DatabaseError, PendingMagnet, TorrentProgress, TorrentRecord};
pub use magnet::{LinkError, Magnet, MagnetError, parse_links, prefill_links};
pub use paths::{APP_NAME, HomeNotFound, Paths};
pub use queue::QueueMove;
pub use reconcile::{Reconciled, reconcile};
pub use seeding::ShareRatio;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
pub use settings::{
    Appearance, Behaviour, BitTorrent, ColorScheme, ColumnLayout, Connection, Downloads,
    LoadedSettings, Log, LogLevel, Queue, Ratio, RatioError, Seeding, Settings, SettingsError,
    SettingsFile, SettingsFileError, SortDirection, Speed, Table, TableSort, WidgetStyle,
    WindowGeometry,
};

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
            Self::Paused => "paused".into(),
            Self::Queued => "queued".into(),
            Self::Running => "running".into(),
            Self::Failed(reason) => format!("failed: {reason}").into(),
        }
    }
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

    /// Whether a torrent that still reports checking has been told to pause.
    fn checking_paused(&self, _id: TorrentId) -> bool {
        false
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
