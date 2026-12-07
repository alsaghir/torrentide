//! Composes the desktop window, client and engine.

use std::{
    cell::RefCell,
    fmt, io,
    path::PathBuf,
    pin::Pin,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::runtime::{Builder, Handle, Runtime};
use tokio::task::JoinHandle;
use torrentide_core::instance::{
    Acquired, Argument, Instance, InstanceError, OwnerGuard, Remote, Request, Response,
};
use torrentide_core::logging::LevelFilter;
use torrentide_core::{
    APP_NAME, AddOptions, AddSource, Client, ClientError, ClientHandle, Database, DatabaseError,
    EngineError, Magnet, Paths, Settings, SettingsFile, SettingsFileError, TorrentId, error_chain,
};
use torrentide_engine_rqbit::RqbitEngine;
use torrentide_gui::{Action, Failure, Notifier, Preferences, RunError, Window, columns};

mod notification;
mod tray;

/// How often the client polls for torrent status.
const TICK: Duration = Duration::from_secs(1);

/// Resolves to the chosen `.torrent` files, or an empty list if the user cancelled.
pub type PickedFiles = Pin<Box<dyn Future<Output = Vec<PathBuf>> + Send>>;

/// Resolves to the chosen folder, or `None` if the user cancelled.
pub type PickedFolder = Pin<Box<dyn Future<Output = Option<PathBuf>> + Send>>;

/// Native or injected file and folder dialogs for the desktop window.
#[derive(Debug)]
pub struct Pickers<Files, Folder> {
    /// Picks one or more torrent files.
    pub files: Files,
    /// Picks a download folder.
    pub folder: Folder,
}

/// The desktop application could not start.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// The async runtime could not be created.
    #[error("cannot start the async runtime")]
    Runtime(#[source] io::Error),
    /// The settings could not be loaded.
    #[error(transparent)]
    Settings(#[from] SettingsFileError),
    /// The database could not be opened or reconciled.
    #[error(transparent)]
    Database(#[from] DatabaseError),
    /// The engine could not be initialized.
    #[error(transparent)]
    Engine(#[from] EngineError),
    /// The window could not be created or connected to snapshots.
    #[error(transparent)]
    Window(#[from] RunError),
    /// Single-instance IPC could not be initialized.
    #[error(transparent)]
    Instance(#[from] InstanceError),
    /// Another instance owns this data set.
    #[error("Torrentide is already running")]
    AlreadyRunning,
}

/// Forwards launcher inputs and requests activation without starting a second engine or window.
///
/// # Errors
///
/// Returns an error when the owner is headless, cannot be contacted, or rejects an input.
pub async fn forward(remote: &Remote, args: Vec<Argument>) -> Result<(), InstanceError> {
    let added = async {
        if args.is_empty() {
            return Ok(());
        }
        let torrents = args
            .into_iter()
            .map(Argument::into_item)
            .collect::<Result<_, _>>()?;
        match remote
            .request(Request::Add {
                torrents,
                start_mode: None,
            })
            .await?
        {
            Response::Added { .. } => Ok(()),
            _ => Err(InstanceError::Unexpected),
        }
    }
    .await;
    match remote.request(Request::Show).await? {
        Response::Ok => added,
        Response::NoWindow => Err(InstanceError::Rejected(
            "Torrentide is already running in torrentide-cli; stop it first".into(),
        )),
        _ => Err(InstanceError::Unexpected),
    }
}

/// A desktop window and its running torrent client.
pub struct App {
    runtime: Runtime,
    handle: ClientHandle<RqbitEngine>,
    window: Rc<Window>,
    notifications: JoinHandle<()>,
    settings: Rc<RefCell<Settings>>,
    owner: OwnerGuard,
}

impl fmt::Debug for App {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("App")
            .field("window", &self.window)
            .finish_non_exhaustive()
    }
}

impl App {
    /// Starts the client and connects the window to its torrent snapshots.
    ///
    /// Call on the window thread, outside an async runtime.
    /// Pickers are called on that thread; their futures run on the async runtime.
    /// Pass a filter from the process log guard to apply the configured log level.
    ///
    /// # Errors
    ///
    /// Returns [`StartError`] if any part of the application fails to start.
    ///
    /// # Panics
    ///
    /// Panics if called from within an async runtime.
    pub fn start(
        owner: OwnerGuard,
        pickers: Pickers<impl Fn() -> PickedFiles + 'static, impl Fn() -> PickedFolder + 'static>,
        log_filter: Option<LevelFilter>,
    ) -> Result<Self, StartError> {
        Self::start_inner(
            owner,
            pickers,
            log_filter,
            notification::show,
            tray::available,
        )
    }

    /// Starts the app with an injected notification sender and tray host availability.
    ///
    /// The sender receives the torrent name and runs off the window thread.
    ///
    /// # Errors
    ///
    /// Returns [`StartError`] if the application cannot start.
    ///
    /// # Panics
    ///
    /// Panics if called from within an async runtime.
    pub fn start_with_notifier(
        paths: &Paths,
        pickers: Pickers<impl Fn() -> PickedFiles + 'static, impl Fn() -> PickedFolder + 'static>,
        log_filter: Option<LevelFilter>,
        notify: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static,
        tray_available: bool,
    ) -> Result<Self, StartError> {
        let Acquired::Owner(owner) = Instance::acquire(paths)? else {
            return Err(StartError::AlreadyRunning);
        };
        Self::start_inner(owner, pickers, log_filter, notify, |_| tray_available)
    }

    fn start_inner(
        mut owner: OwnerGuard,
        pickers: Pickers<impl Fn() -> PickedFiles + 'static, impl Fn() -> PickedFolder + 'static>,
        log_filter: Option<LevelFilter>,
        notify: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static,
        probe_tray: impl FnOnce(&Runtime) -> bool,
    ) -> Result<Self, StartError> {
        let paths = owner.paths();
        let settings = SettingsFile::load_logged(paths)?;
        apply_log_level(log_filter.as_ref(), settings.log.level);
        // librqbit moves disk I/O off async threads via block_in_place, which needs a multi-thread runtime.
        let runtime = Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(StartError::Runtime)?;
        let tray_available = probe_tray(&runtime);
        if settings.behaviour.start_minimized && !tray_available {
            tracing::info!("ignoring start minimized: no StatusNotifierItem host");
        }
        let handle = runtime.block_on(start_client(paths, &settings))?;
        let finished = handle.client().finished();
        let window = match start_window(handle.client(), &settings, tray_available) {
            Ok(window) => window,
            Err(error) => {
                stop_client(&runtime, handle);
                return Err(error.into());
            }
        };
        let settings_file = SettingsFile::new(paths);
        let serving = {
            let _runtime = runtime.enter();
            owner.serve(handle.client().clone(), window.activator())
        };
        if let Err(error) = serving {
            stop_client(&runtime, handle);
            return Err(error.into());
        }
        let enabled = Arc::new(AtomicBool::new(settings.behaviour.notify_on_finish));
        let notifications =
            runtime.spawn(notification::follow(finished, Arc::clone(&enabled), notify));
        let settings = Rc::new(RefCell::new(settings));
        let pick_folder: Rc<dyn Fn() -> PickedFolder> = Rc::new(pickers.folder);
        bind_window_settings(&window, &settings, &settings_file);
        Self::configure_preferences(
            &window,
            Rc::clone(&settings),
            settings_file,
            log_filter,
            &runtime,
            handle.client().clone(),
            move |value| enabled.store(value, Ordering::Relaxed),
            Rc::clone(&pick_folder),
        );
        bind_actions(
            &window,
            handle.client(),
            &runtime,
            Rc::clone(&settings),
            pickers.files,
        );
        bind_details(&window, handle.client(), &runtime);
        bind_folder_actions(&window, handle.client(), &runtime, pick_folder);
        Ok(Self {
            runtime,
            handle,
            window,
            notifications,
            settings,
            owner,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "wires the window to the app's settings and runtime"
    )]
    fn configure_preferences(
        window: &Window,
        settings: Rc<RefCell<Settings>>,
        file: SettingsFile,
        log_filter: Option<LevelFilter>,
        runtime: &Runtime,
        client: Client,
        notify_changed: impl Fn(bool) + 'static,
        pick_folder: Rc<dyn Fn() -> PickedFolder>,
    ) {
        let running = Preferences::from(&*settings.borrow());
        let read = Rc::clone(&settings);
        let browse_executor = runtime.handle().clone();
        let executor = runtime.handle().clone();
        let notifier = window.notifier();
        window.configure_preferences(
            &running,
            move || Preferences::from(&*read.borrow()),
            move |preferences| {
                let updated = save_preferences(&settings, &file, preferences, log_filter.as_ref())?;
                notify_changed(updated.behaviour.notify_on_finish);
                let applied = client.apply(updated);
                let notifier = notifier.clone();
                executor.spawn(async move {
                    if let Err(error) = applied.await {
                        let error = error_chain(&error);
                        tracing::warn!(%error, "could not apply saved engine settings");
                        notifier.report_failure(Failure::EngineSettings, error);
                    }
                });
                Ok(())
            },
            move || {
                let picked = browse_executor.spawn(pick_folder());
                async move {
                    match picked.await {
                        Ok(path) => path,
                        Err(error) => {
                            tracing::warn!(%error, "folder picker did not finish");
                            None
                        }
                    }
                }
            },
        );
    }

    /// Returns the desktop window.
    #[must_use]
    pub fn window(&self) -> &Window {
        &self.window
    }

    /// Returns the running client, for example to add torrents.
    #[must_use]
    pub fn client(&self) -> &Client {
        self.handle.client()
    }

    /// Adds launcher arguments through the same handlers as the desktop add actions.
    pub fn add_startup(&self, args: Vec<Argument>) {
        if args.is_empty() {
            return;
        }
        let client = self.client().clone();
        let notifier = self.window.notifier();
        let options = AddOptions::from(&self.settings.borrow().downloads);
        self.runtime.spawn(async move {
            for arg in args {
                match arg {
                    Argument::File(path) => {
                        add_file(&client, path, options.clone(), &notifier).await;
                    }
                    Argument::Magnet(uri) => match uri.parse() {
                        Ok(magnet) => add_magnet(&client, magnet, options.clone(), &notifier).await,
                        Err(error) => {
                            let detail = error_chain(&error);
                            tracing::warn!(%detail, "invalid startup magnet");
                            notifier.report_failure(Failure::AddMagnet, detail);
                        }
                    },
                }
            }
        });
    }

    /// Runs the window's event loop until the app quits.
    ///
    /// # Errors
    ///
    /// Returns [`RunError`] if the window or event loop fails.
    pub fn run(&self) -> Result<(), RunError> {
        self.window.run()
    }

    /// Blocks until the client and engine have stopped.
    ///
    /// # Panics
    ///
    /// Panics if called from within an async runtime or if the client panicked.
    pub fn shutdown(mut self) {
        self.runtime.block_on(self.owner.stop());
        stop_client(&self.runtime, self.handle);
        if let Err(error) = self.runtime.block_on(self.notifications) {
            tracing::warn!(%error, "desktop notification task did not finish");
        }
    }
}

fn bind_window_settings(
    window: &Window,
    settings: &Rc<RefCell<Settings>>,
    settings_file: &SettingsFile,
) {
    let sort_settings = Rc::clone(settings);
    let sort_file = settings_file.clone();
    window.on_sort_changed(move |sort| {
        let mut settings = sort_settings.borrow_mut();
        settings.table.sort = Some(sort);
        if let Err(error) = sort_file.save(&settings) {
            tracing::warn!(error = %error_chain(&error), "could not save table sort");
        }
    });
    let layout_settings = Rc::clone(settings);
    let layout_file = settings_file.clone();
    window.on_columns_changed(move |columns| {
        let mut settings = layout_settings.borrow_mut();
        settings.table.columns = columns;
        if let Err(error) = layout_file.save(&settings) {
            tracing::warn!(error = %error_chain(&error), "could not save table columns");
        }
    });
    window.restore_geometry(&settings.borrow().window);
    let geometry_settings = Rc::clone(settings);
    let geometry_file = settings_file.clone();
    window.on_geometry_closed(move |geometry| {
        let mut settings = geometry_settings.borrow_mut();
        if settings.window != geometry {
            settings.window = geometry;
            if let Err(error) = geometry_file.save(&settings) {
                tracing::warn!(error = %error_chain(&error), "could not save window geometry");
            }
        }
    });
}

fn bind_actions(
    window: &Window,
    client: &Client,
    runtime: &Runtime,
    settings: Rc<RefCell<Settings>>,
    pick_files: impl Fn() -> PickedFiles + 'static,
) {
    let action_client = client.clone();
    let executor = runtime.handle().clone();
    let notifier = window.notifier();
    window.on_action(move |action, ids| {
        // The window thread must stay responsive while the client handles requests.
        executor.spawn(apply(action_client.clone(), action, ids, notifier.clone()));
    });
    let file_client = client.clone();
    let executor = runtime.handle().clone();
    let notifier = window.notifier();
    let file_settings = Rc::clone(&settings);
    window.on_add(move || {
        let picked = pick_files();
        executor.spawn(add_files(
            file_client.clone(),
            picked,
            AddOptions::from(&file_settings.borrow().downloads),
            notifier.clone(),
        ));
    });
    let client = client.clone();
    let executor = runtime.handle().clone();
    let notifier = window.notifier();
    window.on_add_magnets(move |magnets| {
        executor.spawn(add_magnets(
            client.clone(),
            magnets,
            AddOptions::from(&settings.borrow().downloads),
            notifier.clone(),
        ));
    });
}

fn bind_details(window: &Window, client: &Client, runtime: &Runtime) {
    let fetch_client = client.clone();
    let fetch_executor = runtime.handle().clone();
    let changes = Changes {
        client: client.clone(),
        executor: runtime.handle().clone(),
        notifier: window.notifier(),
    };
    let overrides = changes.clone();
    let files = changes.clone();
    let files_batch = changes.clone();
    let file_order = changes.clone();
    let file_priorities = changes.clone();
    let peers = changes.clone();
    let reannounce = changes.clone();
    window.on_add_peers(move |id, addresses| {
        peers.spawn(id, Failure::AddPeers, move |client| async move {
            client.add_peers(id, addresses).await.map(drop)
        });
    });
    window.on_reannounce(move |id, tracker| {
        reannounce.spawn(id, Failure::Reannounce, move |client| async move {
            client.reannounce(id, tracker).await
        });
    });
    window.configure_details(
        move |id| {
            let client = fetch_client.clone();
            let fetched = fetch_executor.spawn(async move { client.details(id).await });
            async move {
                match fetched.await {
                    Ok(Ok(details)) => Some(details),
                    Ok(Err(error)) => {
                        let error = error_chain(&error);
                        tracing::warn!(torrent = %id, %error, "could not read torrent details");
                        None
                    }
                    Err(error) => {
                        tracing::warn!(torrent = %id, %error, "torrent details request did not finish");
                        None
                    }
                }
            }
        },
        move |id, set| {
            overrides.spawn(id, Failure::TorrentOptions, move |client| async move {
                client.set_overrides(id, set).await
            });
        },
        move |id, index, wanted| {
            files.spawn(id, Failure::Files, move |client| async move {
                client.set_file_wanted(id, index, wanted).await
            });
        },
        move |id, updates| {
            files_batch.spawn(id, Failure::Files, move |client| async move {
                client.set_files_wanted(id, updates).await
            });
        },
        move |id, index, first| {
            file_order.spawn(id, Failure::FileOrder, move |client| async move {
                client.set_file_download_first(id, index, first).await
            });
        },
        move |id, priorities| {
            file_priorities.spawn(id, Failure::FileOrder, move |client| async move {
                client.set_file_priorities(id, priorities).await
            });
        },
        move |id, trackers| {
            changes.spawn(id, Failure::Trackers, move |client| async move {
                client.set_trackers(id, trackers).await
            });
        },
    );
}

fn bind_folder_actions(
    window: &Window,
    client: &Client,
    runtime: &Runtime,
    pick_folder: Rc<dyn Fn() -> PickedFolder>,
) {
    let move_client = client.clone();
    let move_executor = runtime.handle().clone();
    let move_notifier = window.notifier();
    window.on_move_data(move |id| {
        let picked = pick_folder();
        let client = move_client.clone();
        let notifier = move_notifier.clone();
        move_executor.spawn(async move {
            let Some(destination) = picked.await else {
                return;
            };
            if let Err(error) = client.move_data(id, destination).await {
                let error = error_chain(&error);
                tracing::warn!(torrent = %id, %error, "could not move data files");
                notifier.report_failure(Failure::MoveData, format!("{id}: {error}"));
            }
        });
    });
    let open_client = client.clone();
    let open_executor = runtime.handle().clone();
    let open_notifier = window.notifier();
    window.on_open_folder(move |id| {
        let client = open_client.clone();
        let notifier = open_notifier.clone();
        open_executor.spawn(async move {
            let path = match client.details(id).await {
                Ok(details) => details.info.save_path,
                Err(error) => {
                    let error = error_chain(&error);
                    tracing::warn!(torrent = %id, %error, "could not read save path");
                    notifier.report_failure(Failure::OpenFolder, format!("{id}: {error}"));
                    return;
                }
            };
            let Some(path) = path else {
                notifier.report_failure(Failure::OpenFolder, format!("{id}: save path unknown"));
                return;
            };
            if let Err(error) = std::process::Command::new("xdg-open").arg(&path).spawn() {
                tracing::warn!(torrent = %id, path = %path.display(), %error, "could not open containing folder");
                notifier.report_failure(
                    Failure::OpenFolder,
                    format!("{}: {error}", path.display()),
                );
            }
        });
    });
}

/// Changes torrents from the window on the runtime, reporting each failure there.
#[derive(Clone)]
struct Changes {
    client: Client,
    executor: Handle,
    notifier: Notifier,
}

impl Changes {
    fn spawn<F>(&self, id: TorrentId, failure: Failure, change: impl FnOnce(Client) -> F)
    where
        F: Future<Output = Result<(), ClientError>> + Send + 'static,
    {
        let change = change(self.client.clone());
        let notifier = self.notifier.clone();
        self.executor.spawn(async move {
            if let Err(error) = change.await {
                let error = error_chain(&error);
                tracing::warn!(torrent = %id, %error, ?failure, "could not change a torrent");
                notifier.report_failure(failure, format!("{id}: {error}"));
            }
        });
    }
}

fn save_preferences(
    settings: &RefCell<Settings>,
    file: &SettingsFile,
    preferences: Preferences,
    log_filter: Option<&LevelFilter>,
) -> Result<Settings, String> {
    let mut updated = settings.borrow().clone();
    updated.downloads.dir = preferences.folder;
    updated.downloads.create_subfolder = preferences.create_subfolder;
    updated.downloads.start_paused = preferences.start_paused;
    updated.downloads.download_first = preferences.download_first;
    updated.connection.listen_port = preferences.port;
    updated.connection.port_forwarding = preferences.port_forwarding;
    updated.bittorrent = preferences.bittorrent;
    updated.appearance.color_scheme = preferences.color_scheme;
    updated.appearance.style = preferences.style;
    updated.appearance.density = preferences.density;
    updated.appearance.alternating_rows = preferences.alternating_rows;
    updated.log.level = preferences.log_level;
    updated.speed = preferences.speed;
    updated.queue = preferences.queue;
    updated.seeding = preferences.seeding;
    updated.behaviour = preferences.behaviour;
    file.save(&updated).map_err(|error| error_chain(&error))?;
    settings.replace(updated.clone());
    apply_log_level(log_filter, preferences.log_level);
    Ok(updated)
}

fn apply_log_level(filter: Option<&LevelFilter>, level: torrentide_core::LogLevel) {
    if let Some(filter) = filter
        && let Err(error) = filter.set_level(level)
    {
        tracing::warn!(%error, "could not update the log filter");
    }
}

async fn add_files(client: Client, picked: PickedFiles, options: AddOptions, notifier: Notifier) {
    for path in picked.await {
        add_file(&client, path, options.clone(), &notifier).await;
    }
}

async fn add_file(client: &Client, path: PathBuf, options: AddOptions, notifier: &Notifier) {
    let file = path.display();
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(error) => {
            let error = error_chain(&error);
            tracing::warn!(%file, %error, "could not read torrent file");
            notifier.report_failure(Failure::AddFile, format!("{file}: {error}"));
            return;
        }
    };
    if let Err(error) = client.add(AddSource::TorrentFile(bytes), options).await {
        let error = error_chain(&error);
        tracing::warn!(%file, %error, "could not add torrent");
        notifier.report_failure(Failure::AddFile, format!("{file}: {error}"));
    }
}

async fn add_magnets(
    client: Client,
    magnets: Vec<Magnet>,
    options: AddOptions,
    notifier: Notifier,
) {
    for magnet in magnets {
        add_magnet(&client, magnet, options.clone(), &notifier).await;
    }
}

async fn add_magnet(client: &Client, magnet: Magnet, options: AddOptions, notifier: &Notifier) {
    let id = magnet.id();
    if let Err(error) = client.add(AddSource::Magnet(magnet), options).await {
        let error = error_chain(&error);
        tracing::warn!(%id, %error, "could not add torrent");
        notifier.report_failure(Failure::AddMagnet, format!("{id}: {error}"));
    }
}

async fn apply(client: Client, action: Action, ids: Vec<TorrentId>, notifier: Notifier) {
    if let Action::Move(movement) = action {
        if let Err(error) = client.move_in_queue(&ids, movement).await {
            let error = error_chain(&error);
            tracing::warn!(%error, "could not move torrents in queue");
            notifier.report_failure(Failure::QueueMove, error);
        }
        return;
    }
    for id in ids {
        let (result, kind, message) = match action {
            Action::Pause => (client.pause(id).await, Failure::Pause, "could not pause"),
            Action::Resume => (client.resume(id).await, Failure::Resume, "could not resume"),
            Action::ForceStart => (
                client.force_start(id).await,
                Failure::ForceStart,
                "could not force start",
            ),
            Action::Recheck => (
                client.recheck(id).await,
                Failure::Recheck,
                "could not recheck",
            ),
            Action::Move(_) => unreachable!("queue moves apply to the entire selection"),
            Action::Remove(mode) => (
                client.remove(id, mode).await,
                Failure::Remove,
                "could not remove",
            ),
        };
        if let Err(error) = result {
            let error = error_chain(&error);
            tracing::warn!(torrent = %id, %error, "{message}");
            notifier.report_failure(kind, format!("{id}: {error}"));
        }
    }
}

async fn start_client(
    paths: &Paths,
    settings: &Settings,
) -> Result<ClientHandle<RqbitEngine>, StartError> {
    // A database open failure must not start the engine.
    let database = Database::open(paths)?;
    let engine = RqbitEngine::start(paths, settings).await?;
    Ok(ClientHandle::spawn(engine, database, TICK, settings).await?)
}

fn start_window(
    client: &Client,
    settings: &Settings,
    tray_available: bool,
) -> Result<Rc<Window>, RunError> {
    let window = Window::new(
        columns::builtin(),
        Some(&settings.table),
        settings.appearance.style,
    )?;
    window.set_app_id(APP_NAME)?;
    if tray_available {
        window.connect_tray()?;
    }
    window.follow(client.snapshot())?;
    Ok(window)
}

fn stop_client(runtime: &Runtime, handle: ClientHandle<RqbitEngine>) {
    runtime.block_on(async { handle.shutdown().await.stop().await });
}
