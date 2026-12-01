//! Delivers completion notifications off the window thread.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use notify_rust::Notification;
use tokio::{sync::broadcast, task};
use torrentide_core::{APP_NAME, Finished};

const SUMMARY: &str = "Download finished";

pub(super) fn show(name: &str) -> Result<(), String> {
    Notification::new()
        .summary(SUMMARY)
        .body(name)
        .appname("Torrentide")
        .icon(APP_NAME)
        .show()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

pub(super) async fn follow(
    mut finished: broadcast::Receiver<Finished>,
    enabled: Arc<AtomicBool>,
    notify: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static,
) {
    let notify = Arc::new(notify);
    let mut warned = false;
    loop {
        let event = match finished.recv().await {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::warn!(skipped, "missed download completions");
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => break,
        };
        if enabled.load(Ordering::Relaxed) {
            let notify = Arc::clone(&notify);
            let result = task::spawn_blocking(move || notify(&event.name)).await;
            let error = match result {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error),
                Err(error) => Some(error.to_string()),
            };
            if let Some(error) = error
                && !warned
            {
                warned = true;
                tracing::warn!(%error, "could not show download notification");
            }
        }
    }
}
