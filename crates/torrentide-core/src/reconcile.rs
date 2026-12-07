//! Brings the database rows in line with the torrents the engine restored.

use std::collections::{HashMap, HashSet};

use crate::{
    AddOptions, AddSource, Database, DatabaseError, Engine, Magnet, StartMode, TorrentId,
    TorrentState, TorrentStatus, error_chain,
};

pub(crate) async fn restore_magnets(
    engine: &impl Engine,
    database: &mut Database,
) -> Result<(), DatabaseError> {
    let pending = database.pending_magnets()?;
    if pending.is_empty() {
        return Ok(());
    }

    let restored: HashSet<_> = engine
        .snapshot()
        .into_iter()
        .map(|status| status.id)
        .collect();
    for row in pending {
        let id = row.id;
        if restored.contains(&id) {
            // The engine has persisted the metadata, so it no longer needs the URI.
            database.delete_pending_magnet(id)?;
            continue;
        }

        let magnet: Magnet = match row.uri.parse() {
            Ok(magnet) => magnet,
            Err(error) => {
                tracing::warn!(torrent = %id, error = %error_chain(&error), "cannot parse saved magnet");
                continue;
            }
        };
        if magnet.id() != id {
            tracing::warn!(torrent = %id, "saved magnet does not match the torrent's info hash");
            continue;
        }

        let options = AddOptions {
            save_path: row.save_path,
            create_subfolder: true,
            start_mode: if row.paused {
                StartMode::Paused
            } else {
                StartMode::Running
            },
        };
        if let Err(error) = engine.add(AddSource::Magnet(magnet), options).await {
            tracing::warn!(torrent = %id, error = %error_chain(&error), "cannot restore saved magnet");
        }
    }
    Ok(())
}

/// What [`reconcile`] changed in the database.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// Engine torrents that had no row, by info hash.
    pub inserted: Vec<TorrentId>,
    /// Rows whose torrent the engine no longer has.
    pub deleted: Vec<TorrentId>,
}

/// Gives every engine torrent exactly one row; the engine's list is the truth.
///
/// Run at startup, after restoring pending magnets and before any command: the engine does
/// not persist magnets without metadata, so reconciling first would delete those rows.
/// Missing rows are queued last, added at `now` (Unix seconds), in info hash order so the
/// result does not depend on the engine.
///
/// # Errors
///
/// [`DatabaseError`] if a row cannot be read or written. Changes made before the failure stay;
/// the next run finishes the rest.
pub fn reconcile(
    engine: &impl Engine,
    database: &Database,
    now: i64,
) -> Result<Reconciled, DatabaseError> {
    let statuses: HashMap<_, _> = engine
        .snapshot()
        .into_iter()
        .map(|s| (s.id, start_mode(engine, &s)))
        .collect();
    let rows = database.torrents()?;
    let in_engine: HashSet<_> = statuses.keys().copied().collect();
    let in_database: HashSet<_> = rows.iter().map(|record| record.id).collect();

    let mut reconciled = Reconciled {
        inserted: in_engine.difference(&in_database).copied().collect(),
        deleted: in_database.difference(&in_engine).copied().collect(),
    };
    reconciled
        .inserted
        .sort_unstable_by_key(|id| id.info_hash());
    reconciled.deleted.sort_unstable_by_key(|id| id.info_hash());

    for &id in &reconciled.inserted {
        database.insert_torrent(id, now, statuses[&id])?;
    }
    for row in rows {
        if row.stopped.is_none()
            && let Some(&mode) = statuses.get(&row.id)
        {
            database.initialize_intent(row.id, mode)?;
        }
    }

    for &id in &reconciled.deleted {
        database.delete_torrent(id)?;
    }

    Ok(reconciled)
}

pub(crate) fn start_mode(engine: &impl Engine, status: &TorrentStatus) -> StartMode {
    if status.state == TorrentState::Paused
        || (status.state == TorrentState::Checking && engine.checking_paused(status.id))
    {
        StartMode::Paused
    } else {
        StartMode::Running
    }
}
