//! Checks whether the session bus has a host for the Linux tray icon.

#[cfg(target_os = "linux")]
pub(super) fn available(runtime: &tokio::runtime::Runtime) -> bool {
    use std::time::Duration;

    // The tray is optional; bound the entire probe, including the bus connection.
    const TIMEOUT: Duration = Duration::from_millis(500);
    runtime.block_on(async {
        tokio::time::timeout(TIMEOUT, host_registered())
            .await
            .is_ok_and(registered)
    })
}

#[cfg(not(target_os = "linux"))]
pub(super) fn available(_runtime: &tokio::runtime::Runtime) -> bool {
    false
}

#[cfg(target_os = "linux")]
async fn host_registered() -> zbus::Result<bool> {
    use zbus::proxy::{Builder, CacheProperties};
    use zbus::{Connection, Proxy};

    const WATCHER: &str = "org.kde.StatusNotifierWatcher";
    let connection = Connection::session().await?;
    let proxy: Proxy<'_> = Builder::new(&connection)
        .destination(WATCHER)?
        .path("/StatusNotifierWatcher")?
        .interface(WATCHER)?
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    proxy.get_property("IsStatusNotifierHostRegistered").await
}

#[cfg(target_os = "linux")]
fn registered(result: zbus::Result<bool>) -> bool {
    result.unwrap_or(false)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn watcher_error_means_no_tray_host() {
        assert!(!registered(Err(zbus::Error::Failure("no watcher".into()))));
    }
}
