//! Composition root of the Torrentide desktop app.

use std::{env, ffi::OsString, io, process::ExitCode};

use torrentide::{App, PickedFiles, PickedFolder, Pickers, StartError, forward};
use torrentide_core::instance::{Acquired, Argument, Instance, InstanceError};
use torrentide_core::logging::{self, LogError};
use torrentide_core::{HomeNotFound, Paths, error_chain};
use torrentide_gui::RunError;

#[derive(Debug, thiserror::Error)]
enum DesktopError {
    #[error(transparent)]
    HomeNotFound(#[from] HomeNotFound),
    #[error(transparent)]
    Logging(#[from] LogError),
    #[error(transparent)]
    Start(#[from] StartError),
    #[error(transparent)]
    Window(#[from] RunError),
    #[error(transparent)]
    Instance(#[from] InstanceError),
    #[error("cannot start the async runtime")]
    Runtime(#[source] io::Error),
    #[error("unknown option {0:?}\nUsage: torrentide [FILE-OR-MAGNET ...]")]
    UnknownOption(OsString),
}

fn main() -> ExitCode {
    run().unwrap_or_else(|error| {
        eprintln!("torrentide: {}", error_chain(&error));
        ExitCode::FAILURE
    })
}

fn arguments(args: impl IntoIterator<Item = OsString>) -> Result<Vec<Argument>, DesktopError> {
    let mut positional = false;
    let mut inputs = Vec::new();
    for arg in args {
        if !positional && arg == "--" {
            positional = true;
        } else if !positional && arg.as_encoded_bytes().starts_with(b"-") {
            return Err(DesktopError::UnknownOption(arg));
        } else if let Some(uri) = arg.to_str().filter(|arg| arg.starts_with("file://")) {
            inputs.push(Argument::file_uri(uri)?);
        } else {
            inputs.push(arg.into());
        }
    }
    Ok(inputs)
}

fn run() -> Result<ExitCode, DesktopError> {
    let args = arguments(env::args_os().skip(1))?;
    let paths = Paths::standard()?;
    let owner = match Instance::acquire(&paths)? {
        Acquired::Owner(owner) => owner,
        Acquired::Running(remote) => {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(DesktopError::Runtime)?
                .block_on(forward(&remote, args))?;
            return Ok(ExitCode::SUCCESS);
        }
    };
    let log = logging::init(&paths, env::var("RUST_LOG").ok().as_deref())?;
    let app = App::start(
        owner,
        Pickers {
            files: pick_torrent_files,
            folder: pick_folder,
        },
        Some(log.filter()),
    );
    let app = match app {
        Ok(app) => app,
        Err(error) => return Ok(report_error(&error.into())),
    };
    app.add_startup(args);
    let exit = match app.run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => report_error(&error.into()),
    };
    app.shutdown();
    Ok(exit)
}

fn pick_torrent_files() -> PickedFiles {
    Box::pin(async {
        rfd::AsyncFileDialog::new()
            .add_filter("Torrent files", &["torrent"])
            .pick_files()
            .await
            .map_or_default(|files| {
                files
                    .into_iter()
                    .map(|file| file.path().to_owned())
                    .collect()
            })
    })
}

fn pick_folder() -> PickedFolder {
    Box::pin(async {
        rfd::AsyncFileDialog::new()
            .pick_folder()
            .await
            .map(|folder| folder.path().to_owned())
    })
}

fn report_error(error: &DesktopError) -> ExitCode {
    tracing::error!("{}", error_chain(error));
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn instance_desktop_decodes_file_uri_and_preserves_positional_args() {
        let inputs = [
            "file:///some/two%20words.torrent",
            "magnet:?xt=uri",
            "--",
            "-dash.torrent",
        ];
        assert_eq!(
            arguments(inputs.map(OsString::from)).unwrap(),
            [
                Argument::File(PathBuf::from("/some/two words.torrent")),
                Argument::Magnet("magnet:?xt=uri".into()),
                Argument::File(PathBuf::from("-dash.torrent")),
            ]
        );
    }

    #[test]
    fn instance_desktop_rejects_unknown_flags() {
        let error = arguments([OsString::from("--unknown")]).unwrap_err();
        assert!(error.to_string().contains("Usage: torrentide"));
    }
}
