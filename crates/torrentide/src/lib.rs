//! Composes the desktop window, client and engine.

use std::{cell::RefCell, fmt, io, path::PathBuf, pin::Pin, rc::Rc, time::Duration};

use tokio::runtime::{Builder, Runtime};
use torrentide_core::logging::LevelFilter;
use torrentide_core::{
    AddOptions, AddSource, Client, ClientHandle, Database, DatabaseError, EngineError, Magnet,
    Paths, Settings, SettingsFile, SettingsFileError, TorrentId, error_chain,
};
use torrentide_engine_rqbit::RqbitEngine;
use torrentide_gui::{Action, Failure, Notifier, Preferences, RunError, Window, columns};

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
}

/// A desktop window and its running torrent client.
pub struct App {
    runtime: Runtime,
    handle: ClientHandle<RqbitEngine>,
    window: Rc<Window>,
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
        paths: &Paths,
        pickers: Pickers<impl Fn() -> PickedFiles + 'static, impl Fn() -> PickedFolder + 'static>,
        log_filter: Option<LevelFilter>,
    ) -> Result<Self, StartError> {
        let settings = SettingsFile::load_logged(paths)?;
        apply_log_level(log_filter.as_ref(), settings.log.level);
        // librqbit moves disk I/O off async threads via block_in_place, which needs a multi-thread runtime.
        let runtime = Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(StartError::Runtime)?;
        let handle = runtime.block_on(start_client(paths, &settings))?;
        let window = match start_window(handle.client(), &settings) {
            Ok(window) => window,
            Err(error) => {
                stop_client(&runtime, handle);
                return Err(error.into());
            }
        };
        let settings_file = SettingsFile::new(paths);
        let running = Preferences::from(&settings);
        let settings = Rc::new(RefCell::new(settings));
        let sort_settings = Rc::clone(&settings);
        let sort_file = settings_file.clone();
        window.on_sort_changed(move |sort| {
            let mut settings = sort_settings.borrow_mut();
            settings.table.sort = Some(sort);
            if let Err(error) = sort_file.save(&settings) {
                tracing::warn!(error = %error_chain(&error), "could not save table sort");
            }
        });
        let layout_settings = Rc::clone(&settings);
        let layout_file = settings_file.clone();
        window.on_columns_changed(move |columns| {
            let mut settings = layout_settings.borrow_mut();
            settings.table.columns = columns;
            if let Err(error) = layout_file.save(&settings) {
                tracing::warn!(error = %error_chain(&error), "could not save table columns");
            }
        });
        let read_settings = Rc::clone(&settings);
        let save_settings = Rc::clone(&settings);
        let browse_executor = runtime.handle().clone();
        window.configure_preferences(
            &running,
            move || Preferences::from(&*read_settings.borrow()),
            move |preferences| {
                save_preferences(
                    &save_settings,
                    &settings_file,
                    preferences,
                    log_filter.as_ref(),
                )
            },
            move || {
                let picked = browse_executor.spawn((pickers.folder)());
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
        let client = handle.client().clone();
        let executor = runtime.handle().clone();
        let notifier = window.notifier();
        window.on_action(move |action, ids| {
            // The window thread must stay responsive while the client handles requests.
            executor.spawn(apply(client.clone(), action, ids, notifier.clone()));
        });
        let client = handle.client().clone();
        let executor = runtime.handle().clone();
        let notifier = window.notifier();
        let file_settings = Rc::clone(&settings);
        window.on_add(move || {
            let picked = (pickers.files)();
            executor.spawn(add_files(
                client.clone(),
                picked,
                file_settings.borrow().downloads.dir.clone(),
                notifier.clone(),
            ));
        });
        let client = handle.client().clone();
        let executor = runtime.handle().clone();
        let notifier = window.notifier();
        window.on_add_magnets(move |magnets| {
            executor.spawn(add_magnets(
                client.clone(),
                magnets,
                settings.borrow().downloads.dir.clone(),
                notifier.clone(),
            ));
        });
        Ok(Self {
            runtime,
            handle,
            window,
        })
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

    /// Shows the window and runs its event loop until it closes.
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
    pub fn shutdown(self) {
        stop_client(&self.runtime, self.handle);
    }
}

fn save_preferences(
    settings: &RefCell<Settings>,
    file: &SettingsFile,
    preferences: Preferences,
    log_filter: Option<&LevelFilter>,
) -> Result<(), String> {
    let mut updated = settings.borrow().clone();
    updated.downloads.dir = preferences.folder;
    updated.connection.listen_port = preferences.port;
    updated.bittorrent = preferences.bittorrent;
    updated.appearance.color_scheme = preferences.color_scheme;
    updated.appearance.style = preferences.style;
    updated.log.level = preferences.log_level;
    file.save(&updated).map_err(|error| error_chain(&error))?;
    settings.replace(updated);
    apply_log_level(log_filter, preferences.log_level);
    Ok(())
}

fn apply_log_level(filter: Option<&LevelFilter>, level: torrentide_core::LogLevel) {
    if let Some(filter) = filter
        && let Err(error) = filter.set_level(level)
    {
        tracing::warn!(%error, "could not update the log filter");
    }
}

async fn add_files(client: Client, picked: PickedFiles, save_path: PathBuf, notifier: Notifier) {
    for path in picked.await {
        let file = path.display();
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(error) => {
                let error = error_chain(&error);
                tracing::warn!(%file, %error, "could not read torrent file");
                notifier.report_failure(Failure::AddFile, format!("{file}: {error}"));
                continue;
            }
        };
        let options = AddOptions {
            save_path: save_path.clone(),
            start_paused: false,
        };
        if let Err(error) = client.add(AddSource::TorrentFile(bytes), options).await {
            let error = error_chain(&error);
            tracing::warn!(%file, %error, "could not add torrent");
            notifier.report_failure(Failure::AddFile, format!("{file}: {error}"));
        }
    }
}

async fn add_magnets(client: Client, magnets: Vec<Magnet>, save_path: PathBuf, notifier: Notifier) {
    for magnet in magnets {
        let id = magnet.id();
        let options = AddOptions {
            save_path: save_path.clone(),
            start_paused: false,
        };
        if let Err(error) = client.add(AddSource::Magnet(magnet), options).await {
            let error = error_chain(&error);
            tracing::warn!(%id, %error, "could not add torrent");
            notifier.report_failure(Failure::AddMagnet, format!("{id}: {error}"));
        }
    }
}

async fn apply(client: Client, action: Action, ids: Vec<TorrentId>, notifier: Notifier) {
    for id in ids {
        let (result, kind, message) = match action {
            Action::Pause => (client.pause(id).await, Failure::Pause, "could not pause"),
            Action::Resume => (client.resume(id).await, Failure::Resume, "could not resume"),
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
    Ok(ClientHandle::spawn(engine, database, TICK).await?)
}

fn start_window(client: &Client, settings: &Settings) -> Result<Rc<Window>, RunError> {
    let window = Window::new(
        columns::builtin(),
        Some(&settings.table),
        settings.appearance.style,
    )?;
    window.follow(client.snapshot())?;
    Ok(window)
}

fn stop_client(runtime: &Runtime, handle: ClientHandle<RqbitEngine>) {
    runtime.block_on(async { handle.shutdown().await.stop().await });
}
