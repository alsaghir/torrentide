//! Diagnostic logs for Torrentide.

use std::{
    fs,
    io::{self, IsTerminal},
    panic,
    path::PathBuf,
};

use tracing_appender::{
    non_blocking::WorkerGuard,
    rolling::{InitError, RollingFileAppender, Rotation},
};
use tracing_subscriber::{
    EnvFilter, Registry, fmt as subscriber_fmt,
    layer::SubscriberExt,
    reload,
    util::{SubscriberInitExt, TryInitError},
};

use crate::{APP_NAME, LogLevel, Paths};

fn directives_for(level: LogLevel) -> String {
    let level = match level {
        LogLevel::Error => "error",
        LogLevel::Warn => "warn",
        LogLevel::Info => "info",
        LogLevel::Debug => "debug",
        LogLevel::Trace => "trace",
    };
    // EnvFilter target directives already match by prefix.
    format!("torrentide={level},warn")
}

/// Where [`init`] writes log files: `<state dir>/logs`.
#[must_use]
pub fn dir(paths: &Paths) -> PathBuf {
    paths.state_dir().join("logs")
}

/// Keeps the background log writer alive; dropping it flushes buffered events.
///
/// Hold it for the whole program.
#[must_use]
#[derive(Debug)]
pub struct LogGuard {
    _writer: WorkerGuard,
    filter: LevelFilter,
}

impl LogGuard {
    /// Returns a handle to update the running filter without owning the log writer.
    #[must_use]
    pub fn filter(&self) -> LevelFilter {
        self.filter.clone()
    }
}

/// Updates the running filter when there is no valid `RUST_LOG` override.
#[derive(Clone, Debug)]
pub struct LevelFilter(Option<reload::Handle<EnvFilter, Registry>>);

impl LevelFilter {
    /// Applies a configured level, leaving an explicit override in effect.
    ///
    /// # Errors
    ///
    /// Returns an error if the running subscriber cannot be updated.
    pub fn set_level(&self, level: LogLevel) -> Result<(), reload::Error> {
        if let Some(handle) = &self.0 {
            handle.reload(EnvFilter::new(directives_for(level)))?;
        }
        Ok(())
    }
}

/// Diagnostic logging could not be initialised.
#[derive(Debug, thiserror::Error)]
pub enum LogError {
    /// The log directory could not be created.
    #[error("cannot create {}", .path.display())]
    CreateDir {
        /// Directory to create.
        path: PathBuf,
        /// Filesystem error.
        #[source]
        source: io::Error,
    },
    /// The rolling file appender could not start.
    #[error("cannot open log file in {}", .path.display())]
    File {
        /// Directory for the log files.
        path: PathBuf,
        /// Appender initialisation error.
        #[source]
        source: InitError,
    },
    /// A global subscriber or a `log` logger is already installed.
    #[error("logging is already initialised")]
    AlreadyInitialised(#[source] TryInitError),
}

/// Sends `tracing` events to a daily log file and to stderr, and logs panics.
///
/// `directives` use `RUST_LOG` syntax and replace the default filter, which
/// enables info and above for Torrentide and warnings and above elsewhere.
/// Invalid directives are logged as a warning and the default filter is used.
///
/// # Errors
///
/// Returns [`LogError`] if the log directory or file cannot be opened, or
/// if a global subscriber or `log` logger is already installed. An existing
/// `log` logger is detected after the global subscriber has been installed.
///
/// # Panics
///
/// Panics if the log writer thread cannot be spawned or if called from a panicking thread.
pub fn init(paths: &Paths, directives: Option<&str>) -> Result<LogGuard, LogError> {
    let log_dir = dir(paths);
    fs::create_dir_all(&log_dir).map_err(|source| LogError::CreateDir {
        path: log_dir.clone(),
        source,
    })?;
    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(APP_NAME)
        .filename_suffix("log")
        // Bound disk use while keeping a week of daily logs for bug reports.
        .max_log_files(7)
        .build(&log_dir)
        .map_err(|source| LogError::File {
            path: log_dir,
            source,
        })?;
    let (writer, guard) = tracing_appender::non_blocking(appender);

    let default_filter = || EnvFilter::new(directives_for(LogLevel::default()));
    let (filter, overridden, rejected) = match directives.map(EnvFilter::try_new) {
        Some(Ok(filter)) => (filter, true, None),
        Some(Err(error)) => (default_filter(), false, Some(error)),
        None => (default_filter(), false, None),
    };
    let (filter, handle) = reload::Layer::new(filter);
    let file_layer = subscriber_fmt::layer().with_writer(writer).with_ansi(false);
    let stderr_layer = subscriber_fmt::layer()
        .with_writer(io::stderr)
        .with_ansi(io::stderr().is_terminal());
    tracing_subscriber::registry()
        .with(filter)
        .with(file_layer)
        .with(stderr_layer)
        .try_init()
        .map_err(LogError::AlreadyInitialised)?;

    if let (Some(directives), Some(error)) = (directives, rejected) {
        tracing::warn!(directives, %error, "invalid log directives; using defaults");
    }

    // Include panics in logs attached to bug reports without replacing the usual panic output.
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        tracing::error!("{info}");
        previous(info);
    }));

    Ok(LogGuard {
        _writer: guard,
        filter: LevelFilter((!overridden).then_some(handle)),
    })
}
