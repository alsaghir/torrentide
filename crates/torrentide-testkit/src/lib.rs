//! Isolated librqbit sessions, a generated payload and a seeder for integration and end-to-end tests.

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    sync::Arc,
};

use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, CreateTorrentResult, ListenerOptions,
    ManagedTorrent, Session, SessionOptions, create_torrent, spawn_utils::BlockingSpawner,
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
