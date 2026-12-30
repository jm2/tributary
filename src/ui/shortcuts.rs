//! Application-wide shortcuts that act on the window in front.
//!
//! `<primary>` is Command on macOS and Control elsewhere, so each shortcut
//! follows the platform's own key. Quit, search and jump-to-playing are set
//! where their actions are; the equalizer window, which is not one of the
//! application's windows, sets its own close shortcut.

use adw::prelude::*;
use gtk::gio;

/// The shortcuts this module sets, as `(action, accelerator)`.
const SHORTCUTS: [(&str, &str); 2] = [
    ("app.preferences", "<primary>comma"),
    ("app.close-window", "<primary>w"),
];

/// Command-M minimizes a window on macOS. Linux and Windows have no such
/// convention, so the action has no shortcut there.
const MINIMIZE_SHORTCUT: Option<&str> = if cfg!(target_os = "macos") {
    Some("<primary>m")
} else {
    None
};

/// Add the actions and set the shortcuts.
pub fn install(app: &gtk::Application) {
    add_window_action(app, "preferences", open_preferences);
    add_window_action(app, "close-window", close_front);
    add_window_action(app, "minimize-window", |window| window.minimize());
    for (action, accelerator) in SHORTCUTS {
        app.set_accels_for_action(action, &[accelerator]);
    }
    if let Some(accelerator) = MINIMIZE_SHORTCUT {
        app.set_accels_for_action("app.minimize-window", &[accelerator]);
    }
}

/// Add `app.<name>`, which runs `act` on the application's active window.
fn add_window_action(app: &gtk::Application, name: &str, act: fn(&gtk::Window)) {
    let action = gio::SimpleAction::new(name, None);
    let app_ref = app.downgrade();
    action.connect_activate(move |_, _| {
        if let Some(window) = app_ref.upgrade().and_then(|app| app.active_window()) {
            act(&window);
        }
    });
    app.add_action(&action);
}

/// The dialog shown over `window`, if any.
fn visible_dialog(window: &gtk::Window) -> Option<adw::Dialog> {
    if let Some(window) = window.downcast_ref::<adw::ApplicationWindow>() {
        return window.visible_dialog();
    }
    window
        .downcast_ref::<adw::Window>()
        .and_then(AdwWindowExt::visible_dialog)
}

/// Close `window` as its close button does.
///
/// While a dialog is in front, libadwaita closes the dialog instead and
/// keeps the window. The main window's close request decides, as for its
/// close button, whether background playback keeps Tributary running.
fn close_front(window: &gtk::Window) {
    window.close();
}

/// Open Preferences on `window`, unless a dialog is already in front of it,
/// such as Preferences itself.
fn open_preferences(window: &gtk::Window) {
    if visible_dialog(window).is_some() {
        return;
    }
    if let Err(error) = window.activate_action("win.show-preferences", None) {
        tracing::debug!(%error, "this window has no Preferences");
    }
}

// Called only from the GTK widget-test runner in `browser.rs`, which doesn't
// run on macOS, so these are gated as it is.
#[cfg(all(test, not(target_os = "macos")))]
pub mod widget_tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    /// Pumps the session's main context until `done` turns true.
    fn pump_until(done: impl Fn() -> bool, what: &str) {
        let context = gtk::glib::MainContext::ref_thread_default();
        let mut pumped = 0;
        while !done() {
            assert!(pumped < 10_000, "{what}");
            pumped += 1;
            context.iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// A shown main-style window, with a Preferences action that counts how
    /// often it runs.
    fn window_with_preferences() -> (adw::ApplicationWindow, Rc<Cell<u32>>) {
        let window = adw::ApplicationWindow::builder()
            .default_width(400)
            .default_height(300)
            .build();
        let opened = Rc::new(Cell::new(0));
        let action = gio::SimpleAction::new("show-preferences", None);
        action.connect_activate({
            let opened = Rc::clone(&opened);
            move |_, _| opened.set(opened.get() + 1)
        });
        window.add_action(&action);
        window.present();
        (window, opened)
    }

    /// The accelerators `app` holds for `action`, parsed so the test reads
    /// the same on every platform.
    fn accelerators(
        app: &gtk::Application,
        action: &str,
    ) -> Vec<(gtk::gdk::Key, gtk::gdk::ModifierType)> {
        app.accels_for_action(action)
            .iter()
            .map(|accelerator| {
                gtk::accelerator_parse(accelerator.as_str()).expect("a stored accelerator parses")
            })
            .collect()
    }

    pub fn shortcuts_use_the_platforms_primary_key() {
        let app = gtk::Application::new(None::<&str>, gio::ApplicationFlags::NON_UNIQUE);
        install(&app);
        for (action, accelerator) in SHORTCUTS {
            assert!(
                app.lookup_action(action.trim_start_matches("app."))
                    .is_some(),
                "{action} exists"
            );
            assert_eq!(
                accelerators(&app, action),
                vec![gtk::accelerator_parse(accelerator).expect("a valid accelerator")],
                "{action}"
            );
        }
        let (_, primary) = gtk::accelerator_parse("<primary>w").expect("a valid accelerator");
        let expected = if cfg!(target_os = "macos") {
            gtk::gdk::ModifierType::META_MASK
        } else {
            gtk::gdk::ModifierType::CONTROL_MASK
        };
        assert_eq!(primary, expected, "<primary> is Command on macOS only");

        assert!(app.lookup_action("minimize-window").is_some());
        assert_eq!(
            accelerators(&app, "app.minimize-window"),
            MINIMIZE_SHORTCUT
                .map(|accelerator| gtk::accelerator_parse(accelerator).expect("valid"))
                .into_iter()
                .collect::<Vec<_>>(),
            "Command-M minimizes on macOS only"
        );
    }

    /// `close_front` relies on libadwaita to close the dialog in front
    /// first; this pins that behavior.
    pub fn closing_closes_the_dialog_in_front_before_the_window() {
        let (window, _) = window_with_preferences();
        let dialog = adw::AlertDialog::new(Some("In front"), None);
        dialog.add_response("cancel", "Cancel");
        dialog.present(Some(&window));
        assert!(window.visible_dialog().is_some());

        close_front(window.upcast_ref());
        pump_until(
            || window.visible_dialog().is_none(),
            "the dialog in front closes",
        );
        assert!(window.is_visible(), "the window behind the dialog stays");

        close_front(window.upcast_ref());
        assert!(!window.is_visible(), "with no dialog, the window closes");
    }

    pub fn preferences_open_only_when_no_dialog_is_in_front() {
        let (window, opened) = window_with_preferences();
        open_preferences(window.upcast_ref());
        assert_eq!(opened.get(), 1);

        let dialog = adw::AlertDialog::new(Some("In front"), None);
        dialog.add_response("cancel", "Cancel");
        dialog.present(Some(&window));
        open_preferences(window.upcast_ref());
        assert_eq!(opened.get(), 1, "no second dialog over the first");

        dialog.force_close();
        pump_until(|| window.visible_dialog().is_none(), "the dialog closes");
        open_preferences(window.upcast_ref());
        assert_eq!(opened.get(), 2);

        let plain = gtk::Window::new();
        open_preferences(&plain);
        assert_eq!(opened.get(), 2, "a window without Preferences ignores it");
        plain.destroy();
        window.destroy();
    }
}
