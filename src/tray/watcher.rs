//! Whether this Linux desktop shows tray icons: whether the session bus has a
//! StatusNotifierWatcher with a host registered, now and as either comes and
//! goes.
//!
//! KDE Plasma, Cinnamon, Xfce, Budgie, MATE and most window-manager panels
//! provide one. Stock GNOME does not, unless the AppIndicator extension is
//! on; there, Tributary must not hide its window, since nothing could bring
//! it back.
//!
//! The watcher only collects icons; a host (the panel's tray) shows them,
//! and the two are often separate processes. A watcher without a host shows
//! nothing, for example after the panel crashes or its tray is removed, or
//! while it has yet to start at login. So both are followed.

use std::pin::Pin;

use futures::{Stream, StreamExt};
use tracing::{debug, warn};

/// The well-known name of the service that collects tray icons.
pub const WATCHER: &str = "org.kde.StatusNotifierWatcher";

/// The session bus as the monitor sees it, so tests can stand in for it.
pub trait WatcherBus {
    /// Whether an icon can be shown now: [`WATCHER`] has an owner, and it
    /// reports a registered host.
    async fn host_available(&mut self) -> Result<bool, String>;
    /// Wait for anything that may change that answer: the watcher's owner
    /// changing, or a host registering or leaving. `None` once the bus
    /// connection has ended.
    async fn changed(&mut self) -> Option<()>;
}

/// Whether an icon can be shown, with a bus that cannot answer taken as no.
async fn available(bus: &mut impl WatcherBus) -> bool {
    match bus.host_available().await {
        Ok(available) => available,
        Err(error) => {
            warn!(%error, "Could not ask the session bus for a tray");
            false
        }
    }
}

/// Report whether a tray can show an icon, then each change, until the bus
/// ends. `bus` must already be subscribed to changes when this starts, so a
/// change between subscribing and the first check is still seen.
///
/// A change only wakes the monitor, which then asks again: signals queued
/// across a watcher restart can arrive stale or out of order.
pub async fn monitor(mut bus: impl WatcherBus, mut report: impl FnMut(bool)) {
    let mut present = available(&mut bus).await;
    debug!(present, "StatusNotifier tray checked");
    report(present);
    while bus.changed().await.is_some() {
        let now = available(&mut bus).await;
        if now != present {
            present = now;
            debug!(present, "StatusNotifier tray changed");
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

#[zbus::proxy(
    interface = "org.kde.StatusNotifierWatcher",
    default_service = "org.kde.StatusNotifierWatcher",
    default_path = "/StatusNotifierWatcher"
)]
trait StatusNotifierWatcher {
    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> zbus::Result<bool>;

    #[zbus(signal)]
    fn status_notifier_host_registered(&self) -> zbus::Result<()>;

    #[zbus(signal)]
    fn status_notifier_host_unregistered(&self) -> zbus::Result<()>;
}

struct SessionBus {
    dbus: zbus::fdo::DBusProxy<'static>,
    watcher: StatusNotifierWatcherProxy<'static>,
    changes: Pin<Box<dyn Stream<Item = ()> + Send>>,
}

impl SessionBus {
    async fn connect() -> zbus::Result<Self> {
        let connection = zbus::Connection::session().await?;
        let dbus = zbus::fdo::DBusProxy::new(&connection).await?;
        // A cached property would go stale across a watcher restart, and
        // reading all properties at once is refused under Snap's strict
        // confinement; ksni reads it uncached for the same reasons.
        let watcher = StatusNotifierWatcherProxy::builder(&connection)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;
        // Subscribe before the first check; see `monitor`.
        let owners = dbus
            .receive_name_owner_changed_with_args(&[(0, WATCHER)])
            .await?
            .map(|_| ());
        let registered = watcher
            .receive_status_notifier_host_registered()
            .await?
            .map(|_| ());
        let unregistered = watcher
            .receive_status_notifier_host_unregistered()
            .await?
            .map(|_| ());
        let changes =
            futures::stream::select(owners, futures::stream::select(registered, unregistered));
        Ok(Self {
            dbus,
            watcher,
            changes: Box::pin(changes),
        })
    }
}

impl WatcherBus for SessionBus {
    async fn host_available(&mut self) -> Result<bool, String> {
        let name = zbus::names::BusName::try_from(WATCHER).map_err(|error| error.to_string())?;
        // Ask the watcher only while it runs: a call to an absent watcher
        // could start one by D-Bus activation, and would fail anyway.
        if !self
            .dbus
            .name_has_owner(name)
            .await
            .map_err(|error| error.to_string())?
        {
            return Ok(false);
        }
        self.watcher
            .is_status_notifier_host_registered()
            .await
            .map_err(|error| error.to_string())
    }

    async fn changed(&mut self) -> Option<()> {
        self.changes.next().await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::future::Future;

    use super::*;

    /// A session bus that answers from a script: one answer per check, the
    /// first before any change.
    struct FakeBus {
        answers: VecDeque<Result<bool, String>>,
    }

    impl WatcherBus for FakeBus {
        fn host_available(&mut self) -> impl Future<Output = Result<bool, String>> {
            std::future::ready(self.answers.pop_front().expect("an answer per check"))
        }

        fn changed(&mut self) -> impl Future<Output = Option<()>> {
            std::future::ready((!self.answers.is_empty()).then_some(()))
        }
    }

    fn reports(answers: &[Result<bool, &str>]) -> Vec<bool> {
        let bus = FakeBus {
            answers: answers
                .iter()
                .map(|answer| answer.map_err(str::to_owned))
                .collect(),
        };
        let mut seen = Vec::new();
        futures::executor::block_on(monitor(bus, |present| seen.push(present)));
        seen
    }

    #[test]
    fn a_desktop_without_a_tray_reports_none() {
        assert_eq!(reports(&[Ok(false)]), [false]);
    }

    #[test]
    fn a_tray_that_comes_and_goes_is_followed() {
        // GNOME with the AppIndicator extension turned on, then off; or a
        // Plasma shell restarting.
        assert_eq!(
            reports(&[Ok(false), Ok(true), Ok(false), Ok(true)]),
            [false, true, false, true, false],
            "the bus ending last leaves no tray"
        );
    }

    #[test]
    fn a_host_that_registers_after_the_watcher_is_seen() {
        // Tributary started at login before the panel: the watcher is up,
        // but nothing shows icons until the host registers.
        assert_eq!(reports(&[Ok(false), Ok(true)]), [false, true, false]);
    }

    #[test]
    fn the_last_host_leaving_ends_the_tray_while_the_watcher_stays() {
        assert_eq!(reports(&[Ok(true), Ok(false)]), [true, false]);
    }

    #[test]
    fn changes_that_leave_the_answer_alone_report_once() {
        // A watcher handing its name to a new process, or a second host
        // registering, wakes the monitor without changing the answer.
        assert_eq!(reports(&[Ok(true), Ok(true), Ok(false)]), [true, false]);
    }

    #[test]
    fn a_bus_that_cannot_answer_reports_no_tray() {
        assert_eq!(reports(&[Err("no session bus")]), [false]);
        assert_eq!(
            reports(&[Err("access denied"), Ok(true)]),
            [false, true, false]
        );
        assert_eq!(
            reports(&[Ok(true), Err("watcher went away")]),
            [true, false]
        );
    }
}
