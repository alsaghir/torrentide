//! The actor that owns the engine and the [`Client`] used to reach it.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
    time::{self, Instant, MissedTickBehavior},
};

use crate::{
    AddOptions, AddSource, Database, DatabaseError, Engine, EngineError, Peer, PeerAddr, QueueMove,
    RemoveMode, Settings, ShareRatio, StartMode, TorrentFile, TorrentId, TorrentInfo,
    TorrentOverrides, TorrentProgress, TorrentRecord, TorrentState, TorrentStatus, Tracker, Url,
    error_chain,
    overrides::Effective,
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
    Details {
        id: TorrentId,
        reply: Reply<TorrentDetails>,
    },
    SetOverrides {
        id: TorrentId,
        overrides: TorrentOverrides,
        reply: Reply<()>,
    },
    SetFileWanted {
        id: TorrentId,
        index: usize,
        wanted: bool,
        reply: Reply<()>,
    },
    SetFilesWanted {
        id: TorrentId,
        updates: Vec<(usize, bool)>,
        reply: Reply<()>,
    },
    SetFileDownloadFirst {
        id: TorrentId,
        index: usize,
        first: bool,
        reply: Reply<()>,
    },
    SetFilePriorities {
        id: TorrentId,
        priorities: Vec<(usize, i32)>,
        reply: Reply<()>,
    },
    SetTrackers {
        id: TorrentId,
        trackers: Vec<Url>,
        reply: Reply<()>,
    },
    Reannounce {
        id: TorrentId,
        tracker: Option<Url>,
        reply: Reply<()>,
    },
    Recheck {
        id: TorrentId,
        reply: Reply<()>,
    },
    MoveData {
        id: TorrentId,
        destination: PathBuf,
        reply: Reply<()>,
    },
    AddPeers {
        id: TorrentId,
        peers: Vec<PeerAddr>,
        reply: Reply<usize>,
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
    /// Unix time in seconds when the torrent was added.
    pub added_at: i64,
    /// Unix time in seconds when the torrent completed, if ever.
    pub completed_at: Option<i64>,
}

/// What the client knows about one torrent beyond its [`Torrent`] row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentDetails {
    /// The torrent's own settings.
    pub overrides: TorrentOverrides,
    /// Static metadata and storage location.
    pub info: TorrentInfo,
    /// Unix time in seconds when the torrent was added.
    pub added_at: i64,
    /// Unix time in seconds when the torrent completed, if ever.
    pub completed_at: Option<i64>,
    /// Whether the torrent is private, so it never uses the DHT.
    pub private: bool,
    /// The torrent's files in metadata order; empty until its metadata is known.
    pub files: Vec<TorrentFile>,
    /// The peers it is connected to.
    pub peers: Vec<Peer>,
    /// Its own trackers sorted by URL; empty until its metadata is known.
    pub trackers: Vec<Tracker>,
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
        let overrides = database.torrent_overrides()?;
        let download_first = database.download_first_files()?;
        // Magnets still waiting for metadata are new: the download-first extensions apply.
        let new_torrents = database
            .pending_magnets()?
            .into_iter()
            .map(|magnet| magnet.id)
            .collect();
        let (finished, completions) = broadcast::channel(FINISHED_CAPACITY);
        let mut actor = Actor {
            engine,
            database,
            totals,
            settings: settings.clone(),
            overrides,
            applied: HashMap::new(),
            download_first,
            file_priorities: HashMap::new(),
            new_torrents,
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

    /// The torrent's own settings, files and peers.
    ///
    /// # Errors
    ///
    /// [`ClientError::Engine`] with the engine's error, unchanged.
    /// [`ClientError::Stopped`] if the actor has stopped without answering.
    pub async fn details(&self, id: TorrentId) -> Result<TorrentDetails, ClientError> {
        self.request(|reply| Request::Details { id, reply }).await
    }

    /// Saves a torrent's own settings and applies them; they last until the torrent is
    /// removed. A torrent whose metadata is still pending gets them once it arrives.
    ///
    /// # Errors
    ///
    /// [`ClientError::Engine`] if the engine does not have the torrent or cannot apply them.
    /// [`ClientError::Database`] if they cannot be saved; the engine is not changed.
    /// [`ClientError::Stopped`] if the actor has stopped without answering.
    pub async fn set_overrides(
        &self,
        id: TorrentId,
        overrides: TorrentOverrides,
    ) -> Result<(), ClientError> {
        self.request(|reply| Request::SetOverrides {
            id,
            overrides,
            reply,
        })
        .await
    }

    /// Starts or stops downloading one file of a torrent, keeping the other files' choice.
    ///
    /// # Errors
    ///
    /// [`ClientError::Engine`] with the engine's error, unchanged.
    /// [`ClientError::Stopped`] if the actor has stopped without answering.
    pub async fn set_file_wanted(
        &self,
        id: TorrentId,
        index: usize,
        wanted: bool,
    ) -> Result<(), ClientError> {
        self.request(|reply| Request::SetFileWanted {
            id,
            index,
            wanted,
            reply,
        })
        .await
    }

    /// Starts or stops downloading multiple files of a torrent in one update.
    ///
    /// # Errors
    ///
    /// [`ClientError::Engine`] with the engine's error, unchanged.
    /// [`ClientError::Stopped`] if the actor has stopped without answering.
    pub async fn set_files_wanted(
        &self,
        id: TorrentId,
        updates: Vec<(usize, bool)>,
    ) -> Result<(), ClientError> {
        self.request(|reply| Request::SetFilesWanted { id, updates, reply })
            .await
    }

    /// Updates numeric priorities for selected files of a torrent, ordering engine piece selection
    /// from highest priority to lowest.
    ///
    /// # Errors
    ///
    /// [`ClientError::Engine`] with the engine's error, unchanged.
    /// [`ClientError::Stopped`] if the actor has stopped without answering.
    pub async fn set_file_priorities(
        &self,
        id: TorrentId,
        priorities: Vec<(usize, i32)>,
    ) -> Result<(), ClientError> {
        self.request(|reply| Request::SetFilePriorities {
            id,
            priorities,
            reply,
        })
        .await
    }

    /// Puts one file of a torrent before or among its other files in download order, keeping
    /// the other files' choice; the choice lasts until the torrent is removed.
    ///
    /// # Errors
    ///
    /// [`ClientError::Engine`] with the engine's error, unchanged.
    /// [`ClientError::Database`] if the choice cannot be saved; the engine has it until it
    /// restarts.
    /// [`ClientError::Stopped`] if the actor has stopped without answering.
    pub async fn set_file_download_first(
        &self,
        id: TorrentId,
        index: usize,
        first: bool,
    ) -> Result<(), ClientError> {
        self.request(|reply| Request::SetFileDownloadFirst {
            id,
            index,
            first,
            reply,
        })
        .await
    }

    /// Replaces a torrent's own trackers; the engine keeps them across restarts.
    ///
    /// # Errors
    ///
    /// [`ClientError::Engine`] with the engine's error, unchanged.
    /// [`ClientError::Stopped`] if the actor has stopped without answering.
    pub async fn set_trackers(&self, id: TorrentId, trackers: Vec<Url>) -> Result<(), ClientError> {
        self.request(|reply| Request::SetTrackers {
            id,
            trackers,
            reply,
        })
        .await
    }

    /// Wakes the announcer for `tracker`, or every tracker if `None`, to announce now.
    ///
    /// # Errors
    ///
    /// [`ClientError::Engine`] with the engine's error, unchanged.
    /// [`ClientError::Stopped`] if the actor has stopped without answering.
    pub async fn reannounce(&self, id: TorrentId, tracker: Option<Url>) -> Result<(), ClientError> {
        self.request(|reply| Request::Reannounce { id, tracker, reply })
            .await
    }

    /// Re-verifies every piece of a torrent's local files against its metadata hashes.
    ///
    /// # Errors
    ///
    /// [`ClientError::Engine`] with the engine's error, unchanged.
    /// [`ClientError::Stopped`] if the actor has stopped without answering.
    pub async fn recheck(&self, id: TorrentId) -> Result<(), ClientError> {
        self.request(|reply| Request::Recheck { id, reply }).await
    }

    /// Moves a torrent's downloaded files to `destination`, stopping it while files move and
    /// resuming it afterward if it was running.
    ///
    /// # Errors
    ///
    /// [`ClientError::Engine`] with the engine's error, unchanged.
    /// [`ClientError::Stopped`] if the actor has stopped without answering.
    pub async fn move_data(&self, id: TorrentId, destination: PathBuf) -> Result<(), ClientError> {
        self.request(|reply| Request::MoveData {
            id,
            destination,
            reply,
        })
        .await
    }

    /// Queues manual endpoints for a live torrent and returns how many were new.
    ///
    /// # Errors
    ///
    /// Returns the engine's error or [`ClientError::Stopped`] if the actor has stopped.
    pub async fn add_peers(
        &self,
        id: TorrentId,
        peers: Vec<PeerAddr>,
    ) -> Result<usize, ClientError> {
        self.request(|reply| Request::AddPeers { id, peers, reply })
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
    engine: E,
    database: Database,
    totals: Totals,
    settings: Settings,
    overrides: HashMap<TorrentId, TorrentOverrides>,
    /// What the engine last accepted for each torrent, so unchanged values are not resent.
    applied: HashMap<TorrentId, Effective>,
    download_first: HashMap<TorrentId, BTreeSet<usize>>,
    file_priorities: HashMap<TorrentId, HashMap<usize, i32>>,
    /// Torrents added in this run whose download-first files come from the extension setting
    /// once their metadata is known.
    new_torrents: HashSet<TorrentId>,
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
                let result = self.add_torrent(source, options).await;
                respond(reply, result, self.refresh(snapshot).await);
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
            Request::Remove { id, mode, reply } => (reply, self.remove(id, mode).await),
            Request::Apply { settings, reply } => (reply, self.apply_settings(*settings).await),
            Request::Details { id, reply } => {
                // Reading details changes nothing to publish; the caller may have stopped waiting.
                let _ = reply.send(self.details(id).map_err(Into::into));
                return;
            }
            Request::SetOverrides {
                id,
                overrides,
                reply,
            } => (reply, self.set_overrides(id, overrides).await),
            Request::SetFileWanted {
                id,
                index,
                wanted,
                reply,
            } => (
                reply,
                set_file_wanted(&self.engine, id, index, wanted)
                    .await
                    .map_err(Into::into),
            ),
            Request::SetFilesWanted { id, updates, reply } => (
                reply,
                set_files_wanted(&self.engine, id, &updates)
                    .await
                    .map_err(Into::into),
            ),
            Request::SetFileDownloadFirst {
                id,
                index,
                first,
                reply,
            } => (reply, self.set_file_download_first(id, index, first)),
            Request::SetFilePriorities {
                id,
                priorities,
                reply,
            } => (reply, self.set_file_priorities(id, &priorities)),
            Request::SetTrackers {
                id,
                trackers,
                reply,
            } => (
                reply,
                self.engine
                    .set_trackers(id, &trackers)
                    .await
                    .map_err(Into::into),
            ),
            Request::Reannounce { id, tracker, reply } => {
                // Waking an announcer changes nothing immediately; the caller may have stopped waiting.
                let _ = reply.send(
                    self.engine
                        .reannounce(id, tracker.as_ref())
                        .map_err(Into::into),
                );
                return;
            }
            Request::Recheck { id, reply } => (reply, self.recheck(id).await),
            Request::MoveData {
                id,
                destination,
                reply,
            } => (reply, self.move_data(snapshot, id, &destination).await),
            Request::AddPeers { id, peers, reply } => {
                let result = self.engine.add_peers(id, &peers).map_err(Into::into);
                respond(reply, result, self.refresh(snapshot).await);
                return;
            }
        };
        respond(reply, result, self.refresh(snapshot).await);
    }

    async fn apply_settings(&mut self, settings: Settings) -> Result<(), ClientError> {
        self.settings = settings;
        // A restarted session forgets per-torrent limits, and global changes can
        // change every torrent's effective settings.
        self.applied.clear();
        apply(
            &mut self.engine,
            &mut self.database,
            &mut self.totals,
            &self.settings,
        )
        .await
    }

    async fn recheck(&mut self, id: TorrentId) -> Result<(), ClientError> {
        self.engine.recheck(id).await?;
        self.applied.remove(&id);
        Ok(())
    }

    async fn add_torrent(
        &mut self,
        source: AddSource,
        options: AddSelection,
    ) -> Result<TorrentId, ClientError> {
        let options = match options {
            AddSelection::Explicit(options) => options,
            AddSelection::Defaults(start_mode) => {
                let defaults = AddOptions::from(&self.settings.downloads);
                AddOptions {
                    start_mode: start_mode.unwrap_or(defaults.start_mode),
                    ..defaults
                }
            }
        };
        let result = add(&self.engine, &mut self.database, source, options).await;
        if let Ok(id) = result {
            self.new_torrents.insert(id);
        }
        result
    }

    async fn move_data(
        &mut self,
        snapshot: &watch::Sender<Vec<Torrent>>,
        id: TorrentId,
        destination: &std::path::Path,
    ) -> Result<(), ClientError> {
        snapshot.send_modify(|torrents| {
            if let Some(torrent) = torrents.iter_mut().find(|t| t.status.id == id) {
                torrent.status.state = TorrentState::Moving;
                torrent.status.download_rate = 0;
                torrent.status.upload_rate = 0;
            }
        });
        self.engine.move_data(id, destination).await?;
        self.applied.remove(&id);
        Ok(())
    }

    fn status(&self, id: TorrentId) -> Option<TorrentStatus> {
        self.engine
            .snapshot()
            .into_iter()
            .find(|status| status.id == id)
    }

    /// Gives a torrent the engine has a row; returns whether it had none.
    fn ensure_row(&self, status: &TorrentStatus) -> Result<bool, DatabaseError> {
        self.database.insert_torrent(
            status.id,
            unix_now(),
            reconcile::start_mode(&self.engine, status),
        )
    }

    fn effective(&self, id: TorrentId) -> Effective {
        self.overrides.get(&id).map_or_else(
            || TorrentOverrides::default().effective(&self.settings),
            |overrides| overrides.effective(&self.settings),
        )
    }

    async fn set_intent(&mut self, id: TorrentId, intent: Intent) -> Result<(), ClientError> {
        let Some(status) = self.status(id) else {
            // Let the engine distinguish a missing torrent from an unavailable session.
            return if intent == Intent::Stopped {
                self.engine.pause(id).await.map_err(Into::into)
            } else {
                self.engine.resume(id).await.map_err(Into::into)
            };
        };
        self.ensure_row(&status)?;
        self.database.set_intent(id, intent)?;
        if intent != Intent::Stopped && matches!(status.state, TorrentState::Failed(_)) {
            self.retries.insert(id);
        } else {
            self.retries.remove(&id);
        }
        Ok(())
    }

    async fn remove(&mut self, id: TorrentId, mode: RemoveMode) -> Result<(), ClientError> {
        self.retries.remove(&id);
        self.engine.remove(id, mode).await?;
        self.totals.0.remove(&id);
        self.overrides.remove(&id);
        self.applied.remove(&id);
        self.download_first.remove(&id);
        self.file_priorities.remove(&id);
        self.new_torrents.remove(&id);
        // A missing row is fine: the row is gone either way, and its overrides with it.
        self.database.delete_torrent(id)?;
        Ok(())
    }

    fn details(&self, id: TorrentId) -> Result<TorrentDetails, EngineError> {
        let record = self
            .database
            .torrents()
            .ok()
            .and_then(|rows| rows.into_iter().find(|row| row.id == id));
        let priorities = self.file_priorities.get(&id);
        let mut files = self.engine.files(id)?;
        for file in &mut files {
            if let Some(&priority) = priorities.and_then(|map| map.get(&file.index)) {
                file.priority = priority;
            } else if file.download_first {
                file.priority = 1;
            }
        }
        Ok(TorrentDetails {
            overrides: self.overrides.get(&id).cloned().unwrap_or_default(),
            info: self.engine.info(id)?,
            added_at: record.as_ref().map_or(0, |row| row.added_at),
            completed_at: record.and_then(|row| row.completed_at),
            private: self.engine.is_private(id)?,
            files,
            peers: self.engine.peers(id)?,
            trackers: self.engine.trackers(id)?,
        })
    }

    async fn set_overrides(
        &mut self,
        id: TorrentId,
        overrides: TorrentOverrides,
    ) -> Result<(), ClientError> {
        let status = self.status(id).ok_or(EngineError::UnknownTorrent(id))?;
        self.ensure_row(&status)?;
        self.database.set_overrides(id, &overrides)?;
        if overrides == TorrentOverrides::default() {
            self.overrides.remove(&id);
        } else {
            self.overrides.insert(id, overrides);
        }
        match self.apply_overrides(id).await {
            // Refreshes apply them once the metadata arrives.
            Ok(()) | Err(ClientError::Engine(EngineError::MetadataPending(_))) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn set_file_download_first(
        &mut self,
        id: TorrentId,
        index: usize,
        first: bool,
    ) -> Result<(), ClientError> {
        let status = self.status(id).ok_or(EngineError::UnknownTorrent(id))?;
        self.ensure_row(&status)?;
        let mut files: BTreeSet<_> = self
            .engine
            .files(id)?
            .into_iter()
            .filter(|file| file.download_first)
            .map(|file| file.index)
            .collect();
        if first {
            files.insert(index);
        } else {
            files.remove(&index);
        }
        self.choose_download_first(id, files)
    }

    fn set_file_priorities(
        &mut self,
        id: TorrentId,
        updates: &[(usize, i32)],
    ) -> Result<(), ClientError> {
        let status = self.status(id).ok_or(EngineError::UnknownTorrent(id))?;
        self.ensure_row(&status)?;
        let existing = self.engine.files(id)?;
        let entry = self.file_priorities.entry(id).or_default();
        for &(index, priority) in updates {
            if priority == 0 {
                entry.remove(&index);
            } else {
                entry.insert(index, priority);
            }
        }
        let mut ranked: Vec<(usize, i32)> = existing
            .iter()
            .map(|file| (file.index, entry.get(&file.index).copied().unwrap_or(0)))
            .collect();
        // Sort highest priority first, preserving file index order on ties.
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let has_nonzero = ranked.iter().any(|&(_, p)| p != 0);
        let ordered: Vec<usize> = if has_nonzero {
            ranked
                .iter()
                .filter(|&&(_, p)| p >= 0)
                .map(|&(index, _)| index)
                .collect()
        } else {
            Vec::new()
        };
        self.engine.set_file_order(id, &ordered)?;
        let preferred: BTreeSet<usize> = entry
            .iter()
            .filter_map(|(&index, &priority)| (priority > 0).then_some(index))
            .collect();
        self.database.set_download_first(id, &preferred)?;
        self.new_torrents.remove(&id);
        if preferred.is_empty() {
            self.download_first.remove(&id);
        } else {
            self.download_first.insert(id, preferred);
        }
        Ok(())
    }

    fn choose_download_first(
        &mut self,
        id: TorrentId,
        files: BTreeSet<usize>,
    ) -> Result<(), ClientError> {
        self.engine.set_download_first(id, &files)?;
        self.database.set_download_first(id, &files)?;
        self.new_torrents.remove(&id);
        if files.is_empty() {
            self.download_first.remove(&id);
        } else {
            self.download_first.insert(id, files);
        }
        Ok(())
    }

    /// Sends a torrent's download-first files to the engine; a new torrent's files are those
    /// with an extension from the setting.
    fn apply_download_first(&mut self, id: TorrentId) -> Result<(), ClientError> {
        if self.new_torrents.contains(&id) {
            let extensions = &self.settings.downloads.download_first;
            let files = self
                .engine
                .files(id)?
                .into_iter()
                .filter(|file| {
                    extensions
                        .iter()
                        .any(|extension| extension.matches(&file.path))
                })
                .map(|file| file.index)
                .collect();
            return self.choose_download_first(id, files);
        }
        if let Some(files) = self.download_first.get(&id) {
            self.engine.set_download_first(id, files)?;
        }
        Ok(())
    }

    /// Sends a torrent's effective limits and DHT choice to the engine unless it has them, and
    /// its download-first files the first time.
    async fn apply_overrides(&mut self, id: TorrentId) -> Result<(), ClientError> {
        let effective = self.effective(id);
        let applied = self.applied.get(&id);
        let first_time = applied.is_none();
        if applied.is_none_or(|applied| applied.speed != effective.speed) {
            self.engine.set_torrent_limits(id, &effective.speed)?;
        }
        if applied.is_none_or(|applied| applied.dht != effective.dht) {
            self.engine.set_torrent_dht(id, effective.dht).await?;
        }
        if first_time {
            self.apply_download_first(id)?;
        }
        self.applied.insert(id, effective);
        Ok(())
    }

    /// Applies overrides to torrents that are new, restarted or whose metadata just arrived;
    /// failures are retried on the next refresh.
    async fn enforce_overrides(&mut self, current: &HashMap<TorrentId, TorrentStatus>) {
        for &id in current.keys() {
            match self.apply_overrides(id).await {
                Ok(()) | Err(ClientError::Engine(EngineError::MetadataPending(_))) => {}
                Err(error) => {
                    tracing::warn!(torrent = %id, error = %error_chain(&error), "cannot apply torrent settings");
                }
            }
        }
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
                inserted |= self.ensure_row(&status)?;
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
            let goals = self.effective(row.id).seeding;
            let counter = self
                .totals
                .0
                .get_mut(&row.id)
                .expect("current statuses are sampled");
            let progress = counter.progress();
            if seeding::goal_reached(
                &goals,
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
        self.enforce_overrides(&current).await;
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
            &self.settings.queue,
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
                    added_at: row.added_at,
                    completed_at: row.completed_at,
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

async fn set_file_wanted(
    engine: &impl Engine,
    id: TorrentId,
    index: usize,
    wanted: bool,
) -> Result<(), EngineError> {
    set_files_wanted(engine, id, &[(index, wanted)]).await
}

async fn set_files_wanted(
    engine: &impl Engine,
    id: TorrentId,
    updates: &[(usize, bool)],
) -> Result<(), EngineError> {
    let mut selection: HashSet<_> = engine
        .files(id)?
        .into_iter()
        .filter(|file| file.wanted)
        .map(|file| file.index)
        .collect();
    for &(index, wanted) in updates {
        if wanted {
            selection.insert(index);
        } else {
            selection.remove(&index);
        }
    }
    engine.set_wanted_files(id, &selection).await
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
