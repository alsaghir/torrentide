//! Isolated librqbit sessions, generated payloads, a seeder and an HTTP tracker for integration
//! and end-to-end tests.

use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{self, AtomicUsize},
    },
};

use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, CreateTorrentResult, ListenerOptions,
    ManagedTorrent, Session, SessionOptions, create_torrent, spawn_utils::BlockingSpawner,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

const PIECE_LENGTH: u32 = 32 * 1024;
// Not a multiple of the piece length, so the short last piece is covered too.
const PAYLOAD_LENGTH: usize = 10 * PIECE_LENGTH as usize + 123;
/// Filename shared by the generated single-file torrent and its downloaded payload.
pub const PAYLOAD_NAME: &str = "payload.bin";

/// A session with no DHT, LSD or listener unless given: it reaches only peers it is told about.
///
/// # Panics
///
/// If the session cannot start.
pub async fn isolated_session(dir: &Path, listen: Option<ListenerOptions>) -> Arc<Session> {
    Session::new_with_opts(
        dir.to_owned(),
        SessionOptions {
            dht: None,
            disable_local_service_discovery: true,
            listen,
            ..SessionOptions::default()
        },
    )
    .await
    .expect("session starts")
}

/// Writes [`PAYLOAD_NAME`] into `dir` and returns its content and a torrent for it.
///
/// # Panics
///
/// If the file cannot be written or the torrent cannot be created.
pub async fn payload_torrent(dir: &Path) -> (Vec<u8>, CreateTorrentResult) {
    let content: Vec<u8> = (0..PAYLOAD_LENGTH)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    let file = dir.join(PAYLOAD_NAME);
    std::fs::write(&file, &content).unwrap();
    let torrent = create_torrent(
        &file,
        CreateTorrentOptions {
            piece_length: Some(PIECE_LENGTH),
            ..CreateTorrentOptions::default()
        },
        &BlockingSpawner::new(1),
    )
    .await
    .unwrap();
    (content, torrent)
}

/// Files of the torrent [`multi_file_torrent`] creates. Each is a whole number of pieces, so
/// either can be downloaded without writing to the other.
pub const MULTI_FILE_NAMES: [&str; 2] = ["first.bin", "second.mkv"];

/// Writes [`MULTI_FILE_NAMES`] into the empty `dir` and returns a torrent for them, whose
/// files sit directly in `dir` when it is the output folder.
///
/// # Panics
///
/// If the files cannot be written or the torrent cannot be created.
pub async fn multi_file_torrent(dir: &Path) -> CreateTorrentResult {
    for (pieces, name) in (3..).zip(MULTI_FILE_NAMES) {
        let content = vec![pieces; usize::from(pieces) * PIECE_LENGTH as usize];
        std::fs::write(dir.join(name), content).unwrap();
    }
    create_torrent(
        dir,
        CreateTorrentOptions {
            piece_length: Some(PIECE_LENGTH),
            ..CreateTorrentOptions::default()
        },
        &BlockingSpawner::new(1),
    )
    .await
    .unwrap()
}

/// Dials a loopback peer to seed or download a torrent, depending on which files are in `dir`.
///
/// # Panics
///
/// If the session cannot start or the torrent cannot be added.
pub async fn connect_peer(
    dir: &Path,
    torrent: &CreateTorrentResult,
    peer: SocketAddr,
) -> Arc<Session> {
    let session = isolated_session(dir, None).await;
    add_payload(&session, dir, torrent, Some(vec![peer])).await;
    session
}

/// Seeds `torrent`, whose data is already in its output folder, on a loopback listener.
/// Returns once the hash check has passed, with the address peers connect to.
///
/// # Panics
///
/// If the session or listener cannot start, the torrent cannot be added, or the hash check fails.
pub async fn listening_seed(
    dir: &Path,
    torrent: &CreateTorrentResult,
) -> (Arc<Session>, SocketAddr) {
    let session = isolated_session(
        dir,
        Some(ListenerOptions {
            listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
            ..ListenerOptions::default()
        }),
    )
    .await;
    add_payload(&session, dir, torrent, None)
        .await
        .wait_until_completed()
        .await
        .expect("seed data passes the hash check");
    let addr = session.listen_addr().expect("seeder listens");
    (session, addr)
}

async fn add_payload(
    session: &Arc<Session>,
    dir: &Path,
    torrent: &CreateTorrentResult,
    initial_peers: Option<Vec<SocketAddr>>,
) -> Arc<ManagedTorrent> {
    session
        .add_torrent(
            AddTorrent::from_bytes(torrent.as_bytes().expect("torrent serialises")),
            Some(AddTorrentOptions {
                output_folder: Some(dir.to_str().expect("UTF-8 output folder").to_owned()),
                overwrite: true,
                initial_peers,
                ..AddTorrentOptions::default()
            }),
        )
        .await
        .expect("payload torrent starts")
        .into_handle()
        .expect("payload torrent is managed")
}

/// What [`HttpTracker`] answers every announce with.
#[derive(Clone, Debug)]
pub enum TrackerReply {
    /// Accepts the announce, returning these IPv4 peers with one seeder and no leechers.
    Peers(Vec<SocketAddrV4>),
    /// Refuses the announce with this `failure reason`.
    Reject(String),
}

/// An HTTP tracker on loopback that counts announces and gives them all the same reply.
#[derive(Debug)]
pub struct HttpTracker {
    url: String,
    announces: Arc<AtomicUsize>,
    queries: Arc<Mutex<Vec<String>>>,
    requests: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

impl HttpTracker {
    /// Starts the tracker on the current Tokio runtime.
    ///
    /// # Panics
    ///
    /// If it cannot listen on loopback.
    pub async fn start(reply: TrackerReply) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("tracker listens");
        let url = format!(
            "http://{}/announce",
            listener.local_addr().expect("tracker address")
        );
        let body: Arc<[u8]> = bencode_reply(&reply).into();
        let announces = Arc::new(AtomicUsize::new(0));
        let queries = Arc::new(Mutex::new(Vec::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let counter = Arc::clone(&announces);
        let recorded = Arc::clone(&queries);
        let raw_requests = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(answer(
                    stream,
                    Arc::clone(&body),
                    Arc::clone(&counter),
                    Arc::clone(&recorded),
                    Arc::clone(&raw_requests),
                ));
            }
        });
        Self {
            url,
            announces,
            queries,
            requests,
            task,
        }
    }

    /// The announce URL.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// How many announces it has answered.
    #[must_use]
    pub fn announces(&self) -> usize {
        self.announces.load(atomic::Ordering::Relaxed)
    }

    /// The query string of every announce answered so far, in arrival order.
    ///
    /// # Panics
    ///
    /// If the internal recording mutex was poisoned.
    #[must_use]
    pub fn queries(&self) -> Vec<String> {
        self.queries.lock().unwrap().clone()
    }

    /// The raw HTTP head (request line and headers) of every announce answered so far.
    ///
    /// # Panics
    ///
    /// If the internal recording mutex was poisoned.
    #[must_use]
    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for HttpTracker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn bencode_reply(reply: &TrackerReply) -> Vec<u8> {
    let mut body = Vec::new();
    match reply {
        TrackerReply::Peers(peers) => {
            body.extend_from_slice(b"d8:completei1e10:incompletei0e8:intervali1800e5:peers");
            body.extend_from_slice(format!("{}:", peers.len() * 6).as_bytes());
            for peer in peers {
                body.extend_from_slice(&peer.ip().octets());
                body.extend_from_slice(&peer.port().to_be_bytes());
            }
        }
        TrackerReply::Reject(reason) => {
            body.extend_from_slice(
                format!("d14:failure reason{}:{reason}", reason.len()).as_bytes(),
            );
        }
    }
    body.push(b'e');
    body
}

/// Answers one request; a client that hangs up early only loses its own announce.
async fn answer(
    mut stream: TcpStream,
    body: Arc<[u8]>,
    announces: Arc<AtomicUsize>,
    queries: Arc<Mutex<Vec<String>>>,
    requests: Arc<Mutex<Vec<String>>>,
) {
    let mut request = Vec::new();
    let mut buffer = [0; 1024];
    while !request.ends_with(b"\r\n\r\n") {
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => request.extend_from_slice(&buffer[..read]),
        }
    }
    let Some(query) = request
        .strip_prefix(b"GET /announce?")
        .and_then(|rest| rest.split(|&byte| byte == b' ').next())
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .map(str::to_owned)
    else {
        return;
    };
    let raw = String::from_utf8_lossy(&request).into_owned();
    // Record before replying so callers that await the HTTP response always see the query.
    queries.lock().unwrap().push(query);
    requests.lock().unwrap().push(raw);
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    if stream.write_all(head.as_bytes()).await.is_ok() && stream.write_all(&body).await.is_ok() {
        announces.fetch_add(1, atomic::Ordering::Relaxed);
    }
}
