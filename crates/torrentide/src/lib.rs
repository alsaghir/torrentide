//! Composes the desktop window, client and engine.

use std::{cell::RefCell, fmt, io, path::PathBuf, pin::Pin, rc::Rc, time::Duration};

use tokio::runtime::{Builder, Runtime};
use torrentide_core::{
    AddOptions, AddSource, Client, ClientHandle, Database, DatabaseError, EngineError, Paths,
    Settings, SettingsFile, SettingsFileError, TableSort, TorrentId, error_chain,
};
use torrentide_engine_rqbit::RqbitEngine;
use torrentide_gui::{Action, RunError, Window, columns};

/// How often the client polls for torrent status.
const TICK: Duration = Duration::from_secs(1);

/// Resolves to the chosen `.torrent` files, or an empty list if the user cancelled.
pub type PickedFiles = Pin<Box<dyn Future<Output = Vec<PathBuf>> + Send>>;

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
    /// `pick_torrent_files` is called on that thread when Add is clicked; its future
    /// runs on the async runtime.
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
        pick_torrent_files: impl Fn() -> PickedFiles + 'static,
    ) -> Result<Self, StartError> {
        let settings = SettingsFile::load_logged(paths)?;
        // librqbit moves disk I/O off async threads via block_in_place, which needs a multi-thread runtime.
        let runtime = Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(StartError::Runtime)?;
        let handle = runtime.block_on(start_client(paths, &settings))?;
        let window = match start_window(handle.client(), settings.table.sort.as_ref()) {
            Ok(window) => window,
            Err(error) => {
                stop_client(&runtime, handle);
                return Err(error.into());
            }
        };
        let settings_file = SettingsFile::new(paths);
        let save_path = settings.downloads.dir.clone();
        let settings = RefCell::new(settings);
        window.on_sort_changed(move |sort| {
            let mut settings = settings.borrow_mut();
            settings.table.sort = Some(sort);
            if let Err(error) = settings_file.save(&settings) {
                tracing::warn!(error = %error_chain(&error), "could not save table sort");
            }
        });
        let client = handle.client().clone();
        let executor = runtime.handle().clone();
        window.on_action(move |action, ids| {
            // The window thread must stay responsive while the client handles requests.
            executor.spawn(apply(client.clone(), action, ids));
        });
        let client = handle.client().clone();
        let executor = runtime.handle().clone();
        window.on_add(move || {
            let picked = pick_torrent_files();
            executor.spawn(add_files(client.clone(), picked, save_path.clone()));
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

async fn add_files(client: Client, picked: PickedFiles, save_path: PathBuf) {
    for path in picked.await {
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(file = %path.display(), error = %error_chain(&error), "could not read torrent file");
                continue;
            }
        };
        let options = AddOptions {
            save_path: save_path.clone(),
            start_paused: false,
        };
        if let Err(error) = client.add(AddSource::TorrentFile(bytes), options).await {
            tracing::warn!(file = %path.display(), error = %error_chain(&error), "could not add torrent");
        }
    }
}

async fn apply(client: Client, action: Action, ids: Vec<TorrentId>) {
    for id in ids {
        let (result, message) = match action {
            Action::Pause => (client.pause(id).await, "could not pause"),
            Action::Resume => (client.resume(id).await, "could not resume"),
            Action::Remove(mode) => (client.remove(id, mode).await, "could not remove"),
        };
        if let Err(error) = result {
            tracing::warn!(torrent = %id, error = %error_chain(&error), "{message}");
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
    Ok(ClientHandle::spawn(engine, database, TICK)?)
}

fn start_window(client: &Client, saved_sort: Option<&TableSort>) -> Result<Rc<Window>, RunError> {
    let window = Window::new(columns::builtin(), saved_sort)?;
    window.follow(client.snapshot())?;
    Ok(window)
}

fn stop_client(runtime: &Runtime, handle: ClientHandle<RqbitEngine>) {
    runtime.block_on(async { handle.shutdown().await.stop().await });
}
