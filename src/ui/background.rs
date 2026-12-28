//! Background playback (#436).
//!
//! With Preferences → Show in System Tray on (Show in Menu Bar on macOS),
//! Tributary shows a tray icon, and closing the window hides it instead of
//! quitting, so playback goes on. Quitting (Ctrl+Q or the main menu, the
//! icon's menu, the desktop's media controls, or a termination signal) still
//! runs the full shutdown. With the setting off, or where no tray can be
//! shown, closing the window quits, as it always has: the window never
//! disappears without an icon to bring it back.
//!
//! The icon itself lives in [`crate::tray`]; this module decides what a close
//! request does and acts on the icon's requests on the GTK main thread.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use futures::future::LocalBoxFuture;
use gtk::{gio, glib};
use tracing::{info, warn};

use crate::tray::{
    IconImage, StartError, TrayCommand, TrayIcon, TrayLabels, TrayRequest, TraySetup, TrayState,
};

thread_local! {
    /// Set once a quit has been asked for: from then on a close request
    /// shuts down even while the tray icon shows.
    static QUIT_REQUESTED: Cell<bool> = const { Cell::new(false) };
}

/// Make the next close request shut Tributary down. The application's quit
/// action calls this before it closes the window.
pub fn request_quit() {
    QUIT_REQUESTED.set(true);
}

fn quit_requested() -> bool {
    QUIT_REQUESTED.get()
}

/// What a close request does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseAction {
    /// Hide the window and keep playing.
    Hide,
    /// Shut down and close the window.
    Quit,
}

/// A close request hides the window only while the tray icon shows, so the
/// window can be brought back, and only when nobody asked to quit.
pub const fn close_action(tray_shown: bool, quit_requested: bool) -> CloseAction {
    if tray_shown && !quit_requested {
        CloseAction::Hide
    } else {
        CloseAction::Quit
    }
}

/// Whether the icon should show: the setting is on, the desktop shows tray
/// icons, and Tributary is not shutting down.
const fn icon_wanted(enabled: bool, host: Option<bool>, quitting: bool) -> bool {
    enabled && matches!(host, Some(true)) && !quitting
}

/// How the Preferences switch looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowState {
    /// Off and unavailable, the switch cannot be turned on; on, it can
    /// always be turned off.
    pub sensitive: bool,
    pub subtitle_key: &'static str,
}

/// The Preferences switch for `enabled`, given whether the desktop shows
/// tray icons (`None` until known) and whether showing the icon failed.
pub const fn row_state(enabled: bool, host: Option<bool>, start_failed: bool) -> RowState {
    if matches!(host, Some(false)) {
        RowState {
            sensitive: enabled,
            subtitle_key: "preferences.tray_unavailable",
        }
    } else if enabled && start_failed {
        RowState {
            sensitive: true,
            subtitle_key: "preferences.tray_failed",
        }
    } else if crate::tray::MENU_BAR {
        RowState {
            sensitive: true,
            subtitle_key: "preferences.menu_bar_subtitle",
        }
    } else {
        RowState {
            sensitive: true,
            subtitle_key: "preferences.tray_subtitle",
        }
    }
}

/// The icon's labels in `locale`.
pub fn labels(locale: &str) -> TrayLabels {
    let text = |key: &str| rust_i18n::t!(key, locale = locale).into_owned();
    TrayLabels {
        tooltip: "Tributary".to_owned(),
        show_window: text("tray.show_window"),
        hide_window: text("tray.hide_window"),
        play: text("header.play"),
        pause: text("header.pause"),
        previous: text("header.previous"),
        next: text("header.next"),
        quit: text("tray.quit"),
    }
}

/// The application icon for StatusNotifierItem hosts that cannot find it by
/// name, such as a build run from the source tree.
pub fn icon_images() -> Vec<IconImage> {
    if !cfg!(target_os = "linux") {
        return Vec::new();
    }
    [
        &include_bytes!("../../data/icons/hicolor/24x24/apps/io.github.jm2.tributary.png")[..],
        include_bytes!("../../data/icons/hicolor/32x32/apps/io.github.jm2.tributary.png"),
        include_bytes!("../../data/icons/hicolor/48x48/apps/io.github.jm2.tributary.png"),
    ]
    .into_iter()
    .filter_map(|png| {
        let texture = gtk::gdk::Texture::from_bytes(&glib::Bytes::from_static(png))
            .inspect_err(|error| warn!(%error, "Could not read the bundled tray icon"))
            .ok()?;
        Some(argb_image(&texture))
    })
    .collect()
}

/// `texture` as StatusNotifierItem pixels: straight alpha, A R G B bytes.
fn argb_image(texture: &gtk::gdk::Texture) -> IconImage {
    let mut downloader = gtk::gdk::TextureDownloader::new(texture);
    downloader.set_format(gtk::gdk::MemoryFormat::A8r8g8b8);
    let (bytes, stride) = downloader.download_bytes();
    let (width, height) = (texture.width(), texture.height());
    let row = usize::try_from(width).unwrap_or(0) * 4;
    let argb = bytes
        .chunks(stride.max(1))
        .take(usize::try_from(height).unwrap_or(0))
        .flat_map(|line| &line[..row.min(line.len())])
        .copied()
        .collect();
    IconImage {
        width,
        height,
        argb,
    }
}

/// Where the icon comes from: the platform's tray, or a test's stand-in.
pub trait TrayBackend {
    /// Report, on the GTK main thread, whether the desktop shows tray icons,
    /// now and whenever that changes.
    fn watch_host(&self, report: Box<dyn FnMut(bool)>);
    /// Show the icon.
    fn start(
        &self,
        setup: TraySetup,
    ) -> LocalBoxFuture<'static, Result<Box<dyn TrayIcon>, StartError>>;
}

/// The platform's own tray: [`crate::tray`].
pub struct PlatformTray;

impl TrayBackend for PlatformTray {
    fn watch_host(&self, report: Box<dyn FnMut(bool)>) {
        glib::spawn_future_local(crate::tray::watch_host(report));
    }

    fn start(
        &self,
        setup: TraySetup,
    ) -> LocalBoxFuture<'static, Result<Box<dyn TrayIcon>, StartError>> {
        Box::pin(crate::tray::start(setup))
    }
}

/// What the icon's menu items do, besides showing and hiding the window.
pub struct Commands {
    pub play_pause: Box<dyn Fn()>,
    pub previous: Box<dyn Fn()>,
    pub next: Box<dyn Fn()>,
    /// The application's full quit.
    pub quit: Box<dyn Fn()>,
}

impl Commands {
    /// The header's playback buttons, so the icon does exactly what they do,
    /// and the application's `quit` action.
    pub fn from_header(
        app: &adw::Application,
        play: &gtk::Button,
        previous: &gtk::Button,
        next: &gtk::Button,
    ) -> Self {
        let click = |button: &gtk::Button| -> Box<dyn Fn()> {
            let button = button.downgrade();
            Box::new(move || {
                // An inert window (its close drain has started) takes no
                // playback commands, whatever their source.
                if let Some(button) = button.upgrade().filter(|button| button.is_sensitive()) {
                    button.emit_clicked();
                }
            })
        };
        let app = app.downgrade();
        Self {
            play_pause: click(play),
            previous: click(previous),
            next: click(next),
            quit: Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.activate_action("quit", None);
                }
            }),
        }
    }
}

/// Told that the Preferences switch's state may have changed; returns
/// whether it wants to be told again.
type StatusListener = Box<dyn Fn(&Background) -> bool>;

/// Keeps Tributary playing while its window is hidden, and the tray icon
/// that brings it back.
#[derive(Clone)]
pub struct Background(Rc<Inner>);

struct Inner {
    app: gio::Application,
    window: glib::WeakRef<gtk::Window>,
    backend: Box<dyn TrayBackend>,
    commands: Commands,
    labels: TrayLabels,
    images: Vec<IconImage>,
    requests: async_channel::Sender<TrayRequest>,
    enabled: Cell<bool>,
    /// Whether the desktop shows tray icons; `None` until reported.
    host: Cell<Option<bool>>,
    watching_host: Cell<bool>,
    icon: RefCell<Option<Box<dyn TrayIcon>>>,
    /// Whether `icon` is in the tray. A backend can lose a started icon
    /// (Explorer restarting refuses it) and get it back.
    icon_showing: Cell<bool>,
    starting: Cell<bool>,
    /// The last start failed; cleared when the setting or the host changes.
    start_failed: Cell<bool>,
    /// Bumped whenever the icon goes away, so a start that finishes after
    /// that is discarded.
    generation: Cell<u64>,
    quitting: Cell<bool>,
    playing: Cell<bool>,
    /// Keeps the application running while no window shows.
    hold: RefCell<Option<gio::ApplicationHoldGuard>>,
    /// Windows hidden along with the main window, shown again with it.
    hidden_with_window: RefCell<Vec<glib::WeakRef<gtk::Window>>>,
    /// Called when the switch's state may have changed. Each returns whether
    /// it wants further calls.
    status_listeners: RefCell<Vec<StatusListener>>,
}

impl Background {
    pub fn new(
        app: &impl IsA<gio::Application>,
        window: &impl IsA<gtk::Window>,
        backend: Box<dyn TrayBackend>,
        enabled: bool,
        commands: Commands,
        labels: TrayLabels,
        images: Vec<IconImage>,
    ) -> Self {
        let (requests, received) = async_channel::unbounded();
        let background = Self(Rc::new(Inner {
            app: app.clone().upcast(),
            window: window.upcast_ref::<gtk::Window>().downgrade(),
            backend,
            commands,
            labels,
            images,
            requests,
            enabled: Cell::new(enabled && crate::tray::SUPPORTED),
            host: Cell::new(None),
            watching_host: Cell::new(false),
            icon: RefCell::new(None),
            icon_showing: Cell::new(false),
            starting: Cell::new(false),
            start_failed: Cell::new(false),
            generation: Cell::new(0),
            quitting: Cell::new(false),
            playing: Cell::new(false),
            hold: RefCell::new(None),
            hidden_with_window: RefCell::new(Vec::new()),
            status_listeners: RefCell::new(Vec::new()),
        }));

        let weak = background.downgrade();
        glib::spawn_future_local(async move {
            while let Ok(request) = received.recv().await {
                let Some(background) = upgrade(&weak) else {
                    break;
                };
                background.handle(&request);
            }
        });

        // However the window comes back (the icon, launching Tributary
        // again, MPRIS Raise, opening a file), bring back what was hidden
        // with it.
        let weak = background.downgrade();
        window
            .upcast_ref::<gtk::Window>()
            .connect_visible_notify(move |window| {
                if let Some(background) = upgrade(&weak) {
                    if window.is_visible() {
                        background.window_shown();
                    }
                }
            });

        if background.0.enabled.get() {
            background.watch_host();
        }
        background
    }

    fn downgrade(&self) -> Weak<Inner> {
        Rc::downgrade(&self.0)
    }

    /// Whether the icon shows, so closing the window would hide it.
    pub fn tray_shown(&self) -> bool {
        self.0.icon.borrow().is_some() && self.0.icon_showing.get()
    }

    /// Whether the setting is on.
    #[cfg(all(test, not(target_os = "macos")))]
    fn enabled(&self) -> bool {
        self.0.enabled.get()
    }

    /// The Preferences switch's state.
    pub fn row_state(&self) -> RowState {
        // An icon the tray refused again is reported like a failed start.
        let lost = self.0.icon.borrow().is_some() && !self.0.icon_showing.get();
        row_state(
            self.0.enabled.get(),
            self.0.host.get(),
            self.0.start_failed.get() || lost,
        )
    }

    /// Call `listener` whenever the switch's state may have changed, for as
    /// long as it returns `true`.
    pub fn connect_status_changed(&self, listener: impl Fn(&Self) -> bool + 'static) {
        self.0
            .status_listeners
            .borrow_mut()
            .push(Box::new(listener));
    }

    fn status_changed(&self) {
        let listeners = std::mem::take(&mut *self.0.status_listeners.borrow_mut());
        let mut kept: Vec<_> = listeners
            .into_iter()
            .filter(|listener| listener(self))
            .collect();
        // Keep any listener added while these ran.
        let mut listeners = self.0.status_listeners.borrow_mut();
        kept.append(&mut listeners);
        *listeners = kept;
    }

    /// Start following whether the desktop shows tray icons, once.
    pub fn watch_host(&self) {
        if self.0.watching_host.replace(true) {
            return;
        }
        let weak = self.downgrade();
        self.0.backend.watch_host(Box::new(move |present| {
            if let Some(background) = upgrade(&weak) {
                background.host_changed(present);
            }
        }));
    }

    fn host_changed(&self, present: bool) {
        if self.0.host.replace(Some(present)) == Some(present) {
            return;
        }
        info!(present, "Tray host changed");
        self.0.start_failed.set(false);
        self.refresh();
        self.status_changed();
    }

    /// Turn the setting on or off.
    pub fn set_enabled(&self, enabled: bool) {
        let enabled = enabled && crate::tray::SUPPORTED;
        if self.0.enabled.replace(enabled) == enabled {
            return;
        }
        self.0.start_failed.set(false);
        if enabled {
            self.watch_host();
        }
        self.refresh();
        self.status_changed();
    }

    /// Show or remove the icon to match the setting, the host, and shutdown.
    fn refresh(&self) {
        let wanted = icon_wanted(
            self.0.enabled.get(),
            self.0.host.get(),
            self.0.quitting.get(),
        );
        if !wanted {
            self.remove_icon();
            return;
        }
        // An icon that exists but is not showing is the backend's to bring
        // back; starting another would add a second.
        if self.0.icon.borrow().is_some() || self.0.starting.get() || self.0.start_failed.get() {
            return;
        }
        self.start_icon();
    }

    fn start_icon(&self) {
        self.0.starting.set(true);
        let generation = self.0.generation.get();
        let (shown, shown_changes) = async_channel::unbounded();
        let setup = TraySetup {
            labels: self.0.labels.clone(),
            state: self.tray_state(),
            images: self.0.images.clone(),
            requests: self.0.requests.clone(),
            shown,
        };
        let started = self.0.backend.start(setup);
        let weak = self.downgrade();
        glib::spawn_future_local(async move {
            let result = started.await;
            let Some(background) = upgrade(&weak) else {
                return;
            };
            background.0.starting.set(false);
            if background.0.generation.get() != generation {
                // Turned off, or shutting down, while starting; dropping the
                // icon removes it.
                drop(result);
                background.refresh();
                return;
            }
            match result {
                Ok(mut icon) => {
                    info!("Tray icon shown");
                    // The window may have shown or hidden meanwhile.
                    icon.update(background.tray_state());
                    *background.0.icon.borrow_mut() = Some(icon);
                    background.0.icon_showing.set(true);
                    background.follow_icon(generation, shown_changes);
                }
                Err(error) => {
                    warn!(%error, "Could not show the tray icon; closing the window quits");
                    background.0.start_failed.set(true);
                }
            }
            background.status_changed();
        });
    }

    /// Follow whether the icon started at `generation` still shows, until
    /// it goes away.
    fn follow_icon(&self, generation: u64, changes: async_channel::Receiver<bool>) {
        let weak = self.downgrade();
        glib::spawn_future_local(async move {
            // Ends when the icon is dropped, which drops its sender.
            while let Ok(showing) = changes.recv().await {
                let Some(background) = upgrade(&weak) else {
                    return;
                };
                if background.0.generation.get() != generation {
                    return;
                }
                background.icon_showing_changed(showing);
            }
        });
    }

    fn icon_showing_changed(&self, showing: bool) {
        if self.0.icon_showing.replace(showing) == showing {
            return;
        }
        if showing {
            info!("Tray icon shown again");
        } else {
            warn!("The tray dropped the icon; closing the window quits until it is back");
            // Nothing could bring a hidden window back now.
            self.show_hidden_window();
        }
        self.status_changed();
    }

    fn show_hidden_window(&self) {
        if let Some(window) = self.window() {
            if !window.is_visible() && !self.0.quitting.get() {
                self.show_window(None);
            }
        }
    }

    fn remove_icon(&self) {
        self.0
            .generation
            .set(self.0.generation.get().wrapping_add(1));
        let icon = self.0.icon.borrow_mut().take();
        if icon.is_some() {
            info!("Tray icon removed");
        }
        drop(icon);
        self.0.icon_showing.set(false);
        // Nothing could bring a hidden window back now.
        self.show_hidden_window();
    }

    fn window(&self) -> Option<gtk::Window> {
        self.0.window.upgrade()
    }

    fn tray_state(&self) -> TrayState {
        TrayState {
            window_visible: self.window().is_some_and(|window| window.is_visible()),
            playing: self.0.playing.get(),
        }
    }

    fn update_icon(&self) {
        let state = self.tray_state();
        if let Some(icon) = self.0.icon.borrow_mut().as_mut() {
            icon.update(state);
        }
    }

    /// Show `playing` in the icon's menu.
    pub fn set_playing(&self, playing: bool) {
        if self.0.playing.replace(playing) != playing {
            self.update_icon();
        }
    }

    /// Decide a close request: hide the window, or end the background mode
    /// and run `quit`, the full shutdown.
    pub fn close_requested(&self, quit: impl FnOnce()) -> glib::Propagation {
        match close_action(self.tray_shown(), quit_requested()) {
            CloseAction::Hide => self.hide_window(),
            CloseAction::Quit => {
                self.begin_quit();
                quit();
            }
        }
        glib::Propagation::Stop
    }

    /// Hide the window, and the windows over it, and keep running.
    fn hide_window(&self) {
        let Some(window) = self.window() else {
            return;
        };
        let over: Vec<gtk::Window> = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|toplevel| toplevel.downcast::<gtk::Window>().ok())
            .filter(|other| other.is_visible() && other.transient_for().as_ref() == Some(&window))
            .collect();
        for other in &over {
            other.set_visible(false);
        }
        *self.0.hidden_with_window.borrow_mut() = over.iter().map(ObjectExt::downgrade).collect();
        if self.0.hold.borrow().is_none() {
            *self.0.hold.borrow_mut() = Some(self.0.app.hold());
        }
        window.set_visible(false);
        info!("Window hidden; playback continues in the background");
        self.update_icon();
    }

    /// Show the window, raising it with `activation_token` where Wayland
    /// needs one.
    pub fn show_window(&self, activation_token: Option<&str>) {
        let Some(window) = self.window() else {
            return;
        };
        if let Some(token) = activation_token {
            window.set_startup_id(token);
        }
        window.present();
    }

    /// The window became visible: release the hold, bring back the windows
    /// hidden with it, and update the menu.
    fn window_shown(&self) {
        self.0.hold.borrow_mut().take();
        let hidden = std::mem::take(&mut *self.0.hidden_with_window.borrow_mut());
        for other in hidden.iter().filter_map(glib::WeakRef::upgrade) {
            other.present();
        }
        self.update_icon();
    }

    /// The full shutdown has begun: remove the icon and stop holding the
    /// application, so it exits once the window closes.
    pub fn begin_quit(&self) {
        if self.0.quitting.replace(true) {
            return;
        }
        self.remove_icon();
        self.0.hold.borrow_mut().take();
        self.status_changed();
    }

    fn handle(&self, request: &TrayRequest) {
        if self.0.quitting.get() {
            return;
        }
        match request.command {
            TrayCommand::ToggleWindow => match self.window() {
                Some(window) if window.is_visible() && self.tray_shown() => self.hide_window(),
                Some(_) => self.show_window(request.activation_token.as_deref()),
                None => {}
            },
            TrayCommand::PlayPause => (self.0.commands.play_pause)(),
            TrayCommand::Previous => (self.0.commands.previous)(),
            TrayCommand::Next => (self.0.commands.next)(),
            TrayCommand::Quit => (self.0.commands.quit)(),
        }
    }

    /// Whether the application is held running for a hidden window.
    #[cfg(all(test, not(target_os = "macos")))]
    fn holds_application(&self) -> bool {
        self.0.hold.borrow().is_some()
    }

    /// A sender for the icon's requests, as a backend would get.
    #[cfg(all(test, not(target_os = "macos")))]
    fn requests(&self) -> async_channel::Sender<TrayRequest> {
        self.0.requests.clone()
    }
}

fn upgrade(weak: &Weak<Inner>) -> Option<Background> {
    weak.upgrade().map(Background)
}

/// Preferences → Background Playback: the Show in System Tray switch (Show
/// in Menu Bar on macOS). `None` where there is no tray, as on Android,
/// which keeps playing in the background anyway.
pub fn preferences_group(
    background: &Background,
    config: &Rc<RefCell<super::preferences::AppConfig>>,
    saves: &super::preferences::ConfigSaveQueue,
    locale: &str,
) -> Option<adw::PreferencesGroup> {
    if !crate::tray::SUPPORTED {
        return None;
    }
    let group = adw::PreferencesGroup::builder()
        .title(rust_i18n::t!("preferences.background_playback", locale = locale).as_ref())
        .build();
    let title = if crate::tray::MENU_BAR {
        rust_i18n::t!("preferences.menu_bar_title", locale = locale)
    } else {
        rust_i18n::t!("preferences.tray_title", locale = locale)
    };
    let row = adw::SwitchRow::builder()
        .title(title.as_ref())
        .active(config.borrow().show_in_tray)
        .build();
    let locale = locale.to_owned();
    show_row_state(&row, background.row_state(), &locale);
    {
        let (config, saves, background) = (config.clone(), saves.clone(), background.clone());
        row.connect_active_notify(move |row| {
            let active = row.is_active();
            config.borrow_mut().show_in_tray = active;
            saves.schedule();
            background.set_enabled(active);
        });
    }
    {
        let row = row.downgrade();
        background.connect_status_changed(move |background| {
            row.upgrade().is_some_and(|row| {
                show_row_state(&row, background.row_state(), &locale);
                true
            })
        });
    }
    // Whether the desktop shows tray icons decides the row's state.
    background.watch_host();
    group.add(&row);
    Some(group)
}

fn show_row_state(row: &adw::SwitchRow, state: RowState, locale: &str) {
    row.set_sensitive(state.sensitive);
    row.set_subtitle(rust_i18n::t!(state.subtitle_key, locale = locale).as_ref());
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Forget an earlier quit request, so another test starts afresh.
    pub fn reset_quit_request() {
        QUIT_REQUESTED.set(false);
    }

    #[test]
    fn closing_hides_only_while_the_icon_shows_and_nobody_quits() {
        assert_eq!(close_action(true, false), CloseAction::Hide);
        assert_eq!(close_action(true, true), CloseAction::Quit);
        assert_eq!(close_action(false, false), CloseAction::Quit);
        assert_eq!(close_action(false, true), CloseAction::Quit);
    }

    #[test]
    fn the_icon_shows_only_when_on_available_and_running() {
        assert!(icon_wanted(true, Some(true), false));
        assert!(!icon_wanted(false, Some(true), false), "off by default");
        assert!(
            !icon_wanted(true, Some(false), false),
            "no tray on this desktop"
        );
        assert!(!icon_wanted(true, None, false), "not known yet");
        assert!(!icon_wanted(true, Some(true), true), "shutting down");
    }

    #[test]
    fn the_switch_explains_a_desktop_without_a_tray() {
        let usual = if crate::tray::MENU_BAR {
            "preferences.menu_bar_subtitle"
        } else {
            "preferences.tray_subtitle"
        };
        for host in [None, Some(true)] {
            for enabled in [false, true] {
                assert_eq!(
                    row_state(enabled, host, false),
                    RowState {
                        sensitive: true,
                        subtitle_key: usual
                    }
                );
            }
        }
        // Off, it cannot be turned on; on, it can still be turned off.
        assert_eq!(
            row_state(false, Some(false), false),
            RowState {
                sensitive: false,
                subtitle_key: "preferences.tray_unavailable"
            }
        );
        assert_eq!(
            row_state(true, Some(false), true),
            RowState {
                sensitive: true,
                subtitle_key: "preferences.tray_unavailable"
            }
        );
        assert_eq!(
            row_state(true, Some(true), true),
            RowState {
                sensitive: true,
                subtitle_key: "preferences.tray_failed"
            }
        );
        assert_eq!(row_state(false, Some(true), true).subtitle_key, usual);
    }

    #[test]
    fn labels_follow_the_locale_without_mnemonics() {
        let english = labels("en");
        assert_eq!(english.show_window, "Show Tributary");
        assert_eq!(english.hide_window, "Hide Tributary");
        assert_eq!(english.play, "Play");
        assert_eq!(english.quit, "Quit Tributary");
        assert_eq!(english.tooltip, "Tributary");
        for locale in rust_i18n::available_locales!() {
            let labels = labels(&locale);
            for label in [
                &labels.show_window,
                &labels.hide_window,
                &labels.play,
                &labels.pause,
                &labels.previous,
                &labels.next,
                &labels.quit,
            ] {
                assert!(!label.contains('_'), "{locale}: {label} has a mnemonic");
            }
        }
        assert_ne!(labels("de").show_window, english.show_window);
    }

    #[test]
    fn a_quit_request_is_remembered() {
        reset_quit_request();
        assert!(!quit_requested());
        request_quit();
        assert!(quit_requested());
        reset_quit_request();
    }
}

/// GTK-touching contracts folded into the crate's single consolidated
/// GTK-initializing test (browser.rs `gtk_widget_contracts_hold_on_one_session`);
/// see `ui::widget_test_session`. Mirrors the caller's macOS gate so these
/// helpers are never dead code there.
#[cfg(all(test, not(target_os = "macos")))]
pub mod widget_tests {
    use super::*;

    #[derive(Default)]
    struct Log {
        starts: usize,
        updates: Vec<TrayState>,
        removed: usize,
        report: Option<Box<dyn FnMut(bool)>>,
        /// The last started icon's `TraySetup::shown`.
        shown: Option<async_channel::Sender<bool>>,
        fail_start: bool,
        played: usize,
        previous: usize,
        next: usize,
        quits: usize,
    }

    /// A tray that records what the window asks of it.
    struct FakeTray(Rc<RefCell<Log>>);

    struct FakeIcon(Rc<RefCell<Log>>);

    impl TrayIcon for FakeIcon {
        fn update(&mut self, state: TrayState) {
            self.0.borrow_mut().updates.push(state);
        }
    }

    impl Drop for FakeIcon {
        fn drop(&mut self) {
            self.0.borrow_mut().removed += 1;
        }
    }

    impl TrayBackend for FakeTray {
        fn watch_host(&self, report: Box<dyn FnMut(bool)>) {
            self.0.borrow_mut().report = Some(report);
        }

        fn start(
            &self,
            setup: TraySetup,
        ) -> LocalBoxFuture<'static, Result<Box<dyn TrayIcon>, StartError>> {
            let mut log = self.0.borrow_mut();
            log.starts += 1;
            assert_eq!(setup.labels.quit, "Quit Tributary");
            let result: Result<Box<dyn TrayIcon>, StartError> = if log.fail_start {
                Err(StartError("refused".to_owned()))
            } else {
                log.shown = Some(setup.shown);
                Ok(Box::new(FakeIcon(self.0.clone())))
            };
            Box::pin(std::future::ready(result))
        }
    }

    fn report_host(log: &Rc<RefCell<Log>>, present: bool) {
        let mut report = log.borrow_mut().report.take().expect("watching the host");
        report(present);
        log.borrow_mut().report = Some(report);
        settle();
    }

    fn settle() {
        let context = glib::MainContext::ref_thread_default();
        while context.iteration(false) {}
    }

    struct Fixture {
        app: gio::Application,
        window: gtk::Window,
        background: Background,
        log: Rc<RefCell<Log>>,
        shutdowns: Rc<Cell<usize>>,
    }

    fn fixture(enabled: bool) -> Fixture {
        tests::reset_quit_request();
        let app = gio::Application::new(
            Some("io.github.jm2.tributary.BackgroundTest"),
            gio::ApplicationFlags::NON_UNIQUE,
        );
        let window = gtk::Window::new();
        let log = Rc::new(RefCell::new(Log::default()));
        let commands = {
            let (play, previous, next, quit) = (log.clone(), log.clone(), log.clone(), log.clone());
            let window = window.downgrade();
            Commands {
                play_pause: Box::new(move || play.borrow_mut().played += 1),
                previous: Box::new(move || previous.borrow_mut().previous += 1),
                next: Box::new(move || next.borrow_mut().next += 1),
                // What the application's quit action does.
                quit: Box::new(move || {
                    quit.borrow_mut().quits += 1;
                    request_quit();
                    if let Some(window) = window.upgrade() {
                        window.close();
                    }
                }),
            }
        };
        let background = Background::new(
            &app,
            &window,
            Box::new(FakeTray(log.clone())),
            enabled,
            commands,
            labels("en"),
            Vec::new(),
        );
        // The window's close request, as `build_window` wires it.
        let shutdowns = Rc::new(Cell::new(0));
        {
            let (background, shutdowns) = (background.clone(), shutdowns.clone());
            window.connect_close_request(move |_| {
                background.close_requested(|| shutdowns.set(shutdowns.get() + 1))
            });
        }
        window.present();
        settle();
        Fixture {
            app,
            window,
            background,
            log,
            shutdowns,
        }
    }

    fn request(fixture: &Fixture, command: TrayCommand) {
        fixture
            .background
            .requests()
            .try_send(TrayRequest::new(command))
            .expect("the window listens");
        settle();
    }

    /// With the tray on, closing the window hides it, with the window over
    /// it, and keeps the application running; the icon brings both back and
    /// drives playback; quitting runs the full shutdown.
    pub fn closing_hides_to_the_tray_and_quit_shuts_down() {
        let fixture = fixture(true);
        let Fixture {
            app: _app,
            window,
            background,
            log,
            shutdowns,
        } = &fixture;
        assert!(
            log.borrow().report.is_some(),
            "an enabled tray watches the host"
        );
        assert_eq!(log.borrow().starts, 0, "no icon before the host is known");
        report_host(log, true);
        assert!(background.tray_shown());
        assert_eq!(log.borrow().starts, 1);

        let over = gtk::Window::builder().transient_for(window).build();
        over.present();
        window.close();
        settle();
        assert!(!window.is_visible(), "closing hides the window");
        assert!(!over.is_visible(), "and the window over it");
        assert_eq!(shutdowns.get(), 0, "hiding is not a shutdown");
        assert!(background.holds_application());
        assert_eq!(
            log.borrow().updates.last(),
            Some(&TrayState {
                window_visible: false,
                playing: false
            })
        );

        background.set_playing(true);
        assert_eq!(
            log.borrow().updates.last().map(|state| state.playing),
            Some(true)
        );
        request(&fixture, TrayCommand::PlayPause);
        request(&fixture, TrayCommand::Previous);
        request(&fixture, TrayCommand::Next);
        {
            let log = log.borrow();
            assert_eq!((log.played, log.previous, log.next), (1, 1, 1));
        }
        assert!(
            !window.is_visible(),
            "playback commands leave the window hidden"
        );

        request(&fixture, TrayCommand::ToggleWindow);
        assert!(window.is_visible(), "the icon brings the window back");
        assert!(over.is_visible(), "with the window that was over it");
        assert!(!background.holds_application());
        request(&fixture, TrayCommand::ToggleWindow);
        assert!(!window.is_visible(), "and hides it again");

        // Launching Tributary again presents the window the usual way.
        window.present();
        settle();
        assert!(!background.holds_application());
        assert!(over.is_visible());

        // Quit from the icon, while the window is hidden.
        request(&fixture, TrayCommand::ToggleWindow);
        assert!(!window.is_visible());
        request(&fixture, TrayCommand::Quit);
        assert_eq!(log.borrow().quits, 1);
        assert_eq!(shutdowns.get(), 1, "quitting runs the full shutdown");
        assert!(!background.tray_shown());
        assert_eq!(log.borrow().removed, 1, "the icon goes away");
        assert!(
            !background.holds_application(),
            "so the application can exit"
        );
        assert!(
            !window.is_visible(),
            "the drain runs without showing the window"
        );

        // Requests that arrive during the drain are ignored.
        request(&fixture, TrayCommand::PlayPause);
        request(&fixture, TrayCommand::ToggleWindow);
        assert_eq!(log.borrow().played, 1);
        assert!(!window.is_visible());
        // A close request during the drain never hides the window; it asks
        // for the shutdown again, which `build_window` runs only once.
        window.present();
        settle();
        window.close();
        settle();
        assert!(window.is_visible());
        assert!(!background.holds_application());
        assert_eq!(shutdowns.get(), 2);
        over.destroy();
        window.destroy();
        tests::reset_quit_request();
    }

    /// With the setting off, closing quits at once, as before.
    pub fn closing_quits_with_the_tray_off() {
        let fixture = fixture(false);
        assert!(fixture.log.borrow().report.is_none(), "nothing is watched");
        fixture.window.close();
        settle();
        assert_eq!(fixture.shutdowns.get(), 1);
        assert_eq!(fixture.log.borrow().starts, 0);
        fixture.window.destroy();
    }

    /// No tray on this desktop, or none any more: the window never stays
    /// hidden, and Preferences says why.
    pub fn a_desktop_without_a_tray_never_strands_the_window() {
        let fixture = fixture(true);
        let Fixture {
            window,
            background,
            log,
            shutdowns,
            ..
        } = &fixture;
        report_host(log, false);
        assert!(!background.tray_shown());
        assert_eq!(
            background.row_state().subtitle_key,
            "preferences.tray_unavailable"
        );

        // The watcher appears (an extension turned on), then the window hides.
        report_host(log, true);
        assert!(background.tray_shown());
        window.close();
        settle();
        assert!(!window.is_visible());

        // The watcher goes away: the window comes back at once.
        report_host(log, false);
        assert!(
            window.is_visible(),
            "a hidden window comes back with no tray"
        );
        assert!(!background.holds_application());
        assert_eq!(log.borrow().removed, 1);

        // Closing now quits.
        window.close();
        settle();
        assert_eq!(shutdowns.get(), 1);
        window.destroy();
        tests::reset_quit_request();
    }

    /// A tray that refuses the icon fails visibly: Preferences says so, and
    /// closing quits. Turning the switch off and on tries again.
    pub fn a_refused_icon_is_reported_and_closing_quits() {
        let fixture = fixture(false);
        let Fixture {
            window,
            background,
            log,
            shutdowns,
            ..
        } = &fixture;
        log.borrow_mut().fail_start = true;
        background.set_enabled(true);
        report_host(log, true);
        assert!(!background.tray_shown());
        assert_eq!(
            background.row_state().subtitle_key,
            "preferences.tray_failed"
        );
        assert_eq!(log.borrow().starts, 1, "no retry loop");

        log.borrow_mut().fail_start = false;
        background.set_enabled(false);
        background.set_enabled(true);
        settle();
        assert!(background.tray_shown());
        assert_eq!(log.borrow().starts, 2);

        background.set_enabled(false);
        assert!(!background.tray_shown(), "turning it off removes the icon");
        window.close();
        settle();
        assert_eq!(shutdowns.get(), 1);
        window.destroy();
    }

    /// An icon the tray drops after it started (Explorer restarting and
    /// refusing it again) stops counting as shown: a hidden window comes
    /// back, Preferences says the icon couldn't be shown, and closing quits.
    /// When the tray takes it back, closing hides again; no second icon is
    /// started meanwhile.
    pub fn a_dropped_icon_brings_the_window_back_until_it_returns() {
        let fixture = fixture(true);
        let Fixture {
            window,
            background,
            log,
            shutdowns,
            ..
        } = &fixture;
        report_host(log, true);
        assert!(background.tray_shown());
        window.close();
        settle();
        assert!(!window.is_visible());

        let shown = log.borrow().shown.clone().expect("the icon started");
        shown.try_send(false).expect("Background follows the icon");
        settle();
        assert!(!background.tray_shown());
        assert!(window.is_visible(), "the window comes back with no icon");
        assert!(!background.holds_application());
        assert_eq!(
            background.row_state().subtitle_key,
            "preferences.tray_failed"
        );
        background.set_playing(true);
        assert_eq!(log.borrow().starts, 1, "no second icon");

        shown.try_send(true).expect("Background follows the icon");
        settle();
        assert!(background.tray_shown());
        assert_ne!(
            background.row_state().subtitle_key,
            "preferences.tray_failed"
        );
        window.close();
        settle();
        assert!(!window.is_visible(), "closing hides again");

        // Once the icon is gone, a late report from it changes nothing.
        background.set_enabled(false);
        assert!(window.is_visible());
        let _ = shown.try_send(true);
        settle();
        assert!(!background.tray_shown());
        window.close();
        settle();
        assert_eq!(shutdowns.get(), 1);
        window.destroy();
        tests::reset_quit_request();
    }

    /// The switch is saved, turns the icon on and off, and says when no tray
    /// can be shown.
    pub fn the_preferences_switch_drives_the_tray() {
        let fixture = fixture(false);
        let config = Rc::new(RefCell::new(super::super::preferences::AppConfig::default()));
        let writes = Rc::new(Cell::new(0));
        let saves = {
            let writes = writes.clone();
            super::super::preferences::ConfigSaveQueue::with_writer(
                config.clone(),
                Rc::new(move |_| {
                    writes.set(writes.get() + 1);
                    true
                }),
            )
        };
        let group = preferences_group(&fixture.background, &config, &saves, "en")
            .expect("this platform has a tray");
        assert_eq!(group.title(), "Background Playback");
        let mut child = group.first_child();
        let row = loop {
            let widget = child.expect("the switch row");
            if let Some(row) = find_switch(&widget) {
                break row;
            }
            child = widget.next_sibling();
        };
        assert_eq!(row.title(), "Show in System Tray");
        assert!(!row.is_active(), "off by default");
        assert!(row.is_sensitive());
        assert!(
            fixture.log.borrow().report.is_some(),
            "Preferences checks for a tray"
        );

        report_host(&fixture.log, false);
        assert!(!row.is_sensitive(), "no tray to turn on");
        assert!(row
            .subtitle()
            .is_some_and(|subtitle| subtitle.contains("tray icons")));
        report_host(&fixture.log, true);
        assert!(row.is_sensitive());

        row.set_active(true);
        settle();
        assert!(config.borrow().show_in_tray);
        assert!(fixture.background.enabled());
        assert!(fixture.background.tray_shown());
        saves.flush();
        assert_eq!(writes.get(), 1);

        row.set_active(false);
        assert!(!config.borrow().show_in_tray);
        assert!(!fixture.background.tray_shown());
        fixture.window.destroy();
    }

    fn find_switch(widget: &gtk::Widget) -> Option<adw::SwitchRow> {
        if let Ok(row) = widget.clone().downcast::<adw::SwitchRow>() {
            return Some(row);
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(row) = find_switch(&widget) {
                return Some(row);
            }
            child = widget.next_sibling();
        }
        None
    }

    /// The bundled icon reaches StatusNotifierItem hosts as straight-alpha
    /// ARGB rows.
    pub fn bundled_icons_convert_to_argb_rows() {
        let images = icon_images();
        if cfg!(target_os = "linux") {
            let sizes: Vec<_> = images
                .iter()
                .map(|image| (image.width, image.height))
                .collect();
            assert_eq!(sizes, [(24, 24), (32, 32), (48, 48)]);
            for image in &images {
                assert_eq!(
                    image.argb.len(),
                    usize::try_from(image.width * image.height * 4).unwrap()
                );
                assert!(
                    image.argb.chunks(4).any(|pixel| pixel[0] == 0xFF),
                    "some pixels are opaque, with alpha first"
                );
            }
        } else {
            assert!(images.is_empty());
        }
    }
}
