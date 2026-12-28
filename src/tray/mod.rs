//! The tray icon: a status icon in the system tray (a StatusNotifierItem on
//! Linux, the notification area on Windows) or in the menu bar on macOS. It
//! keeps Tributary reachable while the window is hidden, so playback can go
//! on after the window closes (#436).
//!
//! This module knows nothing of GTK. Each platform backend reports what the
//! user picked as a [`TrayRequest`] through an [`async_channel::Sender`], from
//! whatever thread its platform calls it on, and the window handles the
//! requests on the GTK main thread. `docs/background-playback.md` describes
//! the backends, their failure modes, and the Flatpak permissions.

// Platforms without a tray (Android) build the shared types but use none.
#![cfg_attr(
    not(any(target_os = "linux", windows, target_os = "macos")),
    allow(dead_code)
)]

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod sni;
#[cfg(target_os = "linux")]
pub mod watcher;
#[cfg(windows)]
mod windows;

/// Whether this platform has a tray or menu bar for Tributary's icon.
pub const SUPPORTED: bool = cfg!(any(target_os = "linux", windows, target_os = "macos"));

/// Whether the icon sits in the menu bar (macOS) rather than a tray.
pub const MENU_BAR: bool = cfg!(target_os = "macos");

/// The application ID, which also names the icon in the desktop's theme.
// Only the StatusNotifierItem backend (Linux) names its icon and checks
// activation tokens; Windows and macOS menus are native.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const APP_ID: &str = "io.github.jm2.tributary";

/// The longest XDG activation token passed on to the window. Real tokens are
/// a few dozen characters; anything longer is not one.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const MAX_ACTIVATION_TOKEN_BYTES: usize = 256;

/// What the user picked from the icon or its menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    /// Show the window if it is hidden, otherwise hide it.
    ToggleWindow,
    PlayPause,
    Previous,
    Next,
    Quit,
}

// Only the native menus of Windows and macOS carry IDs.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
impl TrayCommand {
    const ALL: [Self; 5] = [
        Self::ToggleWindow,
        Self::PlayPause,
        Self::Previous,
        Self::Next,
        Self::Quit,
    ];

    /// The command's nonzero ID, which native menus carry for an item.
    pub fn id(self) -> u8 {
        match self {
            Self::ToggleWindow => 1,
            Self::PlayPause => 2,
            Self::Previous => 3,
            Self::Next => 4,
            Self::Quit => 5,
        }
    }

    /// The command a native menu item's ID names, if any.
    pub fn from_id(id: i64) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|command| i64::from(command.id()) == id)
    }
}

/// A [`TrayCommand`], with the XDG activation token the desktop sent with it,
/// if any. On Wayland, a window may only raise itself with such a token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayRequest {
    pub command: TrayCommand,
    pub activation_token: Option<String>,
}

impl TrayRequest {
    /// A request without an activation token.
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    pub const fn new(command: TrayCommand) -> Self {
        Self {
            command,
            activation_token: None,
        }
    }

    /// A request carrying `token`, which any session bus peer can supply, so
    /// it is kept only when it looks like a token: printable ASCII, and short.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn with_token(command: TrayCommand, token: Option<String>) -> Self {
        Self {
            command,
            activation_token: token.filter(|token| {
                !token.is_empty()
                    && token.len() <= MAX_ACTIVATION_TOKEN_BYTES
                    && token.bytes().all(|byte| byte.is_ascii_graphic())
            }),
        }
    }
}

/// What the icon's menu reflects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrayState {
    pub window_visible: bool,
    pub playing: bool,
}

/// The icon's text, already translated. Labels carry no mnemonics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayLabels {
    pub tooltip: String,
    pub show_window: String,
    pub hide_window: String,
    pub play: String,
    pub pause: String,
    pub previous: String,
    pub next: String,
    pub quit: String,
}

/// One line of the icon's menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuEntry {
    Item { label: String, command: TrayCommand },
    Separator,
}

/// The icon's menu for `state`, the same on every platform: show or hide the
/// window, the transport controls, and Quit.
pub fn menu_entries(labels: &TrayLabels, state: TrayState) -> Vec<MenuEntry> {
    let item = |label: &str, command| MenuEntry::Item {
        label: label.to_owned(),
        command,
    };
    vec![
        item(
            if state.window_visible {
                &labels.hide_window
            } else {
                &labels.show_window
            },
            TrayCommand::ToggleWindow,
        ),
        MenuEntry::Separator,
        item(
            if state.playing {
                &labels.pause
            } else {
                &labels.play
            },
            TrayCommand::PlayPause,
        ),
        item(&labels.previous, TrayCommand::Previous),
        item(&labels.next, TrayCommand::Next),
        MenuEntry::Separator,
        item(&labels.quit, TrayCommand::Quit),
    ]
}

/// One size of the application icon: straight-alpha ARGB32 pixels in network
/// byte order (A, R, G, B), row by row, as StatusNotifierItem expects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IconImage {
    pub width: i32,
    pub height: i32,
    pub argb: Vec<u8>,
}

/// Everything a backend needs to show the icon.
pub struct TraySetup {
    pub labels: TrayLabels,
    pub state: TrayState,
    /// The application icon, for desktops that cannot find it by name.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub images: Vec<IconImage>,
    pub requests: async_channel::Sender<TrayRequest>,
    /// Told whether an icon that started still shows, each time that may
    /// have changed. Only the Windows notification area, which can refuse
    /// the icon again when Explorer restarts, sends anything; an icon that
    /// was never reported gone shows.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub shown: async_channel::Sender<bool>,
}

/// A shown icon. Dropping it removes the icon.
pub trait TrayIcon {
    /// Show `state` in the icon's menu.
    fn update(&mut self, state: TrayState);
}

/// Why the icon could not be shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartError(pub String);

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Show the icon. Call on the GTK main thread: the macOS menu bar belongs to
/// the main thread.
// Only the Linux backend has anything to wait for.
#[cfg_attr(not(target_os = "linux"), allow(clippy::unused_async))]
pub async fn start(setup: TraySetup) -> Result<Box<dyn TrayIcon>, StartError> {
    #[cfg(target_os = "linux")]
    return sni::start(setup).await;
    #[cfg(windows)]
    return windows::start(setup);
    #[cfg(target_os = "macos")]
    return macos::start(setup);
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        let _ = setup;
        Err(StartError("this platform has no tray".to_owned()))
    }
}

/// Report, now and whenever it changes, whether the desktop shows tray icons.
///
/// Windows and macOS always do. On Linux this follows the session bus's
/// StatusNotifierWatcher, and returns only if the session bus fails.
#[cfg_attr(not(target_os = "linux"), allow(clippy::unused_async))]
pub async fn watch_host(report: impl FnMut(bool)) {
    #[cfg(target_os = "linux")]
    watcher::watch_session_bus(report).await;
    #[cfg(not(target_os = "linux"))]
    {
        let mut report = report;
        report(SUPPORTED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels() -> TrayLabels {
        TrayLabels {
            tooltip: "Tributary".to_owned(),
            show_window: "Show Tributary".to_owned(),
            hide_window: "Hide Tributary".to_owned(),
            play: "Play".to_owned(),
            pause: "Pause".to_owned(),
            previous: "Previous".to_owned(),
            next: "Next".to_owned(),
            quit: "Quit".to_owned(),
        }
    }

    fn items(entries: &[MenuEntry]) -> Vec<(&str, TrayCommand)> {
        entries
            .iter()
            .filter_map(|entry| match entry {
                MenuEntry::Item { label, command } => Some((label.as_str(), *command)),
                MenuEntry::Separator => None,
            })
            .collect()
    }

    #[test]
    fn the_menu_offers_the_window_the_transport_and_quit() {
        let entries = menu_entries(&labels(), TrayState::default());
        assert_eq!(
            items(&entries),
            [
                ("Show Tributary", TrayCommand::ToggleWindow),
                ("Play", TrayCommand::PlayPause),
                ("Previous", TrayCommand::Previous),
                ("Next", TrayCommand::Next),
                ("Quit", TrayCommand::Quit),
            ]
        );
        assert_eq!(entries[1], MenuEntry::Separator);
        assert_eq!(entries[5], MenuEntry::Separator);
        assert_eq!(entries.len(), 7);
    }

    #[test]
    fn the_menu_follows_the_window_and_playback() {
        let state = TrayState {
            window_visible: true,
            playing: true,
        };
        let entries = menu_entries(&labels(), state);
        let items = items(&entries);
        assert_eq!(items[0], ("Hide Tributary", TrayCommand::ToggleWindow));
        assert_eq!(items[1], ("Pause", TrayCommand::PlayPause));
    }

    #[test]
    fn only_plausible_activation_tokens_are_kept() {
        let token = |raw: &str| {
            TrayRequest::with_token(TrayCommand::ToggleWindow, Some(raw.to_owned()))
                .activation_token
        };
        assert_eq!(
            token("kwin-12345_TIME67890").as_deref(),
            Some("kwin-12345_TIME67890")
        );
        assert_eq!(token(""), None);
        assert_eq!(token("has space"), None);
        assert_eq!(token("new\nline"), None);
        assert_eq!(token("é"), None);
        assert_eq!(
            token(&"a".repeat(MAX_ACTIVATION_TOKEN_BYTES)).map(|t| t.len()),
            Some(256)
        );
        assert_eq!(token(&"a".repeat(MAX_ACTIVATION_TOKEN_BYTES + 1)), None);
        assert_eq!(
            TrayRequest::with_token(TrayCommand::Quit, None),
            TrayRequest::new(TrayCommand::Quit)
        );
    }

    #[test]
    fn native_menu_ids_name_each_command_once() {
        for command in TrayCommand::ALL {
            assert_ne!(command.id(), 0, "0 is no item");
            assert_eq!(TrayCommand::from_id(i64::from(command.id())), Some(command));
        }
        assert_eq!(TrayCommand::from_id(0), None);
        assert_eq!(TrayCommand::from_id(6), None);
        assert_eq!(TrayCommand::from_id(-1), None);
    }

    #[test]
    fn start_errors_read_as_their_reason() {
        assert_eq!(
            StartError("no watcher".to_owned()).to_string(),
            "no watcher"
        );
    }
}
