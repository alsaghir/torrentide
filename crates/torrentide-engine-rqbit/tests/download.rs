//! Downloads a torrent from an in-process seeder over loopback: no DHT, tracker or LSD.

use std::{path::Path, time::Duration};

use librqbit::{AddTorrent, AddTorrentOptions};
use torrentide_engine_rqbit::download;
use torrentide_testkit::{PAYLOAD_NAME, isolated_session, listening_seed, payload_torrent};

fn folder(path: &Path) -> String {
    path.to_str().expect("temp paths are UTF-8").to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_file_from_local_seeder() {
    let seed_dir = tempfile::tempdir().unwrap();
    let (content, torrent) = payload_torrent(seed_dir.path()).await;
    let torrent_bytes = torrent.as_bytes().unwrap();

    let (_seeder, seeder_addr) = listening_seed(seed_dir.path(), &torrent).await;

    let leech_dir = tempfile::tempdir().unwrap();
    let leecher = isolated_session(leech_dir.path(), None).await;
    tokio::time::timeout(
        Duration::from_secs(60),
        download(
            &leecher,
            AddTorrent::from_bytes(torrent_bytes),
            AddTorrentOptions {
                output_folder: Some(folder(leech_dir.path())),
                initial_peers: Some(vec![seeder_addr]),
                ..AddTorrentOptions::default()
            },
        ),
    )
    .await
    .expect("download finishes within 60 s")
    .unwrap();

    assert_eq!(
        std::fs::read(leech_dir.path().join(PAYLOAD_NAME)).unwrap(),
        content
    );
}
