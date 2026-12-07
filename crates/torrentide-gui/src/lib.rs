//! Slint user interface for the Torrentide BitTorrent client.

pub mod columns;

mod actions;
mod details;
mod filter;
mod preferences;
mod selection;
mod ui;
mod window;

pub use actions::Action;
pub use preferences::Preferences;
pub use window::{CloseError, Closer, Failure, Notifier, RunError, Window};
#[cfg(feature = "testing")]
pub use window::{DriveError, Driver, init_testing};
