//! Torrentide's own database: facts the engine does not keep, keyed by info hash.

use std::{
    collections::{BTreeSet, HashMap},
    fs, io,
    num::NonZeroU32,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::Connection;

use crate::{
    DhtMode, Goal, Magnet, Paths, QueueMove, Ratio, Speed, StartMode, TorrentId, TorrentOverrides,
    queue::{self, Intent},
};

const FILE_NAME: &str = "torrentide.sqlite3";

/// Schema migrations in order; applying migration `i` sets `PRAGMA user_version` to `i + 1`.
/// Released migrations are never edited, only appended to.
const MIGRATIONS: &[&str] = &[
    "
    CREATE TABLE torrent (
      id             INTEGER PRIMARY KEY,
      info_hash      BLOB NOT NULL UNIQUE,
      queue_position INTEGER NOT NULL,
      added_at       INTEGER NOT NULL,
      completed_at   INTEGER
    ) STRICT;
",
    "ALTER TABLE torrent ADD COLUMN uploaded INTEGER NOT NULL DEFAULT 0;",
    "
    CREATE TABLE pending_magnet (
      torrent_id INTEGER PRIMARY KEY REFERENCES torrent (id) ON DELETE CASCADE,
      uri        TEXT NOT NULL,
      save_path  TEXT NOT NULL,
      paused     INTEGER NOT NULL
    ) STRICT;
",
    "ALTER TABLE torrent ADD COLUMN stopped INTEGER CHECK (stopped IN (0, 1));
     ALTER TABLE torrent ADD COLUMN forced INTEGER NOT NULL DEFAULT 0
         CHECK (forced IN (0, 1) AND (forced = 0 OR stopped IS 0));",
    "ALTER TABLE torrent ADD COLUMN seeding_time_ms INTEGER NOT NULL DEFAULT 0
         CHECK (seeding_time_ms >= 0);
     ALTER TABLE torrent ADD COLUMN goal_reached INTEGER NOT NULL DEFAULT 0
         CHECK (goal_reached IN (0, 1));",
    "
    -- NULL follows the global setting. A goal is 'none' to drop it for this torrent or
    -- 'value' to use the paired column instead of the global goal.
    CREATE TABLE torrent_override (
      torrent_id     INTEGER PRIMARY KEY REFERENCES torrent (id) ON DELETE CASCADE,
      download_limit INTEGER CHECK (download_limit BETWEEN 1 AND 4294967295),
      upload_limit   INTEGER CHECK (upload_limit BETWEEN 1 AND 4294967295),
      ratio_goal     TEXT CHECK (ratio_goal IN ('none', 'value')),
      ratio          INTEGER CHECK (ratio BETWEEN 1 AND 4294967295),
      minutes_goal   TEXT CHECK (minutes_goal IN ('none', 'value')),
      minutes        INTEGER CHECK (minutes BETWEEN 1 AND 4294967295),
      dht            INTEGER CHECK (dht IN (0, 1)),
      CHECK ((ratio_goal IS 'value') = (ratio IS NOT NULL)),
      CHECK ((minutes_goal IS 'value') = (minutes IS NOT NULL))
    ) STRICT;
",
    "
    -- Files each torrent downloads before its others; the engine does not keep them.
    CREATE TABLE download_first_file (
      torrent_id INTEGER NOT NULL REFERENCES torrent (id) ON DELETE CASCADE,
      file_index INTEGER NOT NULL CHECK (file_index >= 0),
      PRIMARY KEY (torrent_id, file_index)
    ) STRICT;
",
];

/// Lifetime transfer and seeding totals for a torrent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TorrentProgress {
    /// Bytes uploaded across engine sessions.
    pub uploaded: u64,
    /// Time spent running as a seed.
    pub seeding_time: Duration,
}

impl TorrentProgress {
    fn seeding_time_ms(self) -> u64 {
        u64::try_from(self.seeding_time.as_millis()).unwrap_or(u64::MAX)
    }
}

/// Torrentide's data about one torrent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentRecord {
    /// The v1 info hash used to match this record to an engine torrent.
    pub id: TorrentId,
    /// Lower runs first; positions can have gaps after removals.
    pub queue_position: u32,
    /// Unix time in seconds.
    pub added_at: i64,
    /// Unix time in seconds; `None` until the download completed.
    pub completed_at: Option<i64>,
    /// Lifetime bytes uploaded as last saved.
    pub uploaded: u64,
    /// Accumulated seeding time as last saved.
    pub seeding_time: Duration,
    /// Whether a seeding goal has already stopped this torrent.
    pub goal_reached: bool,
    /// User pause intent; unknown for rows not yet reconciled after upgrade.
    pub stopped: Option<bool>,
    /// Whether the torrent bypasses the queue limits.
    pub forced: bool,
}

impl TorrentRecord {
    pub(crate) fn intent(&self) -> Intent {
        if self.forced {
            Intent::Forced
        } else if self.stopped == Some(false) {
            Intent::Started
        } else {
            Intent::Stopped
        }
    }
}

/// The metadata request needed to restore a magnet the engine may not have saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingMagnet {
    /// The torrent's info hash.
    pub id: TorrentId,
    /// The original magnet URI.
    pub uri: String,
    /// Where the torrent's files will be written.
    pub save_path: PathBuf,
    /// Whether metadata fetching should wait for a resume.
    pub paused: bool,
}

/// An open database with the current schema.
#[derive(Debug)]
pub struct Database {
    connection: Connection,
    path: PathBuf,
}

/// The database cannot be opened or brought to the current schema.
#[derive(Debug, thiserror::Error)]
pub enum DatabaseError {
    /// The directory needed to store the database could not be created.
    #[error("cannot create {}", .path.display())]
    CreateDir {
        /// Directory the client tried to create.
        path: PathBuf,
        /// Filesystem error from creating the directory.
        #[source]
        source: io::Error,
    },
    /// SQLite could not open the database or complete an operation on it.
    #[error("database {} cannot be used", .path.display())]
    Sqlite {
        /// Database file involved in the failed operation.
        path: PathBuf,
        /// SQLite error from the failed operation.
        #[source]
        source: rusqlite::Error,
    },
    /// The database schema is newer than this build can use.
    #[error(
        "database {} has schema version {found}, newer than the supported {supported}",
        .path.display()
    )]
    TooNew {
        /// Database file whose schema is too new to migrate.
        path: PathBuf,
        /// Schema version recorded in the existing database.
        found: u32,
        /// Latest schema version this build supports.
        supported: usize,
    },
}

impl Database {
    /// Where [`Database::open`] keeps the database.
    #[must_use]
    pub fn file_path(paths: &Paths) -> PathBuf {
        paths.data_dir().join(FILE_NAME)
    }

    /// Opens or creates the database and applies pending migrations.
    ///
    /// # Errors
    ///
    /// [`DatabaseError`] when the file is not a usable SQLite database or was written by a newer
    /// Torrentide; the client must not start then, so no data is overwritten.
    pub fn open(paths: &Paths) -> Result<Self, DatabaseError> {
        let dir = paths.data_dir();
        fs::create_dir_all(dir).map_err(|source| DatabaseError::CreateDir {
            path: dir.to_owned(),
            source,
        })?;
        let path = Self::file_path(paths);
        let sqlite = |source| DatabaseError::Sqlite {
            path: path.clone(),
            source,
        };
        let mut connection = Connection::open(&path).map_err(sqlite)?;
        // Readers do not block the writer; the pragma returns the new mode, hence `_and_check`.
        connection
            .pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))
            .map_err(sqlite)?;
        connection
            .pragma_update(None, "foreign_keys", true)
            .map_err(sqlite)?;
        migrate(&mut connection, &path)?;
        Ok(Self { connection, path })
    }

    fn sqlite(&self) -> impl Fn(rusqlite::Error) -> DatabaseError + '_ {
        |source| DatabaseError::Sqlite {
            path: self.path.clone(),
            source,
        }
    }

    /// Appends a torrent to the end of the queue. Returns `false`, changing nothing, if the
    /// torrent is already stored.
    ///
    /// # Errors
    ///
    /// [`DatabaseError::Sqlite`] if the database cannot be written.
    pub fn insert_torrent(
        &self,
        id: TorrentId,
        added_at: i64,
        mode: StartMode,
    ) -> Result<bool, DatabaseError> {
        insert_torrent(&self.connection, id, added_at, mode).map_err(self.sqlite())
    }

    /// Appends a magnet's torrent like [`Database::insert_torrent`] and saves its URI,
    /// UTF-8 save path and paused state until the engine has its metadata. Returns `false`,
    /// changing nothing, if the torrent is already stored.
    ///
    /// # Errors
    ///
    /// [`DatabaseError::Sqlite`] if the database cannot be written; nothing is committed.
    pub fn insert_magnet_torrent(
        &mut self,
        magnet: &Magnet,
        added_at: i64,
        save_path: &str,
        start_mode: StartMode,
    ) -> Result<bool, DatabaseError> {
        let path = &self.path;
        let sqlite = |source| DatabaseError::Sqlite {
            path: path.clone(),
            source,
        };
        // A crash must not leave the torrent row without the URI needed to restore it.
        let transaction = self.connection.transaction().map_err(sqlite)?;
        let inserted =
            insert_torrent(&transaction, magnet.id(), added_at, start_mode).map_err(sqlite)?;
        if inserted {
            insert_pending_magnet(&transaction, magnet, save_path, start_mode).map_err(sqlite)?;
        }
        transaction.commit().map_err(sqlite)?;
        Ok(inserted)
    }

    pub(crate) fn initialize_intent(
        &self,
        id: TorrentId,
        mode: StartMode,
    ) -> Result<(), DatabaseError> {
        self.connection
            .execute(
                "UPDATE torrent SET stopped = ?2 WHERE info_hash = ?1 AND stopped IS NULL",
                rusqlite::params![id.info_hash(), mode == StartMode::Paused],
            )
            .map_err(self.sqlite())?;
        Ok(())
    }

    pub(crate) fn set_intent(&self, id: TorrentId, intent: Intent) -> Result<(), DatabaseError> {
        self.connection
            .execute(
                "UPDATE torrent SET stopped = ?2, forced = ?3 WHERE info_hash = ?1",
                rusqlite::params![
                    id.info_hash(),
                    intent == Intent::Stopped,
                    intent == Intent::Forced
                ],
            )
            .map_err(self.sqlite())?;
        Ok(())
    }

    pub(crate) fn complete(&self, id: TorrentId, completed_at: i64) -> Result<(), DatabaseError> {
        self.connection
            .execute(
                "UPDATE torrent SET completed_at = ?2 WHERE info_hash = ?1 AND completed_at IS NULL",
                rusqlite::params![id.info_hash(), completed_at],
            )
            .map_err(self.sqlite())?;
        Ok(())
    }

    pub(crate) fn stop_at_goal(
        &self,
        id: TorrentId,
        progress: TorrentProgress,
    ) -> Result<(), DatabaseError> {
        self.connection
            .execute(
                "UPDATE torrent SET stopped = 1, forced = 0, goal_reached = 1,
                    uploaded = ?2, seeding_time_ms = ?3 WHERE info_hash = ?1",
                rusqlite::params![
                    id.info_hash(),
                    progress.uploaded,
                    progress.seeding_time_ms()
                ],
            )
            .map_err(self.sqlite())?;
        Ok(())
    }

    /// Moves known IDs in queue order and writes dense positions in one transaction.
    ///
    /// # Errors
    ///
    /// [`DatabaseError::Sqlite`] if the database cannot be read or written.
    pub fn move_in_queue(
        &mut self,
        ids: &[TorrentId],
        movement: QueueMove,
    ) -> Result<(), DatabaseError> {
        let transaction =
            self.connection
                .transaction()
                .map_err(|source| DatabaseError::Sqlite {
                    path: self.path.clone(),
                    source,
                })?;
        let update = || -> rusqlite::Result<()> {
            let mut select =
                transaction.prepare("SELECT info_hash FROM torrent ORDER BY queue_position")?;
            let mut order: Vec<_> = select
                .query_map([], |row| row.get(0).map(TorrentId::from_info_hash))?
                .collect::<Result<_, _>>()?;
            queue::reorder(&mut order, ids, movement);
            let mut write = transaction.prepare("UPDATE torrent SET queue_position = ?2 WHERE info_hash = ?1 AND queue_position != ?2")?;
            for (position, id) in order.into_iter().enumerate() {
                write.execute(rusqlite::params![id.info_hash(), position])?;
            }
            Ok(())
        };
        update()
            .and_then(|()| transaction.commit())
            .map_err(self.sqlite())
    }

    /// Lists the saved magnets in torrent queue order.
    ///
    /// # Errors
    ///
    /// [`DatabaseError::Sqlite`] if the database cannot be read.
    pub fn pending_magnets(&self) -> Result<Vec<PendingMagnet>, DatabaseError> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT info_hash, uri, save_path, coalesce(stopped, paused) \
                 FROM pending_magnet JOIN torrent ON torrent.id = pending_magnet.torrent_id \
                 ORDER BY queue_position",
            )
            .map_err(self.sqlite())?;
        let rows = statement
            .query_map([], |row| {
                let info_hash: [u8; 20] = row.get(0)?;
                let save_path: String = row.get(2)?;
                Ok(PendingMagnet {
                    id: TorrentId::from_info_hash(info_hash),
                    uri: row.get(1)?,
                    save_path: PathBuf::from(save_path),
                    paused: row.get(3)?,
                })
            })
            .map_err(self.sqlite())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(self.sqlite())
    }

    /// Forgets the saved magnet without removing the torrent; returns whether it existed.
    ///
    /// # Errors
    ///
    /// [`DatabaseError::Sqlite`] if the database cannot be written.
    pub fn delete_pending_magnet(&self, id: TorrentId) -> Result<bool, DatabaseError> {
        let changed = self
            .connection
            .execute(
                "DELETE FROM pending_magnet \
                 WHERE torrent_id = (SELECT id FROM torrent WHERE info_hash = ?1)",
                [id.info_hash()],
            )
            .map_err(self.sqlite())?;
        Ok(changed > 0)
    }

    /// Removes a torrent row. Returns `true` if a row was deleted.
    ///
    /// Other positions are not renumbered.
    ///
    /// # Errors
    ///
    /// [`DatabaseError::Sqlite`] if the database cannot be written.
    pub fn delete_torrent(&self, id: TorrentId) -> Result<bool, DatabaseError> {
        let changed = self
            .connection
            .execute("DELETE FROM torrent WHERE info_hash = ?1", [id.info_hash()])
            .map_err(self.sqlite())?;
        Ok(changed > 0)
    }

    /// Saves lifetime transfer and seeding totals in one transaction, ignoring missing rows.
    ///
    /// # Errors
    ///
    /// [`DatabaseError::Sqlite`] if a total exceeds SQLite's signed integer range or the
    /// database cannot be written. No updates are committed on failure.
    pub fn set_progress(
        &mut self,
        totals: impl IntoIterator<Item = (TorrentId, TorrentProgress)>,
    ) -> Result<(), DatabaseError> {
        let path = &self.path;
        let sqlite = |source| DatabaseError::Sqlite {
            path: path.clone(),
            source,
        };
        let transaction = self.connection.transaction().map_err(sqlite)?;
        {
            let mut statement = transaction
                .prepare(
                    "UPDATE torrent SET uploaded = ?2, seeding_time_ms = ?3 WHERE info_hash = ?1",
                )
                .map_err(sqlite)?;
            for (id, progress) in totals {
                statement
                    .execute(rusqlite::params![
                        id.info_hash(),
                        progress.uploaded,
                        progress.seeding_time_ms()
                    ])
                    .map_err(sqlite)?;
            }
        }
        transaction.commit().map_err(sqlite)
    }

    /// All torrent rows, ordered by queue position (ascending).
    ///
    /// # Errors
    ///
    /// [`DatabaseError::Sqlite`] if the database cannot be read.
    pub fn torrents(&self) -> Result<Vec<TorrentRecord>, DatabaseError> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT info_hash, queue_position, added_at, completed_at, uploaded, stopped, forced,
                        seeding_time_ms, goal_reached
                 FROM torrent ORDER BY queue_position",
            )
            .map_err(self.sqlite())?;
        let rows = statement
            .query_map([], |row| {
                let info_hash: [u8; 20] = row.get(0)?;
                Ok(TorrentRecord {
                    id: TorrentId::from_info_hash(info_hash),
                    queue_position: row.get(1)?,
                    added_at: row.get(2)?,
                    completed_at: row.get(3)?,
                    uploaded: row.get(4)?,
                    stopped: row.get(5)?,
                    forced: row.get(6)?,
                    seeding_time: Duration::from_millis(row.get(7)?),
                    goal_reached: row.get(8)?,
                })
            })
            .map_err(self.sqlite())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(self.sqlite())
    }

    /// Every torrent's saved overrides; torrents without overrides are absent.
    ///
    /// # Errors
    ///
    /// [`DatabaseError::Sqlite`] if the database cannot be read.
    pub fn torrent_overrides(&self) -> Result<HashMap<TorrentId, TorrentOverrides>, DatabaseError> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT info_hash, download_limit, upload_limit, ratio_goal, ratio,
                        minutes_goal, minutes, dht
                 FROM torrent_override JOIN torrent ON torrent.id = torrent_override.torrent_id",
            )
            .map_err(self.sqlite())?;
        let rows = statement
            .query_map([], |row| {
                let info_hash: [u8; 20] = row.get(0)?;
                let overrides = TorrentOverrides {
                    speed: Speed {
                        download_limit: row.get(1)?,
                        upload_limit: row.get(2)?,
                    },
                    ratio: goal(row, 3)?.map(Ratio::from_hundredths),
                    minutes: goal(row, 5)?,
                    dht: match row.get(7)? {
                        None => DhtMode::Global,
                        Some(true) => DhtMode::Enabled,
                        Some(false) => DhtMode::Disabled,
                    },
                };
                Ok((TorrentId::from_info_hash(info_hash), overrides))
            })
            .map_err(self.sqlite())?;
        rows.collect::<Result<_, _>>().map_err(self.sqlite())
    }

    /// Saves a stored torrent's overrides, replacing earlier ones; the default overrides
    /// delete them. Overrides of a torrent without a row are ignored.
    ///
    /// # Errors
    ///
    /// [`DatabaseError::Sqlite`] if the database cannot be written.
    pub fn set_overrides(
        &self,
        id: TorrentId,
        overrides: &TorrentOverrides,
    ) -> Result<(), DatabaseError> {
        if *overrides == TorrentOverrides::default() {
            self.connection
                .execute(
                    "DELETE FROM torrent_override \
                     WHERE torrent_id = (SELECT id FROM torrent WHERE info_hash = ?1)",
                    [id.info_hash()],
                )
                .map_err(self.sqlite())?;
            return Ok(());
        }
        let (ratio_goal, ratio) = goal_columns(overrides.ratio.map(Ratio::hundredths));
        let (minutes_goal, minutes) = goal_columns(overrides.minutes.map(NonZeroU32::get));
        let dht = match overrides.dht {
            DhtMode::Global => None,
            DhtMode::Enabled => Some(true),
            DhtMode::Disabled => Some(false),
        };
        self.connection
            .execute(
                "INSERT INTO torrent_override (torrent_id, download_limit, upload_limit,
                     ratio_goal, ratio, minutes_goal, minutes, dht)
                 SELECT id, ?2, ?3, ?4, ?5, ?6, ?7, ?8 FROM torrent WHERE info_hash = ?1
                 ON CONFLICT (torrent_id) DO UPDATE SET
                     download_limit = excluded.download_limit,
                     upload_limit = excluded.upload_limit,
                     ratio_goal = excluded.ratio_goal, ratio = excluded.ratio,
                     minutes_goal = excluded.minutes_goal, minutes = excluded.minutes,
                     dht = excluded.dht",
                rusqlite::params![
                    id.info_hash(),
                    overrides.speed.download_limit,
                    overrides.speed.upload_limit,
                    ratio_goal,
                    ratio,
                    minutes_goal,
                    minutes,
                    dht
                ],
            )
            .map_err(self.sqlite())?;
        Ok(())
    }

    /// Every torrent's download-first files; torrents without any are absent.
    ///
    /// # Errors
    ///
    /// [`DatabaseError::Sqlite`] if the database cannot be read.
    pub fn download_first_files(
        &self,
    ) -> Result<HashMap<TorrentId, BTreeSet<usize>>, DatabaseError> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT info_hash, file_index
                 FROM download_first_file JOIN torrent ON torrent.id = download_first_file.torrent_id",
            )
            .map_err(self.sqlite())?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    TorrentId::from_info_hash(row.get(0)?),
                    row.get::<_, usize>(1)?,
                ))
            })
            .map_err(self.sqlite())?;
        let mut files: HashMap<_, BTreeSet<_>> = HashMap::new();
        for row in rows {
            let (id, index) = row.map_err(self.sqlite())?;
            files.entry(id).or_default().insert(index);
        }
        Ok(files)
    }

    /// Replaces a stored torrent's download-first files in one transaction. Files of a
    /// torrent without a row are ignored.
    ///
    /// # Errors
    ///
    /// [`DatabaseError::Sqlite`] if the database cannot be written.
    pub fn set_download_first(
        &mut self,
        id: TorrentId,
        files: &BTreeSet<usize>,
    ) -> Result<(), DatabaseError> {
        let transaction =
            self.connection
                .transaction()
                .map_err(|source| DatabaseError::Sqlite {
                    path: self.path.clone(),
                    source,
                })?;
        let update = || -> rusqlite::Result<()> {
            transaction.execute(
                "DELETE FROM download_first_file \
                 WHERE torrent_id = (SELECT id FROM torrent WHERE info_hash = ?1)",
                [id.info_hash()],
            )?;
            let mut insert = transaction.prepare(
                "INSERT INTO download_first_file (torrent_id, file_index) \
                 SELECT id, ?2 FROM torrent WHERE info_hash = ?1",
            )?;
            for index in files {
                insert.execute(rusqlite::params![id.info_hash(), index])?;
            }
            Ok(())
        };
        update()
            .and_then(|()| transaction.commit())
            .map_err(self.sqlite())
    }
}

const GOAL_NONE: &str = "none";
const GOAL_VALUE: &str = "value";

fn goal(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Goal<NonZeroU32>> {
    let kind: Option<String> = row.get(column)?;
    match (kind.as_deref(), row.get(column + 1)?) {
        (None, None) => Ok(Goal::Global),
        (Some(GOAL_NONE), None) => Ok(Goal::Disabled),
        (Some(GOAL_VALUE), Some(value)) => Ok(Goal::Value(value)),
        _ => Err(rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            "goal kind does not match its value".into(),
        )),
    }
}

fn goal_columns(goal: Goal<u32>) -> (Option<&'static str>, Option<u32>) {
    match goal {
        Goal::Global => (None, None),
        Goal::Disabled => (Some(GOAL_NONE), None),
        Goal::Value(value) => (Some(GOAL_VALUE), Some(value)),
    }
}

fn insert_torrent(
    connection: &Connection,
    id: TorrentId,
    added_at: i64,
    mode: StartMode,
) -> rusqlite::Result<bool> {
    let changed = connection.execute(
        // `WHERE true` lets SQLite parse `ON CONFLICT` after a `SELECT`.
        "INSERT INTO torrent (info_hash, queue_position, added_at, stopped) \
         SELECT ?1, coalesce(max(queue_position) + 1, 0), ?2, ?3 FROM torrent WHERE true \
         ON CONFLICT (info_hash) DO NOTHING",
        rusqlite::params![id.info_hash(), added_at, mode == StartMode::Paused],
    )?;
    Ok(changed > 0)
}

fn insert_pending_magnet(
    connection: &Connection,
    magnet: &Magnet,
    save_path: &str,
    start_mode: StartMode,
) -> rusqlite::Result<bool> {
    let changed = connection.execute(
        "INSERT INTO pending_magnet (torrent_id, uri, save_path, paused) \
         SELECT id, ?2, ?3, ?4 FROM torrent WHERE info_hash = ?1 \
         ON CONFLICT (torrent_id) DO NOTHING",
        rusqlite::params![
            magnet.id().info_hash(),
            magnet.uri(),
            save_path,
            start_mode == StartMode::Paused
        ],
    )?;
    Ok(changed > 0)
}

fn migrate(connection: &mut Connection, path: &Path) -> Result<(), DatabaseError> {
    let sqlite = |source| DatabaseError::Sqlite {
        path: path.to_owned(),
        source,
    };
    let version: u32 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(sqlite)?;
    let pending = usize::try_from(version)
        .ok()
        .and_then(|version| MIGRATIONS.get(version..))
        .ok_or(DatabaseError::TooNew {
            path: path.to_owned(),
            found: version,
            supported: MIGRATIONS.len(),
        })?;
    for (applied, sql) in (version + 1..).zip(pending) {
        // One transaction per migration: a failure leaves the previous version intact.
        let transaction = connection.transaction().map_err(sqlite)?;
        transaction.execute_batch(sql).map_err(sqlite)?;
        transaction
            .pragma_update(None, "user_version", applied)
            .map_err(sqlite)?;
        transaction.commit().map_err(sqlite)?;
    }
    Ok(())
}
