//! Leaving the window the way Android does.
//!
//! GTK turns Android's Back button into a request to close the window, which
//! elsewhere quits Tributary. Here Back takes one step back instead, and
//! minimizes Tributary when there's nothing left to step back from, so music
//! keeps playing. Closing the window, or swiping it away, does quit.

use std::cell::Cell;

use adw::prelude::*;
use gtk::glib;

thread_local! {
    static QUITTING: Cell<bool> = const { Cell::new(false) };
}

/// Let the next close request through: it comes from Tributary itself.
pub fn allow_close() {
    QUITTING.set(true);
}

/// Call before connecting the window's own close handler, which quits.
/// libadwaita's handler runs first, and closes an open dialog.
pub fn set_up(
    app: &adw::Application,
    window: &adw::ApplicationWindow,
    split: &adw::OverlaySplitView,
) {
    super::storage::set_up(window);

    let split = split.clone();
    window.connect_close_request(move |window| {
        if QUITTING.get() {
            return glib::Propagation::Proceed;
        }
        // An open menu holds the focus.
        let menu = gtk::prelude::GtkWindowExt::focus(window)
            .and_then(|focus| focus.ancestor(gtk::Popover::static_type()))
            .and_downcast::<gtk::Popover>();
        if let Some(menu) = menu {
            menu.popdown();
        } else if split.shows_sidebar() {
            split.set_show_sidebar(false);
        } else {
            window.minimize();
        }
        glib::Propagation::Stop
    });

    // When Android closes the window, only its surface reports it.
    window.connect_realize(|window| {
        let Some(surface) = window.surface() else {
            return;
        };
        let window = window.downgrade();
        surface.connect_mapped_notify(move |surface| {
            if surface.is_destroyed() && !QUITTING.replace(true) {
                tracing::info!("Android closed the window");
                if let Some(window) = window.upgrade() {
                    window.close();
                }
            }
        });
    });

    // GTK keeps an Android app running without windows. Tributary builds its
    // window once per process, so let the next launch start a new one.
    app.connect_window_removed(|app, _| {
        if app.windows().is_empty() {
            app.quit();
        }
    });
}
