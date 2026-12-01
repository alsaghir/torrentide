//! Torrentide's client logic, independent of the BitTorrent engine and the UI.

mod client;
mod database;
pub mod logging;
mod magnet;
mod paths;
mod reconcile;
mod settings;

use std::{fmt, path::PathBuf};

pub use client::{Client, ClientError, ClientHandle, Torrent};
pub use database::{Database, DatabaseError, PendingMagnet, TorrentRecord};
pub use magnet::{LinkError, Magnet, MagnetError, parse_links, prefill_links};
pub use paths::{APP_NAME, HomeNotFound, Paths};
pub use reconcile::{Reconciled, reconcile};
pub use settings::{
    Appearance, BitTorrent, ColorScheme, ColumnLayout, Connection, Downloads, LoadedSettings, Log,
    LogLevel, Settings, SettingsError, SettingsFile, SettingsFileError, SortDirection, Table,
    TableSort, WidgetStyle,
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
    #[must_use]
    pub const fn from_info_hash(info_hash: [u8; 20]) -> Self {
        Self(info_hash)
    }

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

/// Where a torrent's metadata comes from.
#[derive(Debug)]
pub enum AddSource {
    /// The contents of a `.torrent` file.
    TorrentFile(Vec<u8>),
    /// A magnet link; the engine fetches the metadata from peers.
    Magnet(Magnet),
}

#[derive(Debug)]
pub struct AddOptions {
    /// Directory the torrent's files are written to.
    pub save_path: PathBuf,
    /// Add without downloading or seeding until resumed.
    pub start_paused: bool,
}

/// What happens to a removed torrent's downloaded files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoveMode {
    KeepFiles,
    DeleteFiles,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TorrentState {
    /// Fetching the metadata of a magnet link from peers.
    FetchingMetadata,
    /// Verifying the files already on disk.
    Checking,
    Paused,
    /// Downloading or seeding.
    Running,
    /// Stopped by an error; resuming retries.
    Failed(String),
}

/// A torrent as seen at one moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentStatus {
    pub id: TorrentId,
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
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("torrent {0} is already added")]
    AlreadyAdded(TorrentId),
    #[error("no torrent {0}")]
    UnknownTorrent(TorrentId),
    /// A failure specific to the engine implementation.
    #[error("the engine failed")]
    Backend(#[source] BoxError),
}

/// Downloads and seeds torrents.
///
/// Futures are `Send` so callers can run them on a multi-threaded runtime; the engine is
/// `Send + Sync + 'static` so it can be shared with spawned tasks.
pub trait Engine: Send + Sync + 'static {
    /// The id `source` gets when it is added, without adding it.
    ///
    /// # Errors
    ///
    /// [`EngineError::Backend`] if the metadata is invalid.
    fn torrent_id(&self, source: &AddSource) -> Result<TorrentId, EngineError>;

    /// Adds a torrent and starts it unless [`AddOptions::start_paused`] is set.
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
