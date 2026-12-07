//! Runs the Torrentide desktop app end to end through Slint's system-testing protocol.
//!
//! The app runs in a private sandbox of XDG directories, so the scenario never touches the
//! user's data, settings or running instance. Each passed step prints one line; the first
//! failure stops the run, kills the app and exits non-zero.

use std::{
    ffi::OsStr,
    fs,
    net::{Ipv6Addr, SocketAddr, TcpListener},
    num::NonZeroU16,
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode, ExitStatus},
    time::{Duration, Instant},
};

use clap::Parser;
use tempfile::TempDir;
use torrentide_core::{Paths, Settings, SettingsFile, SettingsFileError, error_chain};
use torrentide_systest::{Aut, Element, Role, Server, Window, wait_until};
use torrentide_testkit::{
    HttpTracker, PAYLOAD_NAME, TrackerReply, listening_seed, payload_torrent,
};

/// How long each step may take.
const STEP_DEADLINE: Duration = Duration::from_secs(60);

/// How long one wait for the app's connection blocks before checking that the app still runs.
const ACCEPT_SLICE: Duration = Duration::from_millis(200);

/// The accessible label of the torrent table, present only in the main window.
const TABLE_LABEL: &str = "Torrent table";
const PAUSE_LABEL: &str = "Pause";
const DETAILS_LABEL: &str = "Details";
const TORRENT_DOWNLOAD_LIMIT_LABEL: &str = "Torrent download limit (KiB/s)";
const APPLY_OPTIONS_LABEL: &str = "Apply torrent options";
const TRACKER_URLS_LABEL: &str = "Tracker URLs";
const APPLY_TRACKERS_LABEL: &str = "Apply trackers";
const TRACKER_REJECTION: &str = "unregistered torrent";
/// The state column's texts, as shown to the user.
const SEEDING_STATE: &str = "Seeding";
const PAUSED_STATE: &str = "Paused";
const MAGNET_NAME: &str = "systest-magnet";
/// Any well-formed info hash: with DHT off the magnet only waits for metadata.
const MAGNET_HASH: &str = "c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00";

/// Runs the Torrentide end-to-end scenario against a desktop binary built with the
/// `system-testing` feature.
#[derive(Debug, Parser)]
struct Args {
    /// The Torrentide desktop binary.
    #[arg(long, default_value = "torrentide")]
    app: PathBuf,
    /// Also open a magnet link through the installed desktop entry with `xdg-open`.
    #[arg(long)]
    desktop: bool,
}

#[derive(Debug, thiserror::Error)]
enum Failure {
    #[error(transparent)]
    Driver(#[from] torrentide_systest::Error),
    #[error("cannot create the sandbox")]
    Sandbox(#[source] std::io::Error),
    #[error("cannot write the sandbox settings")]
    Settings(#[source] SettingsFileError),
    #[error("cannot start the seeder's async runtime")]
    Runtime(#[source] std::io::Error),
    #[error("cannot run {program:?}")]
    Spawn {
        program: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot check whether {program:?} still runs")]
    Wait {
        program: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{program:?} exited early with {status}")]
    Exited {
        program: PathBuf,
        status: ExitStatus,
    },
    #[error("{program:?} exited with {status}")]
    Status {
        program: PathBuf,
        status: ExitStatus,
    },
}

fn main() -> ExitCode {
    let args = Args::parse();
    let sandbox = match Sandbox::create() {
        Ok(sandbox) => sandbox,
        Err(error) => return fail(&error, None),
    };
    match run(&args, &sandbox) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(&error, Some(sandbox)),
    }
}

fn fail(error: &Failure, sandbox: Option<Sandbox>) -> ExitCode {
    eprintln!("torrentide-systest: FAILED: {}", error_chain(error));
    if let Some(sandbox) = sandbox {
        eprintln!(
            "torrentide-systest: app files kept in {}",
            sandbox.root.keep().display()
        );
    }
    ExitCode::FAILURE
}

fn run(args: &Args, sandbox: &Sandbox) -> Result<(), Failure> {
    let runtime = tokio::runtime::Runtime::new().map_err(Failure::Runtime)?;
    let seed_dir = sandbox.dir("seed")?;
    let (_, torrent) = runtime.block_on(payload_torrent(&seed_dir));
    let torrent_file = sandbox.root.path().join("payload.torrent");
    fs::write(
        &torrent_file,
        torrent.as_bytes().expect("a created torrent serialises"),
    )
    .map_err(Failure::Sandbox)?;
    let server = Server::bind()?;

    let mut app = sandbox.launch(&args.app, &server)?;
    let (mut aut, window) = connect(&server, &mut app)?;
    pass(1, "app started and its main window connected");

    sandbox.run_to_success(&args.app, &[torrent_file.as_os_str()])?;
    find_row(&mut aut, window, PAYLOAD_NAME)?;
    pass(
        2,
        "torrent file forwarded to the running instance shows its row",
    );

    let priority = open_files(&mut aut, window)?;
    aut.invoke_default_action(priority)?;
    wait_for_high_priority(&mut aut, priority)?;
    pass(3, "Files tab lets the user raise a file's priority");

    // A torrent limit keeps the download running long enough to see the seeder among the peers.
    set_download_limit(&mut aut, window, "32")?;
    let (_seeder, peer) = runtime.block_on(listening_seed(&seed_dir, &torrent));
    add_peer(&mut aut, window, peer)?;
    activate(&mut aut, window, Role::Tab, "Peers")?;
    wait_until(
        deadline(),
        "the Peers tab lists the loopback seeder",
        || {
            for item in aut.find_in_window(window, Role::ListItem, None)? {
                if aut.properties(item)?.label.starts_with("127.0.0.1:") {
                    return Ok::<_, Failure>(Some(()));
                }
            }
            Ok(None)
        },
    )?;
    pass(4, "Peers tab lists the seeder added through the dialog");

    set_download_limit(&mut aut, window, "")?;
    wait_for_cell(&mut aut, window, PAYLOAD_NAME, SEEDING_STATE)?;
    pass(
        5,
        "download from the loopback seeder completed and is seeding",
    );

    let _tracker = add_rejecting_tracker(&mut aut, window, &runtime)?;
    pass(
        6,
        "tracker added in the Trackers tab shows why the tracker rejected the torrent",
    );

    let row = find_row(&mut aut, window, PAYLOAD_NAME)?;
    aut.invoke_default_action(row)?;
    let pause = wait_until(deadline(), "the Pause button is enabled", || {
        let found = aut.find_in_window(window, Role::Button, Some(PAUSE_LABEL))?;
        for button in found {
            if aut.properties(button)?.enabled {
                return Ok::<_, Failure>(Some(button));
            }
        }
        Ok(None)
    })?;
    aut.click(pause)?;
    wait_for_cell(&mut aut, window, PAYLOAD_NAME, PAUSED_STATE)?;
    pass(7, "Pause paused the selected torrent");

    aut.request_close(window)?;
    app.exit_success()?;
    pass(8, "closing the main window quit the app");

    let mut app = sandbox.launch(&args.app, &server)?;
    let (mut aut, window) = connect(&server, &mut app)?;
    wait_for_cell(&mut aut, window, PAYLOAD_NAME, PAUSED_STATE)?;
    let priority = open_files(&mut aut, window)?;
    wait_for_high_priority(&mut aut, priority)?;
    pass(
        9,
        "relaunched app restored the paused torrent and its file priority choice",
    );

    if args.desktop {
        let magnet = format!("magnet:?xt=urn:btih:{MAGNET_HASH}&dn={MAGNET_NAME}");
        sandbox.run_to_success(Path::new("xdg-open"), &[magnet.as_ref()])?;
        find_row(&mut aut, window, MAGNET_NAME)?;
        pass(
            10,
            "magnet link opened by xdg-open reached the running instance",
        );
    } else {
        println!("skip 10 - magnet link through the desktop entry needs --desktop");
    }

    aut.request_close(window)?;
    app.exit_success()?;
    pass(11, "closing the main window quit the app");
    Ok(())
}

fn open_files(aut: &mut Aut, window: Window) -> Result<Element, Failure> {
    let row = find_row(aut, window, PAYLOAD_NAME)?;
    aut.invoke_default_action(row)?;
    activate(aut, window, Role::Button, DETAILS_LABEL)?;
    activate(aut, window, Role::Tab, "Files")?;
    wait_for(aut, window, Role::Checkbox, PAYLOAD_NAME)?;
    wait_for(
        aut,
        window,
        Role::Button,
        &format!("Priority for {PAYLOAD_NAME}"),
    )
}

fn add_peer(aut: &mut Aut, window: Window, peer: SocketAddr) -> Result<(), Failure> {
    activate(aut, window, Role::Button, "Add peers…")?;
    let editor = wait_for(aut, window, Role::TextInput, "Peer addresses")?;
    aut.set_value(editor, &peer.to_string())?;
    activate(aut, window, Role::Button, "Add")
}

fn wait_for_high_priority(aut: &mut Aut, priority: Element) -> Result<(), Failure> {
    wait_until(deadline(), "the file priority is elevated", || {
        let value = aut.properties(priority)?.value;
        Ok::<_, Failure>((value == "High" || value.starts_with('+')).then_some(()))
    })
}

/// Adds a tracker that rejects every announce in the Trackers tab and waits for its reason
/// to show; the tracker stops when the returned value is dropped.
fn add_rejecting_tracker(
    aut: &mut Aut,
    window: Window,
    runtime: &tokio::runtime::Runtime,
) -> Result<HttpTracker, Failure> {
    let tracker = runtime.block_on(HttpTracker::start(TrackerReply::Reject(
        TRACKER_REJECTION.to_owned(),
    )));
    activate(aut, window, Role::Tab, "Trackers")?;
    let editor = wait_for(aut, window, Role::TextInput, TRACKER_URLS_LABEL)?;
    aut.set_value(editor, tracker.url())?;
    activate(aut, window, Role::Button, APPLY_TRACKERS_LABEL)?;
    let rejected = format!("Rejected: {TRACKER_REJECTION}");
    wait_until(
        deadline(),
        "the Trackers tab shows the tracker's rejection",
        || {
            for item in aut.find_in_window(window, Role::ListItem, Some(tracker.url()))? {
                if aut.properties(item)?.value == rejected {
                    return Ok::<_, Failure>(Some(()));
                }
            }
            Ok(None)
        },
    )?;
    Ok(tracker)
}

/// Sets the selected torrent's own download limit in the details pane; empty removes it.
///
/// A nonempty limit is saved and applied once this returns: reopening the pane clears the
/// editor until it shows the saved options, which the client reads only after the change.
fn set_download_limit(aut: &mut Aut, window: Window, limit: &str) -> Result<(), Failure> {
    activate(aut, window, Role::Tab, "Options")?;
    let editor = wait_for(aut, window, Role::TextInput, TORRENT_DOWNLOAD_LIMIT_LABEL)?;
    aut.set_value(editor, limit)?;
    activate(aut, window, Role::Button, APPLY_OPTIONS_LABEL)?;
    activate(aut, window, Role::Button, DETAILS_LABEL)?;
    activate(aut, window, Role::Button, DETAILS_LABEL)?;
    activate(aut, window, Role::Tab, "Options")?;
    wait_until(
        deadline(),
        &format!("the saved download limit is {limit:?}"),
        || {
            for editor in
                aut.find_in_window(window, Role::TextInput, Some(TORRENT_DOWNLOAD_LIMIT_LABEL))?
            {
                if aut.properties(editor)?.value == limit {
                    return Ok::<_, Failure>(Some(()));
                }
            }
            Ok(None)
        },
    )
}

fn wait_for(aut: &mut Aut, window: Window, role: Role, label: &str) -> Result<Element, Failure> {
    wait_until(
        deadline(),
        &format!("the {role:?} {label:?} is shown"),
        || {
            Ok::<_, Failure>(
                aut.find_in_window(window, role, Some(label))?
                    .into_iter()
                    .next(),
            )
        },
    )
}

fn activate(aut: &mut Aut, window: Window, role: Role, label: &str) -> Result<(), Failure> {
    let element = wait_for(aut, window, role, label)?;
    Ok(aut.invoke_default_action(element)?)
}

fn pass(step: u8, description: &str) {
    println!("ok {step} - {description}");
}

fn deadline() -> Instant {
    Instant::now() + STEP_DEADLINE
}

/// Accepts the app's connection and finds its main window.
fn connect(server: &Server, app: &mut App) -> Result<(Aut, Window), Failure> {
    let mut aut = wait_until(deadline(), "the app connects", || {
        app.ensure_running()?;
        match server.accept(ACCEPT_SLICE) {
            Ok(aut) => Ok::<_, Failure>(Some(aut)),
            Err(torrentide_systest::Error::AcceptTimeout(_)) => Ok(None),
            Err(error) => Err(error.into()),
        }
    })?;
    let window = wait_until(deadline(), "a window shows the torrent table", || {
        for window in aut.windows()? {
            if !aut
                .find_in_window(window, Role::Table, Some(TABLE_LABEL))?
                .is_empty()
            {
                return Ok::<_, Failure>(Some(window));
            }
        }
        Ok(None)
    })?;
    Ok((aut, window))
}

fn find_row(aut: &mut Aut, window: Window, name: &str) -> Result<Element, Failure> {
    wait_until(deadline(), &format!("the row {name:?} is shown"), || {
        Ok::<_, Failure>(
            aut.find_in_window(window, Role::ListItem, Some(name))?
                .into_iter()
                .next(),
        )
    })
}

fn wait_for_cell(aut: &mut Aut, window: Window, row: &str, text: &str) -> Result<(), Failure> {
    // Table updates can replace a row's element, so every poll looks the row up again.
    wait_until(
        deadline(),
        &format!("the row {row:?} shows {text:?}"),
        || {
            for found in aut.find_in_window(window, Role::ListItem, Some(row))? {
                if !aut.find(found, Role::Text, Some(text))?.is_empty() {
                    return Ok::<_, Failure>(Some(()));
                }
            }
            Ok(None)
        },
    )
}

/// Private XDG directories and settings for the app, removed when the run passes.
struct Sandbox {
    root: TempDir,
    env: Vec<(&'static str, PathBuf)>,
    listen_port: NonZeroU16,
}

impl Sandbox {
    fn create() -> Result<Self, Failure> {
        let root = tempfile::Builder::new()
            .prefix("torrentide-systest-")
            .tempdir()
            .map_err(Failure::Sandbox)?;
        let mut sandbox = Self {
            root,
            env: Vec::new(),
            listen_port: free_port()?,
        };
        // The app resolves every directory, including its single-instance socket, from these.
        for (variable, name) in [
            ("HOME", "home"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_DOWNLOAD_DIR", "downloads"),
        ] {
            let dir = sandbox.dir(name)?;
            sandbox.env.push((variable, dir));
        }
        let paths = Paths::xdg(
            sandbox.var("XDG_CONFIG_HOME"),
            sandbox.var("XDG_DATA_HOME"),
            sandbox.var("XDG_STATE_HOME"),
        );
        let mut settings = Settings::first_run(&paths);
        sandbox
            .var("XDG_DOWNLOAD_DIR")
            .clone_into(&mut settings.downloads.dir);
        settings.downloads.start_paused = false;
        // Only the loopback seeder may be reached, on a port no other client uses.
        settings.bittorrent.dht = false;
        settings.bittorrent.lsd = false;
        settings.connection.port_forwarding = false;
        settings.connection.listen_port = sandbox.listen_port;
        // Closing the window must quit the app even where a tray host is available.
        settings.behaviour.close_to_tray = false;
        SettingsFile::new(&paths)
            .save(&settings)
            .map_err(Failure::Settings)?;
        Ok(sandbox)
    }

    fn dir(&self, name: &str) -> Result<PathBuf, Failure> {
        let dir = self.root.path().join(name);
        fs::create_dir_all(&dir).map_err(Failure::Sandbox)?;
        Ok(dir)
    }

    fn var(&self, variable: &str) -> &Path {
        self.env
            .iter()
            .find_map(|(name, dir)| (*name == variable).then_some(dir.as_path()))
            .expect("every sandbox variable is set in `create`")
    }

    /// Starts `program` in the sandbox; with a `server`, as the app it drives.
    fn spawn(
        &self,
        program: &Path,
        args: &[&OsStr],
        server: Option<&Server>,
    ) -> Result<App, Failure> {
        let mut command = Command::new(program);
        command
            .args(args)
            .envs(self.env.iter().map(|(name, dir)| (name, dir)));
        if let Some(server) = server {
            command.env("SLINT_TEST_SERVER", server.addr()?.to_string());
        }
        let child = command.spawn().map_err(|source| Failure::Spawn {
            program: program.to_owned(),
            source,
        })?;
        Ok(App {
            program: program.to_owned(),
            child,
        })
    }

    /// Starts the app connected to `server`.
    fn launch(&self, program: &Path, server: &Server) -> Result<App, Failure> {
        self.spawn(program, &[], Some(server))
    }

    /// Runs a short-lived process in the sandbox and requires it to succeed in time.
    fn run_to_success(&self, program: &Path, args: &[&OsStr]) -> Result<(), Failure> {
        self.spawn(program, args, None)?.exit_success()
    }
}

fn free_port() -> Result<NonZeroU16, Failure> {
    let listener = TcpListener::bind((Ipv6Addr::UNSPECIFIED, 0)).map_err(Failure::Sandbox)?;
    let port = listener.local_addr().map_err(Failure::Sandbox)?.port();
    Ok(NonZeroU16::new(port).expect("the OS never assigns port 0"))
}

/// A process the scenario started; killed when dropped so a failed run leaves no orphans.
struct App {
    program: PathBuf,
    child: Child,
}

impl App {
    fn ensure_running(&mut self) -> Result<(), Failure> {
        match self.try_wait()? {
            Some(status) => Err(Failure::Exited {
                program: self.program.clone(),
                status,
            }),
            None => Ok(()),
        }
    }

    /// Waits for the process to exit and requires success.
    fn exit_success(mut self) -> Result<(), Failure> {
        let what = format!("{} exits", self.program.display());
        let status = wait_until(deadline(), &what, || self.try_wait())?;
        if status.success() {
            Ok(())
        } else {
            Err(Failure::Status {
                program: self.program.clone(),
                status,
            })
        }
    }

    fn try_wait(&mut self) -> Result<Option<ExitStatus>, Failure> {
        self.child.try_wait().map_err(|source| Failure::Wait {
            program: self.program.clone(),
            source,
        })
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            if let Err(error) = self.child.kill() {
                eprintln!(
                    "torrentide-systest: cannot kill {}: {error}",
                    self.program.display()
                );
            }
            if let Err(error) = self.child.wait() {
                eprintln!(
                    "torrentide-systest: cannot reap {}: {error}",
                    self.program.display()
                );
            }
        }
    }
}
