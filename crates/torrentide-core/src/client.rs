//! The actor that owns the engine and the [`Client`] used to reach it.

use std::{
    collections::HashMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::{self, Instant, MissedTickBehavior},
};

use crate::{
    AddOptions, AddSource, Database, DatabaseError, Engine, EngineError, RemoveMode, TorrentId,
    TorrentStatus, error_chain, reconcile,
};

/// Commands are rare; the bound only keeps a stalled actor from queueing without limit.
const COMMAND_CAPACITY: usize = 32;

/// Bounds the upload accounting a crash can lose to a minute between successful saves.
const SAVE_INTERVAL: Duration = Duration::from_secs(60);

const ACTOR_PANICKED: &str = "the client actor panicked";

type Reply<T> = oneshot::Sender<Result<T, ClientError>>;

/// Why a [`Client`] request failed.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error(transparent)]
    Database(#[from] DatabaseError),
    /// The client actor has stopped, for example after shutdown.
    #[error("the torrent client has stopped")]
    Stopped,
}

#[derive(Debug)]
enum Command {
    Engine(Request),
    Shutdown,
}

/// A call forwarded to the engine, with the channel its result goes back on.
#[derive(Debug)]
enum Request {
    Add {
        source: AddSource,
        options: AddOptions,
        reply: Reply<TorrentId>,
    },
    Pause {
        id: TorrentId,
        reply: Reply<()>,
    },
    Resume {
        id: TorrentId,
        reply: Reply<()>,
    },
    Remove {
        id: TorrentId,
        mode: RemoveMode,
        reply: Reply<()>,
    },
}

/// A torrent's engine status and lifetime upload total as last published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Torrent {
    /// The latest status reported by the engine.
    pub status: TorrentStatus,
    /// Lifetime bytes uploaded, across pauses and restarts.
    pub uploaded: u64,
}

#[derive(Default)]
struct Counter {
    base: u64,
    last_session: u64,
    saved: u64,
}

impl Counter {
    fn total(&self) -> u64 {
        self.base.saturating_add(self.last_session)
    }
}

struct Uploads(HashMap<TorrentId, Counter>);

impl Uploads {
    fn load(database: &Database) -> Result<Self, DatabaseError> {
        let counters = database.torrents()?.into_iter().map(|record| {
            (
                record.id,
                Counter {
                    base: record.uploaded,
                    saved: record.uploaded,
                    last_session: 0,
                },
            )
        });
        Ok(Self(counters.collect()))
    }

    fn observe(&mut self, status: &TorrentStatus) -> u64 {
        let counter = self.0.entry(status.id).or_default();
        if status.session_uploaded < counter.last_session {
            counter.base = counter.total();
        }
        counter.last_session = status.session_uploaded;
        counter.total()
    }

    fn sample(&mut self, engine: &impl Engine) {
        for status in engine.snapshot() {
            self.observe(&status);
        }
    }

    fn snapshot(&mut self, engine: &impl Engine) -> Vec<Torrent> {
        engine
            .snapshot()
            .into_iter()
            .map(|status| Torrent {
                uploaded: self.observe(&status),
                status,
            })
            .collect()
    }

    fn save(&mut self, engine: &impl Engine, database: &mut Database) {
        self.sample(engine);
        let mut changed = self
            .0
            .iter()
            .filter_map(|(&id, counter)| {
                let total = counter.total();
                (total != counter.saved).then_some((id, total))
            })
            .peekable();
        if changed.peek().is_none() {
            return;
        }
        if let Err(error) = database.set_uploaded(changed) {
            // Keep the totals dirty for retry; a failed write must not stop the engine.
            tracing::warn!(error = %error_chain(&error), "cannot save upload totals");
            return;
        }
        for counter in self.0.values_mut() {
            counter.saved = counter.total();
        }
    }
}

/// Owns the client actor and can stop it to recover the engine.
///
/// The actor runs the engine on its own task, keeps the database in step with it and
/// publishes its torrents.
///
/// Magnet adds save the URI with the torrent row because the engine cannot restore magnets
/// whose metadata has not arrived yet. Startup restores those magnets before deleting rows
/// for torrents the engine does not have.
#[derive(Debug)]
pub struct ClientHandle<E> {
    client: Client,
    actor: JoinHandle<E>,
}

impl<E: Engine> ClientHandle<E> {
    /// Restores pending magnets, reconciles the database, and starts the actor.
    ///
    /// The actor polls the engine every `tick` and publishes its torrents when they change.
    ///
    /// # Errors
    ///
    /// [`DatabaseError`] if loading pending magnets or upload totals, or reconciling the
    /// database, fails; the actor is not started.
    ///
    /// # Panics
    ///
    /// If called outside a tokio runtime.
    pub async fn spawn(
        engine: E,
        mut database: Database,
        tick: Duration,
    ) -> Result<Self, DatabaseError> {
        reconcile::restore_magnets(&engine, &mut database).await?;
        reconcile(&engine, &database, unix_now())?;
        let mut uploads = Uploads::load(&database)?;
        let (commands, receiver) = mpsc::channel(COMMAND_CAPACITY);
        let (publisher, snapshot) = watch::channel(uploads.snapshot(&engine));
        let actor = tokio::spawn(run(engine, database, tick, receiver, publisher, uploads));
        Ok(Self {
            client: Client { commands, snapshot },
            actor,
        })
    }

    /// Returns the client for sending requests and watching snapshots.
    #[must_use]
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Stops the actor and returns the engine, so the caller can shut the engine down. The
    /// actor attempts to save outstanding upload totals before closing the database.
    ///
    /// # Panics
    ///
    /// If the actor panicked.
    pub async fn shutdown(self) -> E {
        // Sending fails only if the actor has ended already; joining it reports why.
        let _ = self.client.commands.send(Command::Shutdown).await;
        self.actor.await.expect(ACTOR_PANICKED)
    }
}

/// A cloneable handle for sending requests to the client actor and watching its snapshots.
#[derive(Clone, Debug)]
pub struct Client {
    commands: mpsc::Sender<Command>,
    snapshot: watch::Receiver<Vec<Torrent>>,
}

impl Client {
    /// The engine's torrents as last published; `changed()` wakes only when they differ.
    #[must_use]
    pub fn snapshot(&self) -> watch::Receiver<Vec<Torrent>> {
        self.snapshot.clone()
    }

    /// Adds a torrent through [`Engine::add`] after giving it a row; on success the snapshot
    /// already includes it.
    ///
    /// # Errors
    ///
    /// [`ClientError::Database`] if the row cannot be written; the engine is not called.
    /// [`ClientError::Engine`] if a magnet's save path is not UTF-8 or the engine rejects the add.
    /// [`ClientError::Stopped`] if the actor has stopped without answering.
    pub async fn add(
        &self,
        source: AddSource,
        options: AddOptions,
    ) -> Result<TorrentId, ClientError> {
        self.request(|reply| Request::Add {
            source,
            options,
            reply,
        })
        .await
    }

    /// Pauses a torrent through [`Engine::pause`]; on success the snapshot already shows it.
    ///
    /// # Errors
    ///
    /// [`ClientError::Engine`] with the engine's error, unchanged.
    /// [`ClientError::Stopped`] if the actor has stopped without answering.
    pub async fn pause(&self, id: TorrentId) -> Result<(), ClientError> {
        self.request(|reply| Request::Pause { id, reply }).await
    }

    /// Resumes a torrent through [`Engine::resume`]; on success the snapshot already shows it.
    ///
    /// # Errors
    ///
    /// [`ClientError::Engine`] with the engine's error, unchanged.
    /// [`ClientError::Stopped`] if the actor has stopped without answering.
    pub async fn resume(&self, id: TorrentId) -> Result<(), ClientError> {
        self.request(|reply| Request::Resume { id, reply }).await
    }

    /// Removes a torrent through [`Engine::remove`], then its row; the snapshot no longer has
    /// it once the engine removed it.
    ///
    /// # Errors
    ///
    /// [`ClientError::Engine`] with the engine's error, unchanged; the row is kept.
    /// [`ClientError::Database`] if the row cannot be deleted. The torrent is removed already,
    /// but a saved pending magnet could still be restored at the next startup.
    /// [`ClientError::Stopped`] if the actor has stopped without answering.
    pub async fn remove(&self, id: TorrentId, mode: RemoveMode) -> Result<(), ClientError> {
        self.request(|reply| Request::Remove { id, mode, reply })
            .await
    }

    async fn request<T>(
        &self,
        request: impl FnOnce(Reply<T>) -> Request,
    ) -> Result<T, ClientError> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command::Engine(request(reply)))
            .await
            .map_err(|_closed| ClientError::Stopped)?;
        result.await.map_err(|_closed| ClientError::Stopped)?
    }
}

async fn run<E: Engine>(
    engine: E,
    mut database: Database,
    tick: Duration,
    mut commands: mpsc::Receiver<Command>,
    snapshot: watch::Sender<Vec<Torrent>>,
    mut uploads: Uploads,
) -> E {
    // `spawn` published the first snapshot, so the first poll is one tick away.
    let mut interval = time::interval_at(Instant::now() + tick, tick);
    // After a stall, poll once and carry on rather than catching up with a burst of polls.
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut saves = time::interval_at(Instant::now() + SAVE_INTERVAL, SAVE_INTERVAL);
    saves.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(Command::Engine(request)) => {
                    execute(&engine, &mut database, &snapshot, &mut uploads, request).await;
                }
                Some(Command::Shutdown) | None => break,
            },
            _ = interval.tick() => publish_if_changed(&snapshot, uploads.snapshot(&engine)),
            _ = saves.tick() => uploads.save(&engine, &mut database),
        }
    }
    uploads.save(&engine, &mut database);
    engine
}

/// Engine calls run one at a time, so a slow call delays the polls queued behind it.
///
/// `database` is `&mut` because `Database` is not `Sync`: a shared reference held across an
/// `.await` would make the actor's future non-`Send`. The short SQLite operations run inline
/// instead of on a blocking thread.
async fn execute<E: Engine>(
    engine: &E,
    database: &mut Database,
    snapshot: &watch::Sender<Vec<Torrent>>,
    uploads: &mut Uploads,
    request: Request,
) {
    // The engine can discard uploads made since the last poll when a torrent stops.
    if matches!(request, Request::Pause { .. } | Request::Remove { .. }) {
        uploads.sample(engine);
    }
    match request {
        Request::Add {
            source,
            options,
            reply,
        } => respond(
            engine,
            snapshot,
            uploads,
            reply,
            add(engine, database, source, options).await,
        ),
        Request::Pause { id, reply } => {
            let result = engine.pause(id).await;
            if result.is_ok() {
                save_paused(database, id, true);
            }
            respond(engine, snapshot, uploads, reply, result.map_err(Into::into));
        }
        Request::Resume { id, reply } => {
            let result = engine.resume(id).await;
            if result.is_ok() {
                save_paused(database, id, false);
            }
            respond(engine, snapshot, uploads, reply, result.map_err(Into::into));
        }
        Request::Remove { id, mode, reply } => {
            let result = remove(engine, database, uploads, id, mode).await;
            respond(engine, snapshot, uploads, reply, result);
        }
    }
}

async fn add<E: Engine>(
    engine: &E,
    database: &mut Database,
    source: AddSource,
    options: AddOptions,
) -> Result<TorrentId, ClientError> {
    let (id, inserted) = match &source {
        AddSource::TorrentFile(_) => {
            let id = engine.torrent_id(&source)?;
            (id, database.insert_torrent(id, unix_now())?)
        }
        AddSource::Magnet(magnet) => {
            let save_path = options.save_path.to_str().ok_or_else(|| {
                EngineError::Backend(
                    format!(
                        "a pending magnet needs a UTF-8 save path: {}",
                        options.save_path.display()
                    )
                    .into(),
                )
            })?;
            let inserted = database.insert_magnet_torrent(
                magnet,
                unix_now(),
                save_path,
                options.start_paused,
            )?;
            (magnet.id(), inserted)
        }
    };
    match engine.add(source, options).await {
        Ok(id) => Ok(id),
        Err(error) => {
            // On `AlreadyAdded` the row belongs to the torrent the engine has.
            if inserted
                && !matches!(error, EngineError::AlreadyAdded(_))
                && let Err(cleanup) = database.delete_torrent(id)
            {
                tracing::warn!(torrent = %id, error = %error_chain(&cleanup), "cannot clean up after failed add");
            }
            Err(error.into())
        }
    }
}

fn save_paused(database: &Database, id: TorrentId, paused: bool) {
    if let Err(error) = database.set_pending_magnet_paused(id, paused) {
        // The engine state already changed; only the next restart is affected.
        tracing::warn!(torrent = %id, error = %error_chain(&error), "cannot save pending magnet's paused state");
    }
}

async fn remove<E: Engine>(
    engine: &E,
    database: &mut Database,
    uploads: &mut Uploads,
    id: TorrentId,
    mode: RemoveMode,
) -> Result<(), ClientError> {
    engine.remove(id, mode).await?;
    uploads.0.remove(&id);
    // A missing row is fine: the row is gone either way.
    database.delete_torrent(id)?;
    Ok(())
}

/// Publishes before replying, so a caller sees its effect when the reply arrives. Failed calls
/// publish too: a remove whose row delete failed has still changed the engine.
fn respond<E: Engine, T>(
    engine: &E,
    snapshot: &watch::Sender<Vec<Torrent>>,
    uploads: &mut Uploads,
    reply: Reply<T>,
    result: Result<T, ClientError>,
) {
    publish_if_changed(snapshot, uploads.snapshot(engine));
    // The caller may have stopped waiting; the call is done either way.
    let _ = reply.send(result);
}

/// Unix time in seconds.
fn unix_now() -> i64 {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the system clock is after 1970");
    i64::try_from(since_epoch.as_secs()).expect("Unix seconds fit in i64")
}

/// Publishing an equal list would wake every receiver for nothing.
fn publish_if_changed(snapshot: &watch::Sender<Vec<Torrent>>, current: Vec<Torrent>) {
    snapshot.send_if_modified(|published| {
        let changed = *published != current;
        if changed {
            *published = current;
        }
        changed
    });
}
