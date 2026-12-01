//! The actor that owns the engine and the [`Client`] used to reach it.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
    time::{self, Instant, MissedTickBehavior},
};

use crate::{
    AddOptions, AddSource, Database, DatabaseError, Engine, EngineError, Queue, QueueMove,
    RemoveMode, Seeding, Settings, ShareRatio, StartMode, TorrentId, TorrentProgress,
    TorrentRecord, TorrentState, TorrentStatus, error_chain,
    queue::{self, Decision, Intent, Kind},
    reconcile, seeding,
};

/// Commands are rare; the bound only keeps a stalled actor from queueing without limit.
const COMMAND_CAPACITY: usize = 32;

/// Buffers bursts of completions without blocking the actor on subscribers.
const FINISHED_CAPACITY: usize = 128;

/// Bounds how much progress a crash can lose between successful saves.
const SAVE_INTERVAL: Duration = Duration::from_secs(60);

const ACTOR_PANICKED: &str = "the client actor panicked";

type Reply<T> = oneshot::Sender<Result<T, ClientError>>;

/// Why a [`Client`] request failed.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The engine could not complete its part of the request.
    #[error(transparent)]
    Engine(#[from] EngineError),
    /// The database could not read or persist client state.
    #[error(transparent)]
    Database(#[from] DatabaseError),
    /// The client actor has stopped, for example after shutdown.
    #[error("the torrent client has stopped")]
    Stopped,
    /// The actor has no room to queue another request.
    #[error("the torrent client is busy")]
    Busy,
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
        options: AddSelection,
        reply: Reply<TorrentId>,
    },
    Intent {
        id: TorrentId,
        intent: Intent,
        reply: Reply<()>,
    },
    Move {
        ids: Vec<TorrentId>,
        movement: QueueMove,
        reply: Reply<()>,
    },
    Remove {
        id: TorrentId,
        mode: RemoveMode,
        reply: Reply<()>,
    },
    Apply {
        settings: Box<Settings>,
        reply: Reply<()>,
    },
}

#[derive(Debug)]
enum AddSelection {
    Explicit(AddOptions),
    Defaults(Option<StartMode>),
}

/// A torrent's engine status and lifetime seeding progress as last published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Torrent {
    /// The latest status reported by the engine.
    pub status: TorrentStatus,
    /// Lifetime bytes uploaded, across pauses and restarts.
    pub uploaded: u64,
    /// Lifetime uploaded bytes relative to wanted size, if it is nonzero.
    pub ratio: Option<ShareRatio>,
    /// Time spent running as a seed across engine sessions.
    pub seeding_time: Duration,
    /// Zero-based priority in the queue, lowest first.
    pub queue_position: u32,
}

#[derive(Default)]
struct Counter {
    base: u64,
    last_session: u64,
    saved: TorrentProgress,
    seeding_time: Duration,
    seeding_since: Option<Instant>,
}

impl Counter {
    fn total(&self) -> u64 {
        self.base.saturating_add(self.last_session)
    }

    fn progress(&self) -> TorrentProgress {
        TorrentProgress {
            uploaded: self.total(),
            seeding_time: self.seeding_time,
        }
    }
}

struct Totals(HashMap<TorrentId, Counter>);

impl Totals {
    fn load(database: &Database) -> Result<Self, DatabaseError> {
        let counters = database.torrents()?.into_iter().map(|record| {
            (
                record.id,
                Counter {
                    base: record.uploaded,
                    saved: TorrentProgress {
                        uploaded: record.uploaded,
                        seeding_time: record.seeding_time,
                    },
                    seeding_time: record.seeding_time,
                    last_session: 0,
                    seeding_since: None,
                },
            )
        });
        Ok(Self(counters.collect()))
    }

    fn observe(&mut self, status: &TorrentStatus, now: Instant) -> &mut Counter {
        let counter = self.0.entry(status.id).or_default();
        if status.session_uploaded < counter.last_session {
            counter.base = counter.total();
        }
        counter.last_session = status.session_uploaded;
        if is_seeding(status) {
            if let Some(previous) = counter.seeding_since.replace(now) {
                counter.seeding_time += now - previous;
            }
        } else {
            counter.seeding_since = None;
        }
        counter
    }

    fn sample(&mut self, engine: &impl Engine) {
        let now = Instant::now();
        for status in engine.snapshot() {
            self.observe(&status, now);
        }
    }

    fn save(&mut self, engine: &impl Engine, database: &mut Database) {
        self.sample(engine);
        let mut changed = self
            .0
            .iter()
            .filter_map(|(&id, counter)| {
                let progress = counter.progress();
                (progress != counter.saved).then_some((id, progress))
            })
            .peekable();
        if changed.peek().is_none() {
            return;
        }
        if let Err(error) = database.set_progress(changed) {
            // Keep the totals dirty for retry; a failed write must not stop the engine.
            tracing::warn!(error = %error_chain(&error), "cannot save torrent totals");
            return;
        }
        for counter in self.0.values_mut() {
            counter.saved = counter.progress();
        }
    }
}

fn is_seeding(status: &TorrentStatus) -> bool {
    status.state == TorrentState::Running && status.done >= status.size
}

/// A torrent that finished downloading during this client run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finished {
    /// The completed torrent's info hash.
    pub id: TorrentId,
    /// The completed torrent's name, or its info hash if unnamed.
    pub name: String,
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
    /// [`DatabaseError`] if loading pending magnets or progress totals, or reconciling the
    /// database, fails; the actor is not started.
    ///
    /// # Panics
    ///
    /// If called outside a tokio runtime.
    pub async fn spawn(
        engine: E,
        mut database: Database,
        tick: Duration,
        settings: &Settings,
    ) -> Result<Self, DatabaseError> {
        reconcile::restore_magnets(&engine, &mut database).await?;
        reconcile(&engine, &database, unix_now())?;
        let totals = Totals::load(&database)?;
        let (finished, completions) = broadcast::channel(FINISHED_CAPACITY);
        let mut actor = Actor {
            engine,
            database,
            totals,
            add_options: AddOptions::from(&settings.downloads),
            queue: settings.queue.clone(),
            seeding: settings.seeding.clone(),
            retries: HashSet::new(),
            finished,
        };
        let (commands, receiver) = mpsc::channel(COMMAND_CAPACITY);
        let (publisher, mut snapshot) = watch::channel(Vec::new());
        if let Err(error) = actor.refresh(&publisher).await {
            if let ClientError::Database(error) = error {
                return Err(error);
            }
            tracing::warn!(error = %error_chain(&error), "cannot apply initial queue");
        }
        snapshot.mark_unchanged();
        let actor = tokio::spawn(actor.run(tick, receiver, publisher));
        Ok(Self {
            client: Client {
                commands,
                snapshot,
                finished: completions,
            },
            actor,
        })
    }

    /// Returns the client for sending requests and watching snapshots.
    #[must_use]
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Stops the actor and returns the engine, so the caller can shut the engine down. The
    /// actor attempts to save outstanding progress before closing the database.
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
#[derive(Debug)]
pub struct Client {
    commands: mpsc::Sender<Command>,
    snapshot: watch::Receiver<Vec<Torrent>>,
    finished: broadcast::Receiver<Finished>,
}

impl Clone for Client {
    fn clone(&self) -> Self {
        Self {
            commands: self.commands.clone(),
            snapshot: self.snapshot.clone(),
            finished: self.finished(),
        }
    }
}

impl Client {
    /// The engine's torrents as last published; `changed()` wakes only when they differ.
    #[must_use]
    pub fn snapshot(&self) -> watch::Receiver<Vec<Torrent>> {
        self.snapshot.clone()
    }

    /// Subscribes to new download completions without replaying earlier ones.
    #[must_use]
    pub fn finished(&self) -> broadcast::Receiver<Finished> {
        self.finished.resubscribe()
    }

    /// Queues settings immediately and returns a future for the result.
    ///
    /// Queueing before returning lets synchronous callers preserve the order of saves.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Busy`] if the queue is full, [`ClientError::Stopped`] if
    /// the actor stops, or the error applying settings or restoring pending magnets.
    pub fn apply(
        &self,
        settings: Settings,
    ) -> impl Future<Output = Result<(), ClientError>> + Send + use<> {
        let (reply, result) = oneshot::channel();
        let queued = self.commands.try_send(Command::Engine(Request::Apply {
            settings: Box::new(settings),
            reply,
        }));
        async move {
            queued.map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => ClientError::Busy,
                mpsc::error::TrySendError::Closed(_) => ClientError::Stopped,
            })?;
            result.await.map_err(|_closed| ClientError::Stopped)?
        }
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
            options: AddSelection::Explicit(options),
            reply,
        })
        .await
    }

    /// Adds using the running client's download settings, optionally overriding start mode.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::add`].
    pub async fn add_default(
        &self,
        source: AddSource,
        start_mode: Option<StartMode>,
    ) -> Result<TorrentId, ClientError> {
        self.request(|reply| Request::Add {
            source,
            options: AddSelection::Defaults(start_mode),
            reply,
        })
        .await
    }

    /// Stops a torrent and clears any force-start intent.
    ///
    /// # Errors
    ///
    /// [`ClientError::Engine`] with the engine's error, unchanged.
    /// [`ClientError::Stopped`] if the actor has stopped without answering.
    pub async fn pause(&self, id: TorrentId) -> Result<(), ClientError> {
        self.set_intent(id, Intent::Stopped).await
    }

    /// Starts a torrent normally, waiting for a queue slot if necessary.
    ///
    /// # Errors
    ///
    /// [`ClientError::Engine`] with the engine's error, unchanged.
    /// [`ClientError::Stopped`] if the actor has stopped without answering.
    pub async fn resume(&self, id: TorrentId) -> Result<(), ClientError> {
        self.set_intent(id, Intent::Started).await
    }

    /// Starts a torrent without counting it against queue limits.
    ///
    /// # Errors
    ///
    /// Returns any error writing intent or refreshing the queue.
    pub async fn force_start(&self, id: TorrentId) -> Result<(), ClientError> {
        self.set_intent(id, Intent::Forced).await
    }

    async fn set_intent(&self, id: TorrentId, intent: Intent) -> Result<(), ClientError> {
        self.request(|reply| Request::Intent { id, intent, reply })
            .await
    }

    /// Moves a selection in one transaction, preserving its relative order.
    ///
    /// # Errors
    ///
    /// Returns any error saving or applying the new queue order.
    pub async fn move_in_queue(
        &self,
        ids: &[TorrentId],
        movement: QueueMove,
    ) -> Result<(), ClientError> {
        self.request(|reply| Request::Move {
            ids: ids.to_vec(),
            movement,
            reply,
        })
        .await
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

struct Actor<E> {
    add_options: AddOptions,
    engine: E,
    database: Database,
    totals: Totals,
    queue: Queue,
    seeding: Seeding,
    retries: HashSet<TorrentId>,
    finished: broadcast::Sender<Finished>,
}

impl<E: Engine> Actor<E> {
    async fn run(
        mut self,
        tick: Duration,
        mut commands: mpsc::Receiver<Command>,
        snapshot: watch::Sender<Vec<Torrent>>,
    ) -> E {
        let mut interval = time::interval_at(Instant::now() + tick, tick);
        // After a stall, poll once and carry on rather than catching up with a burst of polls.
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut saves = time::interval_at(Instant::now() + SAVE_INTERVAL, SAVE_INTERVAL);
        saves.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(Command::Engine(request)) => self.execute(&snapshot, request).await,
                    Some(Command::Shutdown) | None => break,
                },
                _ = interval.tick() => {
                    if let Err(error) = self.refresh(&snapshot).await {
                        tracing::warn!(error = %error_chain(&error), "cannot refresh queue");
                    }
                }
                _ = saves.tick() => self.totals.save(&self.engine, &mut self.database),
            }
        }
        self.totals.save(&self.engine, &mut self.database);
        self.engine
    }

    async fn execute(&mut self, snapshot: &watch::Sender<Vec<Torrent>>, request: Request) {
        let (reply, result) = match request {
            Request::Add {
                source,
                options,
                reply,
            } => {
                let options = match options {
                    AddSelection::Explicit(options) => options,
                    AddSelection::Defaults(start_mode) => AddOptions {
                        save_path: self.add_options.save_path.clone(),
                        start_mode: start_mode.unwrap_or(self.add_options.start_mode),
                    },
                };
                let result = add(&self.engine, &mut self.database, source, options).await;
                let refreshed = self.refresh(snapshot).await;
                respond(reply, result, refreshed);
                return;
            }
            Request::Intent { id, intent, reply } => (reply, self.set_intent(id, intent).await),
            Request::Move {
                ids,
                movement,
                reply,
            } => (
                reply,
                self.database
                    .move_in_queue(&ids, movement)
                    .map_err(Into::into),
            ),
            Request::Remove { id, mode, reply } => {
                self.retries.remove(&id);
                (
                    reply,
                    remove(&self.engine, &mut self.database, &mut self.totals, id, mode).await,
                )
            }
            Request::Apply { settings, reply } => {
                self.add_options = AddOptions::from(&settings.downloads);
                self.queue = settings.queue.clone();
                self.seeding = settings.seeding.clone();
                (
                    reply,
                    apply(
                        &mut self.engine,
                        &mut self.database,
                        &mut self.totals,
                        &settings,
                    )
                    .await,
                )
            }
        };
        respond(reply, result, self.refresh(snapshot).await);
    }

    async fn set_intent(&mut self, id: TorrentId, intent: Intent) -> Result<(), ClientError> {
        let Some(status) = self
            .engine
            .snapshot()
            .into_iter()
            .find(|status| status.id == id)
        else {
            // Let the engine distinguish a missing torrent from an unavailable session.
            return if intent == Intent::Stopped {
                self.engine.pause(id).await.map_err(Into::into)
            } else {
                self.engine.resume(id).await.map_err(Into::into)
            };
        };
        self.database.insert_torrent(
            id,
            unix_now(),
            reconcile::start_mode(&self.engine, &status),
        )?;
        self.database.set_intent(id, intent)?;
        if intent != Intent::Stopped && matches!(status.state, TorrentState::Failed(_)) {
            self.retries.insert(id);
        } else {
            self.retries.remove(&id);
        }
        Ok(())
    }

    fn observe(
        &mut self,
        rows: &mut Vec<TorrentRecord>,
    ) -> Result<HashMap<TorrentId, TorrentStatus>, DatabaseError> {
        let known: HashSet<_> = rows.iter().map(|row| row.id).collect();
        let mut inserted = false;
        let mut current = HashMap::with_capacity(rows.len());
        let now = Instant::now();
        for status in self.engine.snapshot() {
            if !known.contains(&status.id) {
                inserted |= self.database.insert_torrent(
                    status.id,
                    unix_now(),
                    reconcile::start_mode(&self.engine, &status),
                )?;
            }
            self.totals.observe(&status, now);
            current.insert(status.id, status);
        }
        if inserted {
            *rows = self.database.torrents()?;
        }
        Ok(current)
    }

    fn enforce_goals(
        &mut self,
        rows: &mut [TorrentRecord],
        current: &HashMap<TorrentId, TorrentStatus>,
    ) -> Result<(), DatabaseError> {
        for row in rows {
            if row.intent() != Intent::Started || row.goal_reached {
                continue;
            }
            let Some(status) = current.get(&row.id).filter(|status| is_seeding(status)) else {
                continue;
            };
            let counter = self
                .totals
                .0
                .get_mut(&row.id)
                .expect("current statuses are sampled");
            let progress = counter.progress();
            if seeding::goal_reached(
                &self.seeding,
                ShareRatio::new(progress.uploaded, status.size),
                progress.seeding_time,
            ) {
                self.database.stop_at_goal(row.id, progress)?;
                counter.saved = progress;
                row.stopped = Some(true);
            }
        }
        Ok(())
    }

    fn record_completions(
        &self,
        rows: &[TorrentRecord],
        current: &HashMap<TorrentId, TorrentStatus>,
    ) -> Result<(), DatabaseError> {
        for row in rows {
            let Some(status) = current.get(&row.id) else {
                continue;
            };
            if row.completed_at.is_none()
                && matches!(status.state, TorrentState::Running | TorrentState::Paused)
                && status.size > 0
                && status.done >= status.size
            {
                self.database.complete(row.id, unix_now())?;
                // A local file check isn't a download, even if it verifies the entire torrent.
                if status.session_downloaded > 0 {
                    // Dropping all clients before the actor stops is harmless.
                    let _ = self.finished.send(Finished {
                        id: row.id,
                        name: status.name.clone().unwrap_or_else(|| row.id.to_string()),
                    });
                }
            }
        }
        Ok(())
    }

    async fn refresh(&mut self, snapshot: &watch::Sender<Vec<Torrent>>) -> Result<(), ClientError> {
        let mut rows = self.database.torrents()?;
        let current = self.observe(&mut rows)?;
        self.record_completions(&rows, &current)?;
        self.enforce_goals(&mut rows, &current)?;
        let inputs: Vec<_> = rows
            .iter()
            .filter_map(|row| {
                let status = current.get(&row.id)?;
                let mut kind = Kind::from(status);
                if kind == Kind::Failed && self.retries.contains(&row.id) {
                    kind = Kind::Download;
                }
                let paused = reconcile::start_mode(&self.engine, status) == StartMode::Paused;
                Some((row, kind, paused))
            })
            .collect();
        let decisions = queue::schedule(
            inputs.iter().map(|(row, kind, _)| (row.intent(), *kind)),
            &self.queue,
        );
        let mut error = None;
        // Release slots before starting their replacements, regardless of queue order.
        for ((row, kind, paused), decision) in inputs.iter().zip(&decisions) {
            if matches!(decision, Decision::Stop | Decision::Hold)
                && !paused
                && *kind != Kind::Failed
                && !self.retries.contains(&row.id)
                && let Err(failure) = self.engine.pause(row.id).await
            {
                error.get_or_insert(failure);
            }
        }
        for ((row, _, paused), decision) in inputs.iter().zip(&decisions) {
            if *decision == Decision::Run
                && (self.retries.remove(&row.id) || *paused)
                && let Err(failure) = self.engine.resume(row.id).await
            {
                error.get_or_insert(failure);
            }
        }
        let mut after: HashMap<_, _> = self
            .engine
            .snapshot()
            .into_iter()
            .map(|status| (status.id, status))
            .collect();
        let now = Instant::now();
        let published: Vec<_> = inputs
            .iter()
            .zip(decisions)
            .filter_map(|((row, _, _), decision)| {
                let mut status = after.remove(&row.id)?;
                let TorrentProgress {
                    uploaded,
                    seeding_time,
                } = self.totals.observe(&status, now).progress();
                if decision == Decision::Hold
                    && reconcile::start_mode(&self.engine, &status) == StartMode::Paused
                {
                    status.state = TorrentState::Queued;
                }
                Some(Torrent {
                    ratio: ShareRatio::new(uploaded, status.size),
                    status,
                    uploaded,
                    seeding_time,
                    queue_position: row.queue_position,
                })
            })
            .collect();
        publish_if_changed(snapshot, published);
        error.map_or(Ok(()), |error| Err(error.into()))
    }
}

async fn apply(
    engine: &mut impl Engine,
    database: &mut Database,
    totals: &mut Totals,
    settings: &Settings,
) -> Result<(), ClientError> {
    engine.set_rate_limits(&settings.speed)?;
    if !engine.needs_restart(settings) {
        return Ok(());
    }

    totals.sample(engine);
    // A replacement session may already have uploaded before its first snapshot.
    for counter in totals.0.values_mut() {
        counter.base = counter.total();
        counter.last_session = 0;
        counter.seeding_since = None;
    }
    let result = engine.reconfigure(settings).await;
    if !matches!(
        result,
        Err(EngineError::RestartFailed { .. } | EngineError::Stopped)
    ) && let Err(error) = reconcile::restore_magnets(engine, database).await
    {
        if result.is_ok() {
            return Err(error.into());
        }
        tracing::warn!(error = %error_chain(&error), "cannot restore pending magnets after rollback");
    }
    Ok(result?)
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
            (
                id,
                database.insert_torrent(id, unix_now(), options.start_mode)?,
            )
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
                options.start_mode,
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

async fn remove<E: Engine>(
    engine: &E,
    database: &mut Database,
    totals: &mut Totals,
    id: TorrentId,
    mode: RemoveMode,
) -> Result<(), ClientError> {
    engine.remove(id, mode).await?;
    totals.0.remove(&id);
    // A missing row is fine: the row is gone either way.
    database.delete_torrent(id)?;
    Ok(())
}

/// Publishes before replying, so a caller sees its effect when the reply arrives. Failed calls
/// publish too: a remove whose row delete failed has still changed the engine.
fn respond<T>(reply: Reply<T>, result: Result<T, ClientError>, refreshed: Result<(), ClientError>) {
    if result.is_err()
        && let Err(error) = &refreshed
    {
        tracing::warn!(error = %error_chain(error), "cannot refresh queue after failed request");
    }
    // The caller may have stopped waiting; the call is done either way.
    let _ = reply.send(result.and_then(|value| refreshed.map(|()| value)));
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
