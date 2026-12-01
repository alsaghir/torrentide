//! The database file on disk, under a temporary portable root.

use std::{
    collections::{BTreeSet, HashMap},
    fs,
    num::NonZeroU32,
    time::Duration,
};

use rusqlite::Connection;
use torrentide_core::{
    Database, DatabaseError, DhtMode, Goal, Magnet, Paths, QueueMove, Speed, StartMode, TorrentId,
    TorrentOverrides, TorrentProgress, TorrentRecord,
};

fn portable() -> (tempfile::TempDir, Paths) {
    let root = tempfile::tempdir().expect("temp dir");
    let paths = Paths::portable(root.path());
    (root, paths)
}

fn user_version(connection: &Connection) -> i64 {
    connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap()
}

#[test]
fn opening_creates_the_current_schema() {
    let (_root, paths) = portable();

    drop(Database::open(&paths).unwrap());

    let connection = Connection::open(Database::file_path(&paths)).unwrap();
    assert_eq!(user_version(&connection), 7);
    let torrents: i64 = connection
        .query_row("SELECT count(*) FROM torrent", [], |row| row.get(0))
        .unwrap();
    assert_eq!(torrents, 0);
}

#[test]
fn migrating_from_version_one_keeps_rows_with_zero_uploads() {
    let (_root, paths) = portable();
    fs::create_dir_all(paths.data_dir()).unwrap();
    let connection = Connection::open(Database::file_path(&paths)).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE torrent (
                id INTEGER PRIMARY KEY,
                info_hash BLOB NOT NULL UNIQUE,
                queue_position INTEGER NOT NULL,
                added_at INTEGER NOT NULL,
                completed_at INTEGER
            ) STRICT;
            PRAGMA user_version = 1;",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO torrent (info_hash, queue_position, added_at, completed_at) \
             VALUES (?1, 3, 100, 200)",
            [id(1).info_hash()],
        )
        .unwrap();
    drop(connection);

    let db = Database::open(&paths).unwrap();

    assert_eq!(
        db.torrents().unwrap(),
        [TorrentRecord {
            id: id(1),
            queue_position: 3,
            added_at: 100,
            completed_at: Some(200),
            uploaded: 0,
            seeding_time: Duration::ZERO,
            goal_reached: false,
            stopped: None,
            forced: false,
        }]
    );
}

#[test]
fn migrating_from_version_four_preserves_uploads_and_intent() {
    let (_root, paths) = portable();
    let db = Database::open(&paths).unwrap();
    db.insert_torrent(id(1), 100, StartMode::Running).unwrap();
    drop(db);
    let connection = Connection::open(Database::file_path(&paths)).unwrap();
    connection
        .execute_batch(
            "DROP TABLE download_first_file;
             DROP TABLE torrent_override;
             ALTER TABLE torrent DROP COLUMN seeding_time_ms;
             ALTER TABLE torrent DROP COLUMN goal_reached;
             UPDATE torrent SET uploaded = 123, forced = 1;
             PRAGMA user_version = 4;",
        )
        .unwrap();
    drop(connection);

    let db = Database::open(&paths).unwrap();
    let rows = db.torrents().unwrap();
    assert_eq!(rows[0].uploaded, 123);
    assert!(rows[0].forced);
    assert_eq!(rows[0].stopped, Some(false));
    assert_eq!(rows[0].seeding_time, Duration::ZERO);
    assert!(!rows[0].goal_reached);
}

#[test]
fn a_newer_schema_is_refused() {
    let (_root, paths) = portable();
    drop(Database::open(&paths).unwrap());
    Connection::open(Database::file_path(&paths))
        .unwrap()
        .pragma_update(None, "user_version", 8)
        .unwrap();

    let error = Database::open(&paths).unwrap_err();

    assert!(
        matches!(
            error,
            DatabaseError::TooNew {
                found: 8,
                supported: 7,
                ..
            }
        ),
        "{error:?}"
    );
}

#[test]
fn a_file_that_is_not_a_database_is_refused() {
    let (_root, paths) = portable();
    fs::create_dir_all(paths.data_dir()).unwrap();
    fs::write(Database::file_path(&paths), [0xAB_u8; 4096]).unwrap();

    let error = Database::open(&paths).unwrap_err();

    assert!(matches!(error, DatabaseError::Sqlite { .. }), "{error:?}");
    assert_eq!(
        fs::read(Database::file_path(&paths)).unwrap(),
        [0xAB_u8; 4096],
        "the file is left untouched"
    );
}

fn id(byte: u8) -> TorrentId {
    TorrentId::from_info_hash([byte; 20])
}

#[test]
fn queue_moves_preserve_selection_order_and_close_gaps() {
    for (movement, expected) in [
        (QueueMove::Top, [3, 4, 6, 1, 7]),
        (QueueMove::Up, [3, 4, 6, 1, 7]),
        (QueueMove::Down, [1, 7, 3, 4, 6]),
        (QueueMove::Bottom, [1, 7, 3, 4, 6]),
    ] {
        let (_root, paths) = portable();
        let mut db = Database::open(&paths).unwrap();
        for byte in 1..=7 {
            db.insert_torrent(id(byte), 0, StartMode::Paused).unwrap();
        }
        db.delete_torrent(id(2)).unwrap();
        db.delete_torrent(id(5)).unwrap();
        db.move_in_queue(&[id(6), id(4), id(3), id(3)], movement)
            .unwrap();
        let rows = db.torrents().unwrap();
        assert_eq!(
            rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            expected.map(id)
        );
        assert_eq!(
            rows.iter()
                .map(|row| row.queue_position)
                .collect::<Vec<_>>(),
            [0, 1, 2, 3, 4]
        );
    }
}

#[test]
fn added_torrents_are_listed_in_queue_order() {
    let (_root, paths) = portable();
    let db = Database::open(&paths).unwrap();

    assert!(db.insert_torrent(id(1), 100, StartMode::Paused).unwrap());
    assert!(db.insert_torrent(id(2), 200, StartMode::Running).unwrap());

    assert_eq!(
        db.torrents().unwrap(),
        vec![
            TorrentRecord {
                id: id(1),
                queue_position: 0,
                added_at: 100,
                completed_at: None,
                uploaded: 0,
                seeding_time: Duration::ZERO,
                goal_reached: false,
                stopped: Some(true),
                forced: false,
            },
            TorrentRecord {
                id: id(2),
                queue_position: 1,
                added_at: 200,
                completed_at: None,
                uploaded: 0,
                seeding_time: Duration::ZERO,
                goal_reached: false,
                stopped: Some(false),
                forced: false,
            },
        ]
    );
}

#[test]
fn adding_a_known_torrent_keeps_its_row() {
    let (_root, paths) = portable();
    let db = Database::open(&paths).unwrap();
    db.insert_torrent(id(1), 100, StartMode::Running).unwrap();
    assert!(!db.insert_torrent(id(1), 200, StartMode::Paused).unwrap());
    assert_eq!(
        db.torrents().unwrap(),
        [TorrentRecord {
            id: id(1),
            queue_position: 0,
            added_at: 100,
            completed_at: None,
            uploaded: 0,
            seeding_time: Duration::ZERO,
            goal_reached: false,
            stopped: Some(false),
            forced: false,
        }]
    );
}

#[test]
fn removing_reports_whether_the_torrent_was_known() {
    let (_root, paths) = portable();
    let db = Database::open(&paths).unwrap();
    db.insert_torrent(id(1), 100, StartMode::Paused).unwrap();

    assert!(db.delete_torrent(id(1)).unwrap());
    assert!(!db.delete_torrent(id(1)).unwrap());
    assert_eq!(db.torrents().unwrap(), []);
}

#[test]
fn deleting_a_torrent_cascades_to_its_pending_magnet() {
    let (_root, paths) = portable();
    let mut db = Database::open(&paths).unwrap();
    let magnet: Magnet = format!("magnet:?xt=urn:btih:{}", id(1)).parse().unwrap();
    assert!(
        db.insert_magnet_torrent(&magnet, 100, "downloads", StartMode::Paused)
            .unwrap()
    );

    assert!(db.delete_torrent(magnet.id()).unwrap());

    let connection = Connection::open(Database::file_path(&paths)).unwrap();
    let pending: i64 = connection
        .query_row("SELECT count(*) FROM pending_magnet", [], |row| row.get(0))
        .unwrap();
    assert_eq!(pending, 0);
}

#[test]
fn removing_keeps_the_other_positions() {
    let (_root, paths) = portable();
    let db = Database::open(&paths).unwrap();
    db.insert_torrent(id(1), 100, StartMode::Paused).unwrap();
    db.insert_torrent(id(2), 200, StartMode::Paused).unwrap();
    db.insert_torrent(id(3), 300, StartMode::Paused).unwrap();

    db.delete_torrent(id(2)).unwrap();

    let rows = db.torrents().unwrap();
    let positions: Vec<_> = rows.iter().map(|r| r.queue_position).collect();
    let ids: Vec<_> = rows.iter().map(|r| r.id).collect();
    assert_eq!(positions, [0, 2]);
    assert_eq!(ids, [id(1), id(3)]);
}

#[test]
fn torrent_rows_survive_reopening() {
    let (_root, paths) = portable();
    let db = Database::open(&paths).unwrap();
    db.insert_torrent(id(1), 100, StartMode::Paused).unwrap();
    drop(db);

    let db = Database::open(&paths).unwrap();

    assert_eq!(db.torrents().unwrap().len(), 1);
    assert_eq!(db.torrents().unwrap()[0].id, id(1));
}

#[test]
fn progress_totals_survive_reopening() {
    let (_root, paths) = portable();
    let mut db = Database::open(&paths).unwrap();
    db.insert_torrent(id(1), 100, StartMode::Paused).unwrap();
    db.insert_torrent(id(2), 200, StartMode::Paused).unwrap();
    let largest = u64::try_from(i64::MAX).unwrap();
    db.set_progress([(1, 1000), (2, largest), (3, 10)].map(|(byte, uploaded)| {
        (
            id(byte),
            TorrentProgress {
                uploaded,
                seeding_time: Duration::from_millis(1_234),
            },
        )
    }))
    .unwrap();
    drop(db);

    let db = Database::open(&paths).unwrap();
    let totals: Vec<_> = db
        .torrents()
        .unwrap()
        .into_iter()
        .map(|record| (record.id, record.uploaded, record.seeding_time))
        .collect();
    let elapsed = Duration::from_millis(1_234);
    assert_eq!(totals, [(id(1), 1000, elapsed), (id(2), largest, elapsed)]);
}

#[test]
fn an_out_of_range_upload_total_leaves_the_batch_unwritten() {
    let (_root, paths) = portable();
    let mut db = Database::open(&paths).unwrap();
    db.insert_torrent(id(1), 100, StartMode::Paused).unwrap();
    db.insert_torrent(id(2), 200, StartMode::Paused).unwrap();

    let error = db
        .set_progress([(1, 1000), (2, u64::MAX)].map(|(byte, uploaded)| {
            (
                id(byte),
                TorrentProgress {
                    uploaded,
                    seeding_time: Duration::from_secs(60),
                },
            )
        }))
        .unwrap_err();

    assert!(matches!(error, DatabaseError::Sqlite { .. }), "{error:?}");
    let rows = db.torrents().unwrap();
    assert_eq!((rows[0].uploaded, rows[1].uploaded), (0, 0));
    assert!(rows.iter().all(|row| row.seeding_time.is_zero()));
}

fn overrides() -> TorrentOverrides {
    TorrentOverrides {
        speed: Speed {
            download_limit: NonZeroU32::new(100),
            upload_limit: NonZeroU32::new(u32::MAX),
        },
        ratio: Goal::Value("1.5".parse().unwrap()),
        minutes: Goal::Disabled,
        dht: DhtMode::Disabled,
    }
}

#[test]
fn overrides_survive_reopening() {
    let (_root, paths) = portable();
    let db = Database::open(&paths).unwrap();
    db.insert_torrent(id(1), 100, StartMode::Paused).unwrap();
    db.insert_torrent(id(2), 200, StartMode::Paused).unwrap();
    let only_minutes = TorrentOverrides {
        minutes: Goal::Value(NonZeroU32::new(30).unwrap()),
        dht: DhtMode::Enabled,
        ..TorrentOverrides::default()
    };
    db.set_overrides(id(1), &overrides()).unwrap();
    db.set_overrides(id(2), &only_minutes).unwrap();
    drop(db);

    let db = Database::open(&paths).unwrap();

    assert_eq!(
        db.torrent_overrides().unwrap(),
        HashMap::from([(id(1), overrides()), (id(2), only_minutes)])
    );
}

#[test]
fn saving_overrides_replaces_them_and_defaults_clear_them() {
    let (_root, paths) = portable();
    let db = Database::open(&paths).unwrap();
    db.insert_torrent(id(1), 100, StartMode::Paused).unwrap();
    db.set_overrides(id(1), &overrides()).unwrap();
    let ratio_only = TorrentOverrides {
        ratio: Goal::Disabled,
        ..TorrentOverrides::default()
    };

    db.set_overrides(id(1), &ratio_only).unwrap();
    assert_eq!(
        db.torrent_overrides().unwrap(),
        HashMap::from([(id(1), ratio_only)])
    );

    db.set_overrides(id(1), &TorrentOverrides::default())
        .unwrap();
    assert_eq!(db.torrent_overrides().unwrap(), HashMap::new());
}

#[test]
fn overrides_of_an_unknown_torrent_are_ignored() {
    let (_root, paths) = portable();
    let db = Database::open(&paths).unwrap();

    db.set_overrides(id(1), &overrides()).unwrap();

    assert_eq!(db.torrent_overrides().unwrap(), HashMap::new());
}

#[test]
fn deleting_a_torrent_cascades_to_its_overrides() {
    let (_root, paths) = portable();
    let db = Database::open(&paths).unwrap();
    db.insert_torrent(id(1), 100, StartMode::Paused).unwrap();
    db.set_overrides(id(1), &overrides()).unwrap();

    assert!(db.delete_torrent(id(1)).unwrap());

    let connection = Connection::open(Database::file_path(&paths)).unwrap();
    let rows: i64 = connection
        .query_row("SELECT count(*) FROM torrent_override", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0);
}

#[test]
fn a_goal_value_without_its_kind_is_rejected() {
    let (_root, paths) = portable();
    let db = Database::open(&paths).unwrap();
    db.insert_torrent(id(1), 100, StartMode::Paused).unwrap();
    drop(db);
    let connection = Connection::open(Database::file_path(&paths)).unwrap();

    for (goal, ratio) in [("NULL", "150"), ("'none'", "150"), ("'value'", "NULL")] {
        let inserted = connection.execute(
            &format!(
                "INSERT INTO torrent_override (torrent_id, ratio_goal, ratio) \
                 SELECT id, {goal}, {ratio} FROM torrent"
            ),
            [],
        );
        assert!(inserted.is_err(), "{goal}, {ratio}");
    }
}

#[test]
fn migrating_from_version_five_keeps_torrents_without_overrides() {
    let (_root, paths) = portable();
    let db = Database::open(&paths).unwrap();
    db.insert_torrent(id(1), 100, StartMode::Running).unwrap();
    drop(db);
    let connection = Connection::open(Database::file_path(&paths)).unwrap();
    connection
        .execute_batch(
            "DROP TABLE download_first_file; DROP TABLE torrent_override; PRAGMA user_version = 5;",
        )
        .unwrap();
    drop(connection);

    let db = Database::open(&paths).unwrap();

    assert_eq!(db.torrents().unwrap()[0].id, id(1));
    assert_eq!(db.torrent_overrides().unwrap(), HashMap::new());
    db.set_overrides(id(1), &overrides()).unwrap();
    assert_eq!(
        db.torrent_overrides().unwrap(),
        HashMap::from([(id(1), overrides())])
    );
}

#[test]
fn download_first_files_survive_reopening_and_are_replaced() {
    let (_root, paths) = portable();
    let mut db = Database::open(&paths).unwrap();
    db.insert_torrent(id(1), 100, StartMode::Paused).unwrap();
    db.insert_torrent(id(2), 200, StartMode::Paused).unwrap();
    db.set_download_first(id(1), &BTreeSet::from([0, 2]))
        .unwrap();
    db.set_download_first(id(2), &BTreeSet::from([1])).unwrap();
    db.set_download_first(id(1), &BTreeSet::from([3])).unwrap();
    db.set_download_first(id(3), &BTreeSet::from([0])).unwrap();
    drop(db);

    let mut db = Database::open(&paths).unwrap();

    assert_eq!(
        db.download_first_files().unwrap(),
        HashMap::from([(id(1), BTreeSet::from([3])), (id(2), BTreeSet::from([1]))])
    );
    db.set_download_first(id(1), &BTreeSet::new()).unwrap();
    assert!(db.delete_torrent(id(2)).unwrap());
    assert_eq!(db.download_first_files().unwrap(), HashMap::new());
}

#[test]
fn migrating_from_version_six_keeps_overrides() {
    let (_root, paths) = portable();
    let db = Database::open(&paths).unwrap();
    db.insert_torrent(id(1), 100, StartMode::Running).unwrap();
    db.set_overrides(id(1), &overrides()).unwrap();
    drop(db);
    let connection = Connection::open(Database::file_path(&paths)).unwrap();
    connection
        .execute_batch("DROP TABLE download_first_file; PRAGMA user_version = 6;")
        .unwrap();
    drop(connection);

    let mut db = Database::open(&paths).unwrap();

    assert_eq!(
        db.torrent_overrides().unwrap(),
        HashMap::from([(id(1), overrides())])
    );
    assert_eq!(db.download_first_files().unwrap(), HashMap::new());
    db.set_download_first(id(1), &BTreeSet::from([0])).unwrap();
    assert_eq!(
        db.download_first_files().unwrap(),
        HashMap::from([(id(1), BTreeSet::from([0]))])
    );
}
