//! Whether this Linux desktop shows tray icons: whether the session bus has a
//! StatusNotifierWatcher, now and as it comes and goes.
//!
//! KDE Plasma, Cinnamon, Xfce, Budgie, MATE and most window-manager panels
//! provide one. Stock GNOME does not, unless the AppIndicator extension is
//! on; there, Tributary must not hide its window, since nothing could bring
//! it back.

use futures::StreamExt;
use tracing::{debug, warn};

/// The well-known name of the service that collects tray icons.
pub const WATCHER: &str = "org.kde.StatusNotifierWatcher";

/// The session bus as the monitor sees it, so tests can stand in for it.
pub trait WatcherBus {
    /// Whether [`WATCHER`] has an owner now.
    async fn has_owner(&mut self) -> Result<bool, String>;
    /// Wait for [`WATCHER`]'s owner to change, and say whether it has one
    /// after the change. `None` once the bus connection has ended.
    async fn next_change(&mut self) -> Option<bool>;
}

/// Report whether a watcher is present, then each change, until the bus
/// ends. `bus` must already be subscribed to changes when this starts, so a
/// watcher that appears between subscribing and the first check is still
/// seen.
pub async fn monitor(mut bus: impl WatcherBus, mut report: impl FnMut(bool)) {
    let mut present = match bus.has_owner().await {
        Ok(present) => present,
        Err(error) => {
            warn!(%error, "Could not ask the session bus for a tray");
            false
        }
    };
    debug!(present, "StatusNotifierWatcher checked");
    report(present);
    while let Some(now) = bus.next_change().await {
        if now != present {
            present = now;
            debug!(present, "StatusNotifierWatcher changed");
            report(present);
        }
    }
    // Without a bus, no icon can be shown.
    if present {
        report(false);
    }
}

/// [`monitor`] on the real session bus.
pub async fn watch_session_bus(report: impl FnMut(bool)) {
    match SessionBus::connect().await {
        Ok(bus) => monitor(bus, report).await,
        Err(error) => {
            warn!(%error, "Could not watch the session bus for a tray");
            let mut report = report;
            report(false);
        }
    }
}

struct SessionBus {
    dbus: zbus::fdo::DBusProxy<'static>,
    changes: zbus::fdo::NameOwnerChangedStream,
}

impl SessionBus {
    async fn connect() -> zbus::Result<Self> {
        let connection = zbus::Connection::session().await?;
        let dbus = zbus::fdo::DBusProxy::new(&connection).await?;
        // Subscribe before the first check; see `monitor`.
        let changes = dbus
            .receive_name_owner_changed_with_args(&[(0, WATCHER)])
            .await?;
        Ok(Self { dbus, changes })
    }
}

impl WatcherBus for SessionBus {
    async fn has_owner(&mut self) -> Result<bool, String> {
        let name = zbus::names::BusName::try_from(WATCHER).map_err(|error| error.to_string())?;
        self.dbus
            .name_has_owner(name)
            .await
            .map_err(|error| error.to_string())
    }

    async fn next_change(&mut self) -> Option<bool> {
        loop {
            let signal = self.changes.next().await?;
            // The bus driver always sends well-formed arguments; skip one
            // that is not rather than end the watch.
            if let Ok(args) = signal.args() {
                return Some(args.new_owner().is_some());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::future::Future;

    use super::*;

    /// A session bus that answers from a script.
    struct FakeBus {
        owner: Result<bool, String>,
        changes: VecDeque<bool>,
    }

    impl WatcherBus for FakeBus {
        fn has_owner(&mut self) -> impl Future<Output = Result<bool, String>> {
            std::future::ready(self.owner.clone())
        }

        fn next_change(&mut self) -> impl Future<Output = Option<bool>> {
            std::future::ready(self.changes.pop_front())
        }
    }

    fn reports(owner: Result<bool, String>, changes: &[bool]) -> Vec<bool> {
        let bus = FakeBus {
            owner,
            changes: changes.iter().copied().collect(),
        };
        let mut seen = Vec::new();
        futures::executor::block_on(monitor(bus, |present| seen.push(present)));
        seen
    }

    #[test]
    fn a_desktop_without_a_watcher_reports_no_tray() {
        assert_eq!(reports(Ok(false), &[]), [false]);
    }

    #[test]
    fn a_watcher_that_comes_and_goes_is_followed() {
        // GNOME with the AppIndicator extension turned on, then off; or a
        // Plasma shell restarting.
        assert_eq!(
            reports(Ok(false), &[true, false, true]),
            [false, true, false, true, false],
            "the bus ending last leaves no tray"
        );
    }

    #[test]
    fn repeated_owner_changes_report_once() {
        // A watcher handing its name to a new process reports two changes
        // that both leave an owner.
        assert_eq!(reports(Ok(true), &[true, true, false]), [true, false]);
    }

    #[test]
    fn a_bus_that_cannot_answer_reports_no_tray() {
        assert_eq!(reports(Err("no session bus".to_owned()), &[]), [false]);
        assert_eq!(
            reports(Err("access denied".to_owned()), &[true]),
            [false, true, false]
        );
    }
}
