//! The Linux tray icon: a StatusNotifierItem with a DBusMenu, through `ksni`.
//!
//! The item registers with the watcher under the connection's unique bus
//! name instead of owning `org.kde.StatusNotifierItem-<pid>-<n>`, so the
//! Flatpak sandbox needs only `--talk-name=org.kde.StatusNotifierWatcher`
//! and no `--own-name` wildcard. `ksni` runs the D-Bus service on its own
//! thread, so its callbacks only forward requests to the GTK main thread.

use ksni::TrayMethods;
use tracing::debug;

use super::{
    menu_entries, MenuEntry, StartError, TrayCommand, TrayIcon, TrayLabels, TrayRequest, TraySetup,
    TrayState, APP_ID,
};

struct SniTray {
    labels: TrayLabels,
    state: TrayState,
    images: Vec<ksni::Icon>,
    requests: async_channel::Sender<TrayRequest>,
}

impl SniTray {
    fn send(&self, command: TrayCommand) {
        let request = TrayRequest::with_token(command, ksni::current_xdg_activation_token());
        if self.requests.try_send(request).is_err() {
            debug!(?command, "Tray request after the window stopped listening");
        }
    }
}

impl ksni::Tray for SniTray {
    fn id(&self) -> String {
        APP_ID.to_owned()
    }

    fn title(&self) -> String {
        self.labels.tooltip.clone()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::ApplicationStatus
    }

    fn icon_name(&self) -> String {
        APP_ID.to_owned()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.images.clone()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: self.labels.tooltip.clone(),
            ..Default::default()
        }
    }

    /// A click on the icon shows or hides the window.
    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(TrayCommand::ToggleWindow);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        menu_entries(&self.labels, self.state)
            .into_iter()
            .map(|entry| match entry {
                MenuEntry::Separator => ksni::MenuItem::Separator,
                MenuEntry::Item { label, command } => ksni::menu::StandardItem {
                    label: escape_mnemonics(&label),
                    activate: Box::new(move |tray: &mut Self| tray.send(command)),
                    ..Default::default()
                }
                .into(),
            })
            .collect()
    }

    /// The watcher monitor reports the watcher leaving; keep the service, so
    /// it registers again when the watcher returns.
    fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
        true
    }
}

/// DBusMenu reads `_` as a mnemonic marker; show a translated label's own
/// underscores instead.
fn escape_mnemonics(label: &str) -> String {
    label.replace('_', "__")
}

struct SniIcon {
    handle: ksni::Handle<SniTray>,
    /// Feeds the thread that publishes menu changes; dropping it ends that
    /// thread.
    updates: Option<std::sync::mpsc::Sender<TrayState>>,
}

impl TrayIcon for SniIcon {
    fn update(&mut self, state: TrayState) {
        if let Some(updates) = &self.updates {
            let _ = updates.send(state);
        }
    }
}

impl Drop for SniIcon {
    fn drop(&mut self) {
        self.updates = None;
        // Closing the connection removes the item from the watcher. The
        // request is sent at once; nothing waits for it to finish.
        drop(self.handle.shutdown());
    }
}

/// Publish each new state on a thread of its own: `ksni` resolves an update
/// only once its D-Bus thread has sent it, which the GTK thread must not wait
/// for. Only the latest of several queued states is published.
fn spawn_updater(
    handle: ksni::Handle<SniTray>,
) -> std::io::Result<std::sync::mpsc::Sender<TrayState>> {
    let (updates, pending) = std::sync::mpsc::channel::<TrayState>();
    std::thread::Builder::new()
        .name("tributary-tray".to_owned())
        .spawn(move || {
            while let Ok(mut state) = pending.recv() {
                while let Ok(newer) = pending.try_recv() {
                    state = newer;
                }
                if futures::executor::block_on(handle.update(|tray| tray.state = state)).is_none() {
                    break;
                }
            }
        })?;
    Ok(updates)
}

pub(super) async fn start(setup: TraySetup) -> Result<Box<dyn TrayIcon>, StartError> {
    let tray = SniTray {
        labels: setup.labels,
        state: setup.state,
        images: setup
            .images
            .into_iter()
            .map(|image| ksni::Icon {
                width: image.width,
                height: image.height,
                data: image.argb,
            })
            .collect(),
        requests: setup.requests,
    };
    let handle = tray
        .disable_dbus_name(true)
        .spawn()
        .await
        .map_err(|error| StartError(error.to_string()))?;
    let updates = match spawn_updater(handle.clone()) {
        Ok(updates) => Some(updates),
        Err(error) => {
            drop(handle.shutdown());
            return Err(StartError(error.to_string()));
        }
    };
    Ok(Box::new(SniIcon { handle, updates }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ksni::Tray;

    fn tray() -> (SniTray, async_channel::Receiver<TrayRequest>) {
        let (requests, received) = async_channel::unbounded();
        let tray = SniTray {
            labels: TrayLabels {
                tooltip: "Tributary".to_owned(),
                show_window: "Show Tributary".to_owned(),
                hide_window: "Hide Tributary".to_owned(),
                play: "Play".to_owned(),
                pause: "Pause".to_owned(),
                previous: "Previous".to_owned(),
                next: "Next".to_owned(),
                quit: "Quit_now".to_owned(),
            },
            state: TrayState::default(),
            images: Vec::new(),
            requests,
        };
        (tray, received)
    }

    #[test]
    fn the_item_names_the_app_icon_and_forwards_clicks() {
        let (mut tray, received) = tray();
        assert_eq!(tray.id(), APP_ID);
        assert_eq!(tray.icon_name(), APP_ID);
        assert_eq!(tray.tool_tip().title, "Tributary");
        tray.activate(0, 0);
        assert_eq!(
            received.try_recv().map(|request| request.command),
            Ok(TrayCommand::ToggleWindow)
        );
        assert!(tray.watcher_offline(ksni::OfflineReason::No));
    }

    #[test]
    fn menu_items_forward_their_command() {
        let (mut tray, received) = tray();
        let menu = tray.menu();
        assert_eq!(menu.len(), 7);
        let mut commands = Vec::new();
        for item in &menu {
            if let ksni::MenuItem::Standard(item) = item {
                (item.activate)(&mut tray);
                commands.push(received.try_recv().expect("a request").command);
            }
        }
        assert_eq!(
            commands,
            [
                TrayCommand::ToggleWindow,
                TrayCommand::PlayPause,
                TrayCommand::Previous,
                TrayCommand::Next,
                TrayCommand::Quit,
            ]
        );
        let ksni::MenuItem::Standard(quit) = &menu[6] else {
            panic!("Quit is a standard item");
        };
        assert_eq!(quit.label, "Quit__now", "underscores are not mnemonics");
    }

    #[test]
    fn a_closed_window_drops_requests_quietly() {
        let (tray, received) = tray();
        drop(received);
        tray.send(TrayCommand::Next);
    }
}
