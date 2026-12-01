//! Headless front end: the same core as the GUI, driven from a terminal or a script.

use std::env;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use tokio::sync::watch;
use torrentide_core::instance::{
    Acquired, Argument, Instance, InstanceError, OwnerGuard, Remote, Request, Response, Row,
    TrackerRow,
};
use torrentide_core::logging::{self, LogError, LogGuard};
use torrentide_core::{
    ClientError, ClientHandle, Database, DatabaseError, EngineError, HomeNotFound, Paths, PeerAddr,
    Settings, SettingsFile, SettingsFileError, StartMode, Torrent, TorrentId, Url, error_chain,
    parse_tracker,
};
use torrentide_engine_rqbit::RqbitEngine;

/// How often the client publishes torrent status.
const TICK: Duration = Duration::from_secs(1);

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Keep every file under this directory instead of the standard user directories.
    #[arg(long, global = true, value_name = "DIR")]
    portable: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Lists torrents in queue order, tab-separated. Live: position, info hash, state, progress
    /// (percent or blank), name. Offline: position, info hash, added time (Unix seconds).
    List,
    /// Adds torrent files or magnet links and prints their info hashes.
    Add {
        #[arg(required = true, value_name = "FILE-OR-MAGNET")]
        torrents: Vec<OsString>,
        /// Keep the torrents paused until resumed.
        #[arg(long)]
        paused: bool,
    },
    /// Pauses torrents by info hash in the running instance.
    Pause {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<TorrentId>,
    },
    /// Resumes torrents by info hash in the running instance.
    Resume {
        #[arg(required = true, value_name = "ID")]
        ids: Vec<TorrentId>,
    },
    /// Lists a torrent's own trackers in the running instance, tab-separated: URL, state,
    /// seeders, leechers, peers (blank until a tracker reports them).
    Trackers {
        #[arg(value_name = "ID")]
        id: TorrentId,
    },
    /// Replaces a torrent's own trackers in the running instance; no URL removes them all.
    SetTrackers {
        #[arg(value_name = "ID")]
        id: TorrentId,
        #[arg(value_name = "URL", value_parser = parse_tracker)]
        urls: Vec<Url>,
    },
    /// Adds peers to a running torrent by IPv4:port or [IPv6]:port.
    AddPeer {
        #[arg(value_name = "ID")]
        id: TorrentId,
        #[arg(required = true, value_name = "ADDR")]
        peers: Vec<PeerAddr>,
    },
    /// Runs the client in the foreground until interrupted or terminated, printing every torrent
    /// (info hash and state, tab-separated) whenever one changes; an empty line ends each list.
    Run,
}

#[derive(Debug, thiserror::Error)]
enum CliError {
    #[error(transparent)]
    HomeNotFound(#[from] HomeNotFound),
    #[error(transparent)]
    Logging(#[from] LogError),
    #[error(transparent)]
    Settings(#[from] SettingsFileError),
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error(transparent)]
    Instance(#[from] InstanceError),
    #[error("Torrentide is already running")]
    AlreadyRunning,
    #[error("needs a running Torrentide (start the app or `torrentide-cli run`)")]
    NeedsRunning,
    #[error("cannot write output")]
    Output(#[source] io::Error),
    #[error("cannot install signal handlers")]
    Signal(#[source] io::Error),
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let (paths, instance, log) = match startup(cli.portable.as_deref()) {
        Ok(started) => started,
        Err(error) => {
            eprintln!("torrentide-cli: {}", error_chain(&error));
            return ExitCode::FAILURE;
        }
    };
    match run(&paths, cli.command, instance, &log).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{}", error_chain(&error));
            ExitCode::FAILURE
        }
    }
}

fn startup(portable: Option<&Path>) -> Result<(Paths, Acquired, LogGuard), CliError> {
    let paths = portable.map_or_else(Paths::standard, |root| Ok(Paths::portable(root)))?;
    let instance = Instance::acquire(&paths)?;
    let log = logging::init(&paths, env::var("RUST_LOG").ok().as_deref())?;
    Ok((paths, instance, log))
}

async fn run(
    paths: &Paths,
    command: Command,
    instance: Acquired,
    log: &LogGuard,
) -> Result<(), CliError> {
    let owner = match instance {
        Acquired::Owner(owner) => owner,
        Acquired::Running(remote) => return remote_command(&remote, command).await,
    };
    match command {
        Command::List => list(paths),
        Command::Pause { .. }
        | Command::Resume { .. }
        | Command::Trackers { .. }
        | Command::SetTrackers { .. }
        | Command::AddPeer { .. } => Err(CliError::NeedsRunning),
        Command::Add { torrents, paused } => {
            let settings = load_settings(paths, log)?;
            let result = add(paths, &settings, torrents, paused).await;
            drop(owner);
            result
        }
        Command::Run => run_client(paths, &load_settings(paths, log)?, owner).await,
    }
}

fn load_settings(paths: &Paths, log: &LogGuard) -> Result<Settings, CliError> {
    let settings = SettingsFile::load_logged(paths)?;
    if let Err(error) = log.filter().set_level(settings.log.level) {
        tracing::warn!(%error, "could not update the log filter");
    }
    Ok(settings)
}

async fn remote_command(remote: &Remote, command: Command) -> Result<(), CliError> {
    let request = match command {
        Command::Run => return Err(CliError::AlreadyRunning),
        Command::List => Request::List,
        Command::Add { torrents, paused } => {
            let torrents = torrents
                .into_iter()
                .map(|arg| Argument::from(arg).into_item())
                .collect::<Result<_, _>>()?;
            Request::Add {
                torrents,
                start_mode: paused.then_some(StartMode::Paused),
            }
        }
        Command::Pause { ids } => Request::Pause { ids },
        Command::Resume { ids } => Request::Resume { ids },
        Command::Trackers { id } => Request::Trackers { id },
        Command::SetTrackers { id, urls } => Request::SetTrackers {
            id,
            urls: urls.into_iter().map(String::from).collect(),
        },
        Command::AddPeer { id, peers } => Request::AddPeers { id, peers },
    };
    match remote.request(request).await? {
        Response::Ok => Ok(()),
        Response::Added { ids } => print_ids(&ids),
        Response::Torrents(rows) => list_live(&rows).map_err(CliError::Output),
        Response::Trackers(trackers) => list_trackers(&trackers).map_err(CliError::Output),
        _ => Err(InstanceError::Unexpected.into()),
    }
}

fn print_ids(ids: &[TorrentId]) -> Result<(), CliError> {
    let mut out = io::stdout().lock();
    for id in ids {
        writeln!(out, "{id}").map_err(CliError::Output)?;
    }
    Ok(())
}

fn list_live(rows: &[Row]) -> io::Result<()> {
    let mut out = io::stdout().lock();
    for row in rows {
        let progress = row
            .progress
            .map_or_else(String::new, |p| format!("{:.1}%", 100.0 * p));
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}",
            row.queue_position,
            row.id,
            one_line(&row.state),
            progress,
            one_line(row.name.as_deref().unwrap_or_default()),
        )?;
    }
    Ok(())
}

fn list_trackers(trackers: &[TrackerRow]) -> io::Result<()> {
    fn blank_or(count: Option<impl ToString>) -> String {
        count.map_or_else(String::new, |count| count.to_string())
    }
    let mut out = io::stdout().lock();
    for tracker in trackers {
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}",
            tracker.url,
            one_line(&tracker.state),
            blank_or(tracker.seeders),
            blank_or(tracker.leechers),
            blank_or(tracker.peers),
        )?;
    }
    Ok(())
}

fn one_line(value: &str) -> String {
    value.replace(['\t', '\r', '\n'], " ")
}

fn list(paths: &Paths) -> Result<(), CliError> {
    let torrents = Database::open(paths)?.torrents()?;
    let mut out = io::stdout().lock();
    torrents
        .iter()
        .try_for_each(|torrent| {
            writeln!(
                out,
                "{}\t{}\t{}",
                torrent.queue_position, torrent.id, torrent.added_at
            )
        })
        .map_err(CliError::Output)
}

async fn add(
    paths: &Paths,
    settings: &Settings,
    torrents: Vec<OsString>,
    paused: bool,
) -> Result<(), CliError> {
    let sources = torrents
        .into_iter()
        .map(|arg| Argument::from(arg).into_item()?.into_source())
        .collect::<Result<Vec<_>, _>>()?;
    let handle = client(paths, settings).await?;
    let result = async {
        for source in sources {
            let id = handle
                .client()
                .add_default(source, paused.then_some(StartMode::Paused))
                .await?;
            print_ids(&[id])?;
        }
        Ok(())
    }
    .await;
    handle.shutdown().await.stop().await;
    result
}

/// Starts the client with the configured listening and discovery options.
async fn client(paths: &Paths, settings: &Settings) -> Result<ClientHandle<RqbitEngine>, CliError> {
    // Before the engine: opening fails without side effects.
    let database = Database::open(paths)?;
    let engine = RqbitEngine::start(paths, settings).await?;
    Ok(ClientHandle::spawn(engine, database, TICK, settings).await?)
}

async fn run_client(
    paths: &Paths,
    settings: &Settings,
    mut owner: OwnerGuard,
) -> Result<(), CliError> {
    // Installed before anything is printed, so a signal sent after the first output is caught.
    let stop = shutdown_signal().map_err(CliError::Signal)?;
    let handle = client(paths, settings).await?;
    let printed = match owner.serve(handle.client().clone(), || false) {
        Ok(()) => print_changes(handle.client().snapshot(), stop)
            .await
            .map_err(CliError::Output),
        Err(error) => Err(error.into()),
    };
    owner.stop().await;
    handle.shutdown().await.stop().await;
    printed
}

/// Prints the snapshot, then again on every change, until `stop` resolves or the client ends.
async fn print_changes(
    mut snapshot: watch::Receiver<Vec<Torrent>>,
    stop: impl Future<Output = ()>,
) -> io::Result<()> {
    let mut stop = pin!(stop);
    loop {
        // Cloned so the client is not held up by a slow terminal while printing.
        let torrents = snapshot.borrow_and_update().clone();
        print_torrents(&torrents)?;
        tokio::select! {
            changed = snapshot.changed() => {
                // An error means the client ended; shutting it down reports why.
                if changed.is_err() {
                    return Ok(());
                }
            }
            () = &mut stop => return Ok(()),
        }
    }
}

fn print_torrents(torrents: &[Torrent]) -> io::Result<()> {
    let mut out = io::stdout().lock();
    for torrent in torrents {
        let status = &torrent.status;
        writeln!(out, "{}\t{}", status.id, status.state.label())?;
    }
    writeln!(out)
}

/// Resolves on the first SIGINT, SIGTERM or SIGHUP (terminal closed).
#[cfg(unix)]
fn shutdown_signal() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
            _ = hangup.recv() => {}
        }
    })
}

/// Resolves on the first Ctrl+C.
#[cfg(windows)]
fn shutdown_signal() -> io::Result<impl Future<Output = ()>> {
    let mut ctrl_c = tokio::signal::windows::ctrl_c()?;
    Ok(async move {
        ctrl_c.recv().await;
    })
}
