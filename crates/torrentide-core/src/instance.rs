//! Exclusive ownership and local commands for a Torrentide data set.

use std::{
    ffi::OsString,
    fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError},
    io::{self, Read},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
        net::{SocketAddr, UnixListener as StdListener},
    },
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    task::{JoinHandle, JoinSet},
    time::{self, Instant},
};

use crate::{
    AddSource, Client, Paths, PeerAddr, StartMode, Torrent, TorrentId, Tracker, TrackerState,
    error_chain, magnet, parse_tracker,
};

const VERSION: u32 = 1;
const MAX_FILE_MIB: usize = 32;
const MAX_FILE: usize = MAX_FILE_MIB * 1024 * 1024;
// JSON byte arrays take at most four wire bytes per file byte, including commas.
const MAX_LINE: usize = MAX_FILE * 4 + 64 * 1024;
// Bound both the number of open streams and their aggregate buffering.
const CONNECTIONS: usize = 4;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECT_RETRY: Duration = Duration::from_millis(25);
const IO_TIMEOUT: Duration = Duration::from_secs(30);

/// A file or magnet argument in the launching process.
#[derive(Debug, PartialEq, Eq)]
pub enum Argument {
    /// Path resolved in the caller's working directory.
    File(PathBuf),
    /// Magnet URI to validate when adding it.
    Magnet(String),
}

impl From<OsString> for Argument {
    fn from(value: OsString) -> Self {
        match value.into_string() {
            Ok(text) if magnet::has_magnet_prefix(&text) => Self::Magnet(text),
            Ok(text) => Self::File(text.into()),
            Err(path) => Self::File(path.into()),
        }
    }
}

impl Argument {
    /// Decodes a local file URI, such as one passed by a desktop launcher.
    ///
    /// # Errors
    ///
    /// Returns an error for a malformed or nonlocal file URI.
    pub fn file_uri(uri: &str) -> Result<Self, InstanceError> {
        let path = url::Url::parse(uri)
            .ok()
            .and_then(|url| url.to_file_path().ok())
            .ok_or_else(|| InstanceError::InvalidFileUri(uri.to_owned()))?;
        Ok(Self::File(path))
    }

    /// Reads a file in the caller's context or passes through a magnet URI.
    ///
    /// # Errors
    ///
    /// Returns an error for an unreadable or oversized torrent file.
    pub fn into_item(self) -> Result<AddItem, InstanceError> {
        match self {
            Self::File(path) => {
                let mut bytes = Vec::new();
                let read = fs::metadata(&path).and_then(|metadata| {
                    if !metadata.is_file() {
                        return Err(io::Error::other("expected a regular torrent file"));
                    }
                    File::open(&path)?
                        .take((MAX_FILE + 1) as u64)
                        .read_to_end(&mut bytes)
                });
                read.map_err(|source| InstanceError::ReadTorrent { path, source })?;
                check_file(&bytes)?;
                Ok(AddItem::File { bytes })
            }
            Self::Magnet(uri) => Ok(AddItem::Magnet { uri }),
        }
    }
}

/// A torrent to add, independent of the receiver's working directory.
#[derive(Debug, Deserialize, Serialize)]
pub enum AddItem {
    /// The caller's torrent file contents.
    File {
        /// Raw bencoded metadata.
        bytes: Vec<u8>,
    },
    /// A BitTorrent magnet URI.
    Magnet {
        /// Original URI, including any trackers and peer addresses.
        uri: String,
    },
}

impl AddItem {
    /// Validates the item and converts it to a client add source.
    ///
    /// # Errors
    ///
    /// Returns an error if file contents exceed the limit or the URI is invalid.
    pub fn into_source(self) -> Result<AddSource, InstanceError> {
        match self {
            Self::File { bytes } => {
                check_file(&bytes)?;
                Ok(AddSource::TorrentFile(bytes))
            }
            Self::Magnet { uri } => Ok(AddSource::Magnet(uri.parse()?)),
        }
    }
}

fn check_file(bytes: &[u8]) -> Result<(), InstanceError> {
    if bytes.len() > MAX_FILE {
        return Err(InstanceError::FileTooLarge);
    }
    Ok(())
}

/// A command sent to the process that owns the data set.
#[derive(Debug, Deserialize, Serialize)]
pub enum Request {
    /// Adds the given items in order, stopping at the first error.
    Add {
        /// Inputs in caller order.
        torrents: Vec<AddItem>,
        /// Override for the owner's configured start mode.
        start_mode: Option<StartMode>,
    },
    /// Reads the live torrent snapshot.
    List,
    /// Pauses torrents in the given order.
    Pause {
        /// Torrent IDs to pause.
        ids: Vec<TorrentId>,
    },
    /// Resumes torrents in the given order.
    Resume {
        /// Torrent IDs to resume.
        ids: Vec<TorrentId>,
    },
    /// Reads a torrent's own trackers.
    Trackers {
        /// The torrent.
        id: TorrentId,
    },
    /// Replaces a torrent's own trackers.
    SetTrackers {
        /// The torrent.
        id: TorrentId,
        /// Announce URLs; an empty list removes every tracker.
        urls: Vec<String>,
    },
    /// Queues manual peer endpoints for a running torrent.
    AddPeers {
        /// The torrent.
        id: TorrentId,
        /// Endpoints to try.
        peers: Vec<PeerAddr>,
    },
    /// Raises the owner's main window, if it has one.
    Show,
}

/// The reply to a single local command.
#[derive(Debug, Deserialize, Serialize)]
pub enum Response {
    /// The command succeeded without a result.
    Ok,
    /// IDs of the newly added torrents.
    Added {
        /// Info hashes in input order.
        ids: Vec<TorrentId>,
    },
    /// The live snapshot in queue order.
    Torrents(Vec<Row>),
    /// A torrent's trackers sorted by URL.
    Trackers(Vec<TrackerRow>),
    /// The server could not complete the request.
    Error {
        /// Human-readable reason.
        message: String,
    },
    /// The owner has no desktop window.
    NoWindow,
}

/// One torrent in a live snapshot.
#[derive(Debug, Deserialize, Serialize)]
pub struct Row {
    /// The info hash.
    pub id: TorrentId,
    /// The torrent name, if available.
    pub name: Option<String>,
    /// Unlocalized state description.
    pub state: String,
    /// Fraction verified, or `None` if the size is unknown.
    pub progress: Option<f64>,
    /// Zero-based queue position.
    pub queue_position: u32,
}

impl From<&Torrent> for Row {
    #[expect(
        clippy::cast_precision_loss,
        reason = "progress is an approximate ratio"
    )]
    fn from(torrent: &Torrent) -> Self {
        let status = &torrent.status;
        Self {
            id: status.id,
            name: status.name.clone(),
            state: status.state.label().into_owned(),
            progress: (status.size != 0)
                .then(|| status.done.min(status.size) as f64 / status.size as f64),
            queue_position: torrent.queue_position,
        }
    }
}

/// One tracker of a torrent.
#[derive(Debug, Deserialize, Serialize)]
pub struct TrackerRow {
    /// The announce URL.
    pub url: String,
    /// Unlocalized announce state.
    pub state: String,
    /// Seeders the tracker reported.
    pub seeders: Option<u64>,
    /// Leechers the tracker reported.
    pub leechers: Option<u64>,
    /// Peer addresses the tracker returned.
    pub peers: Option<usize>,
}

impl From<&Tracker> for TrackerRow {
    fn from(tracker: &Tracker) -> Self {
        let (seeders, leechers, peers) = match tracker.state {
            TrackerState::Working {
                seeders,
                leechers,
                peers,
                ..
            } => (seeders, leechers, Some(peers)),
            _ => (None, None, None),
        };
        Self {
            url: tracker.url.to_string(),
            state: tracker.state.label().into_owned(),
            seeders,
            leechers,
            peers,
        }
    }
}

/// An ownership, transport, or request failure.
#[derive(Debug, thiserror::Error)]
pub enum InstanceError {
    /// The socket pathname exceeds the platform's Unix socket address limit.
    #[error("instance socket path is too long: {}", .0.display())]
    SocketPath(PathBuf, #[source] io::Error),
    /// The state directory or lock file could not be prepared or locked.
    #[error("cannot access the instance lock in {}", .0.display())]
    Lock(PathBuf, #[source] io::Error),
    /// The socket could not be prepared for listening or connected to.
    #[error("cannot use instance socket {}", .0.display())]
    Socket(PathBuf, #[source] io::Error),
    /// The caller could not inspect or read the torrent file as a regular file.
    #[error("cannot read {}", .path.display())]
    ReadTorrent {
        /// File the caller attempted to read.
        path: PathBuf,
        /// Underlying read failure.
        #[source]
        source: io::Error,
    },
    /// The torrent metadata exceeds the maximum size accepted by the local protocol.
    #[error("torrent files cannot exceed {MAX_FILE_MIB} MiB")]
    FileTooLarge,
    /// The supplied URI is malformed or does not resolve to a local file path.
    #[error("invalid local file URI: {0}")]
    InvalidFileUri(String),
    /// The requested magnet URI failed torrent magnet validation.
    #[error(transparent)]
    Magnet(#[from] crate::MagnetError),
    /// A tracker URL was invalid.
    #[error("invalid tracker URL {url}")]
    Tracker {
        /// The rejected text.
        url: String,
        /// Why it was rejected.
        #[source]
        source: crate::TrackerError,
    },
    /// The encoded or received message exceeds the protocol's line limit.
    #[error("instance message is too large")]
    LineTooLarge,
    /// The stream ended before the newline that terminates the message.
    #[error("incomplete instance message (missing newline)")]
    Incomplete,
    /// A protocol message could not be encoded or decoded as the expected JSON.
    #[error("invalid instance JSON")]
    Json(#[from] serde_json::Error),
    /// The request envelope specified a protocol version the owner does not support.
    #[error("instance protocol version {0} is not supported (expected {VERSION})")]
    Version(u32),
    /// A stream operation failed while exchanging a message.
    #[error("instance communication failed")]
    Io(#[from] io::Error),
    /// Connecting, sending a message, or reading a reply exceeded its deadline.
    #[error("instance communication timed out")]
    Timeout(#[from] time::error::Elapsed),
    /// The command failed and produced a human-readable reason.
    #[error("{0}")]
    Rejected(String),
    /// The reply did not match the result expected for the command.
    #[error("unexpected response from the running instance")]
    Unexpected,
}

/// Entry point for per-data-set ownership.
#[derive(Debug)]
pub struct Instance;

/// The acquired ownership or a connection target for the current owner.
#[derive(Debug)]
pub enum Acquired {
    /// This process holds the lock.
    Owner(OwnerGuard),
    /// Another process holds the lock.
    Running(Remote),
}

impl Instance {
    /// Locks the data set exclusively, or identifies the existing owner.
    ///
    /// # Errors
    ///
    /// Returns an error if the lock or owner socket cannot be set up.
    pub fn acquire(paths: &Paths) -> Result<Acquired, InstanceError> {
        let dir = paths.state_dir();
        let lock_error = |error| InstanceError::Lock(dir.to_owned(), error);
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(lock_error)?;
        let dir = dir.canonicalize().map_err(lock_error)?;
        // bind() starts listening before chmod; keep even that window private.
        if fs::metadata(&dir).map_err(lock_error)?.permissions().mode() & 0o777 != 0o700 {
            fs::set_permissions(&dir, Permissions::from_mode(0o700)).map_err(lock_error)?;
        }
        let path = dir.join("instance.sock");
        SocketAddr::from_pathname(&path)
            .map_err(|error| InstanceError::SocketPath(path.clone(), error))?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(dir.join("instance.lock"))
            .map_err(lock_error)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(Acquired::Running(Remote { path })),
            Err(TryLockError::Error(error)) => return Err(lock_error(error)),
        }

        // Never unlink the lock file: another process may already have it open.
        remove_socket(&path).map_err(|error| InstanceError::Socket(path.clone(), error))?;
        let listener =
            StdListener::bind(&path).map_err(|error| InstanceError::Socket(path.clone(), error))?;
        let owner = OwnerGuard {
            paths: paths.clone(),
            path,
            listener: Some(listener),
            task: None,
            _lock: lock,
        };
        fs::set_permissions(&owner.path, Permissions::from_mode(0o600))
            .map_err(|error| InstanceError::Socket(owner.path.clone(), error))?;
        Ok(Acquired::Owner(owner))
    }
}

fn remove_socket(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Holds exclusive ownership until dropped, including while the engine shuts down.
#[derive(Debug)]
pub struct OwnerGuard {
    paths: Paths,
    path: PathBuf,
    listener: Option<StdListener>,
    task: Option<JoinHandle<()>>,
    _lock: File,
}

impl OwnerGuard {
    /// Returns the data set protected by this guard.
    #[must_use]
    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    /// Starts serving local requests on the current Tokio runtime.
    ///
    /// The callback queues window activation and returns false for a headless owner.
    ///
    /// # Errors
    ///
    /// Returns an error if the listener cannot be registered or was already taken.
    ///
    /// # Panics
    ///
    /// Panics if called outside a Tokio runtime with I/O enabled.
    pub fn serve(
        &mut self,
        client: Client,
        show: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(), InstanceError> {
        let listener = self
            .listener
            .take()
            .ok_or_else(|| io::Error::other("instance listener has already been started"))?;
        listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(listener)?;
        self.task = Some(tokio::spawn(serve(listener, client, show)));
        Ok(())
    }

    /// Cancels the IPC server before engine shutdown without releasing ownership.
    pub async fn stop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            if let Err(error) = task.await
                && !error.is_cancelled()
            {
                tracing::warn!(%error, "instance server did not shut down cleanly");
            }
        }
    }
}

impl Drop for OwnerGuard {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
        if let Err(error) = remove_socket(&self.path) {
            tracing::warn!(path = %self.path.display(), %error, "could not remove instance socket");
        }
    }
}

/// A reusable target for local requests to the running instance.
#[derive(Debug)]
pub struct Remote {
    path: PathBuf,
}

impl Remote {
    async fn connect(&self) -> Result<UnixStream, InstanceError> {
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        loop {
            let result = time::timeout_at(deadline, UnixStream::connect(&self.path)).await?;
            match result {
                Ok(stream) => return Ok(stream),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::WouldBlock
                    ) && Instant::now() < deadline =>
                {
                    time::sleep_until((Instant::now() + CONNECT_RETRY).min(deadline)).await;
                }
                Err(error) => return Err(InstanceError::Socket(self.path.clone(), error)),
            }
        }
    }

    /// Sends one versioned command and awaits its response.
    ///
    /// # Errors
    ///
    /// Returns an error on transport, protocol, or server failure.
    pub async fn request(&self, request: Request) -> Result<Response, InstanceError> {
        let mut stream = self.connect().await?;
        let request = Envelope {
            version: VERSION,
            request,
        };
        time::timeout(IO_TIMEOUT, write_line(&mut stream, &request)).await??;
        let line = time::timeout(IO_TIMEOUT, read_line(BufReader::new(stream), MAX_LINE)).await??;
        match decode::<Response>(&line)? {
            Response::Error { message } => Err(InstanceError::Rejected(message)),
            response => Ok(response),
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Envelope<T> {
    version: u32,
    request: T,
}

async fn serve(
    listener: UnixListener,
    client: Client,
    show: impl Fn() -> bool + Send + Sync + 'static,
) {
    let show = std::sync::Arc::new(show);
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = result {
                    tracing::warn!(%error, "instance connection task failed");
                }
            }
            accepted = listener.accept(), if connections.len() < CONNECTIONS => {
                match accepted {
                    Ok((stream, _)) => {
                        connections.spawn(serve_one(stream, client.clone(), std::sync::Arc::clone(&show)));
                    }
                    Err(error) => {
                        tracing::warn!(%error, "cannot accept instance connection");
                        time::sleep(CONNECT_RETRY).await;
                    }
                }
            }
        }
    }
}

async fn serve_one(
    mut stream: UnixStream,
    client: Client,
    show: std::sync::Arc<impl Fn() -> bool + Send + Sync>,
) {
    let request = async {
        let line =
            time::timeout(IO_TIMEOUT, read_line(BufReader::new(&mut stream), MAX_LINE)).await??;
        decode_request(&line)
    };
    let outcome = match request.await {
        Ok(request) => dispatch(request, &client, &*show).await,
        Err(error) => Err(error),
    };
    let response = outcome.unwrap_or_else(|error| {
        let message = error_chain(&error);
        tracing::warn!(%message, "instance request failed");
        Response::Error { message }
    });
    match time::timeout(IO_TIMEOUT, write_line(&mut stream, &response)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(%error, "cannot reply to instance request"),
        Err(error) => tracing::warn!(%error, "timed out replying to instance request"),
    }
}

fn decode_request(line: &[u8]) -> Result<Request, InstanceError> {
    let envelope: Envelope<&RawValue> = serde_json::from_slice(line)?;
    if envelope.version != VERSION {
        return Err(InstanceError::Version(envelope.version));
    }
    decode(envelope.request.get().as_bytes())
}

fn decode<T: DeserializeOwned>(line: &[u8]) -> Result<T, InstanceError> {
    Ok(serde_json::from_slice(line)?)
}

async fn read_line(
    reader: impl tokio::io::AsyncBufRead + Unpin,
    max: usize,
) -> Result<Vec<u8>, InstanceError> {
    let mut line = Vec::new();
    reader
        .take((max + 1) as u64)
        .read_until(b'\n', &mut line)
        .await?;
    if line.len() > max {
        return Err(InstanceError::LineTooLarge);
    }
    if !line.ends_with(b"\n") {
        return Err(InstanceError::Incomplete);
    }
    Ok(line)
}

async fn write_line(stream: &mut UnixStream, value: &impl Serialize) -> Result<(), InstanceError> {
    let mut line = serde_json::to_vec(value)?;
    if line.len() >= MAX_LINE {
        return Err(InstanceError::LineTooLarge);
    }
    line.push(b'\n');
    stream.write_all(&line).await?;
    Ok(())
}

async fn dispatch(
    request: Request,
    client: &Client,
    show: &impl Fn() -> bool,
) -> Result<Response, InstanceError> {
    let rejected = |error: crate::ClientError| InstanceError::Rejected(error_chain(&error));
    match request {
        Request::Add {
            torrents,
            start_mode,
        } => {
            let mut ids = Vec::with_capacity(torrents.len());
            for torrent in torrents {
                ids.push(
                    client
                        .add_default(torrent.into_source()?, start_mode)
                        .await
                        .map_err(rejected)?,
                );
            }
            Ok(Response::Added { ids })
        }
        Request::List => {
            let mut rows: Vec<_> = client.snapshot().borrow().iter().map(Row::from).collect();
            rows.sort_unstable_by_key(|row| row.queue_position);
            Ok(Response::Torrents(rows))
        }
        Request::Pause { ids } => {
            for id in ids {
                client.pause(id).await.map_err(rejected)?;
            }
            Ok(Response::Ok)
        }
        Request::Resume { ids } => {
            for id in ids {
                client.resume(id).await.map_err(rejected)?;
            }
            Ok(Response::Ok)
        }
        Request::Trackers { id } => Ok(Response::Trackers(
            client
                .details(id)
                .await
                .map_err(rejected)?
                .trackers
                .iter()
                .map(TrackerRow::from)
                .collect(),
        )),
        Request::SetTrackers { id, urls } => {
            let trackers = urls
                .into_iter()
                .map(|url| match parse_tracker(&url) {
                    Ok(tracker) => Ok(tracker),
                    Err(source) => Err(InstanceError::Tracker { url, source }),
                })
                .collect::<Result<_, _>>()?;
            client.set_trackers(id, trackers).await.map_err(rejected)?;
            Ok(Response::Ok)
        }
        Request::AddPeers { id, peers } => {
            client.add_peers(id, peers).await.map_err(rejected)?;
            Ok(Response::Ok)
        }
        Request::Show => Ok(if show() {
            Response::Ok
        } else {
            Response::NoWindow
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> (tempfile::TempDir, Paths) {
        let root = tempfile::tempdir().expect("portable root");
        let paths = Paths::portable(root.path());
        (root, paths)
    }

    #[test]
    fn instance_second_acquire_observes_lock() {
        let (_root, paths) = paths();
        let owner = Instance::acquire(&paths).unwrap();
        assert!(matches!(owner, Acquired::Owner(_)));
        assert!(matches!(
            Instance::acquire(&paths).unwrap(),
            Acquired::Running(_)
        ));
    }

    #[test]
    fn instance_drop_releases_lock_and_removes_socket() {
        let (_root, paths) = paths();
        let owner = Instance::acquire(&paths).unwrap();
        drop(owner);
        assert!(!paths.state_dir().join("instance.sock").exists());
        assert!(matches!(
            Instance::acquire(&paths).unwrap(),
            Acquired::Owner(_)
        ));
    }

    #[test]
    fn instance_replaces_stale_socket_and_limits_access() {
        let (_root, paths) = paths();
        fs::create_dir_all(paths.state_dir()).unwrap();
        let path = paths.state_dir().join("instance.sock");
        drop(StdListener::bind(&path).unwrap());
        let owner = Instance::acquire(&paths).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(paths.state_dir())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        std::os::unix::net::UnixStream::connect(&path).unwrap();
        drop(owner);
    }

    #[test]
    fn instance_explains_socket_path_limit() {
        let (root, _) = paths();
        let paths = Paths::portable(&root.path().join("long".repeat(40)));
        assert!(matches!(
            Instance::acquire(&paths),
            Err(InstanceError::SocketPath(..))
        ));
    }

    #[tokio::test]
    async fn instance_rejects_oversize_line() {
        assert!(matches!(
            read_line(&b"1234\n"[..], 4).await,
            Err(InstanceError::LineTooLarge)
        ));
        assert_eq!(read_line(&b"123\nextra"[..], 4).await.unwrap(), b"123\n");
    }
}
