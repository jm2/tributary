//! Shared UI state passed across window sub-modules.
//!
//! [`WindowState`] bundles the `Rc`/`RefCell`-wrapped state that the
//! main window owns and that extracted modules need read/write access
//! to.  It is constructed once in [`super::window::build_window`] and
//! passed by reference to each sub-module's setup function.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use crate::local::engine::LibraryEvent;

use super::browser::BrowserState;
use super::objects::TrackObject;
use super::preferences;
use super::source_navigation::{PendingConnection, SourceNavigation, SourceRequest};

/// Shared UI state for the main window.
///
/// This is a plain data struct — it carries no business logic of its
/// own.  Each field is documented with the module(s) that depend on it
/// so future maintainers (human or AI) can trace data flow easily.
pub struct WindowState {
    // ── Top-level GTK handles ───────────────────────────────────────
    /// The main application window.
    /// Used by: source_connect (auth dialogs), playlist_actions (dialogs), context_menu (results).
    pub window: adw::ApplicationWindow,

    /// Non-modal feedback host for completed user actions.
    pub toast_overlay: adw::ToastOverlay,

    /// Tokio runtime handle for spawning async background work.
    /// Used by: discovery_handler, source_connect, playlist_actions, context_menu.
    pub rt_handle: tokio::runtime::Handle,

    /// Channel to send events to the library engine.
    /// Used by: source_connect (RemoteSync after auth).
    pub engine_tx: async_channel::Sender<LibraryEvent>,

    /// Coalescing request handle for the engine-owned, versioned playlist
    /// sidebar publisher. Playlist mutations request a complete replacement;
    /// GTK never patches individual playlist rows optimistically.
    /// Used by: playlist_actions.
    pub playlist_sidebar_refresh: crate::local::playlist_sidebar::PlaylistSidebarRefresh,

    /// Sole lifecycle/media authority for source-owned media.
    pub source_registry: crate::source_registry::SourceRegistry,

    /// Exact Saved/Environment/Discovery claim-token owners on the GTK side.
    pub remote_provenance: crate::source_registry::ProvenanceClaims,

    /// Opt-in saved-server credentials in the system keyring.
    /// Used by: source_connect (silent sign-in, auth dialog), window (removal).
    pub server_credentials: super::remembered_credentials::ServerCredentialsUi,

    // ── Track data ──────────────────────────────────────────────────
    /// Backing store for the tracklist `ColumnView`.
    /// Used by: discovery_handler, source_connect, context_menu, window (library events).
    pub track_store: gtk::gio::ListStore,

    /// The current "master" track list — unfiltered snapshot of the
    /// active source, kept in sync with `track_store`.
    /// Used by: discovery_handler, source_connect, context_menu, window.
    pub master_tracks: Rc<RefCell<Vec<TrackObject>>>,

    /// Per-source/view track cache. Key: `"local"` for the built-in local
    /// view, stable `SourceId` text for authenticated and removable sources,
    /// `"playlist:<id>"` for playlists, or the backend view key for radio.
    /// Used by: discovery_handler, source_connect, context_menu, window.
    pub source_tracks: Rc<RefCell<HashMap<String, Vec<TrackObject>>>>,

    /// Key identifying the currently active source in `source_tracks`.
    /// Used by: discovery_handler, source_connect, context_menu, window.
    pub active_source_key: Rc<RefCell<String>>,

    /// Generation-owned navigation state for async source loads.
    /// Used by: source_connect, radio, discovery_handler, window.
    pub source_navigation: Rc<RefCell<SourceNavigation>>,

    /// Exact current Near Me request waiting on the user's location-consent
    /// prerequisite. It is not a network operation or source authority; the
    /// lifecycle reducer uses it only to avoid treating the deliberate
    /// pre-construction dialog interval as source loss.
    pub near_me_consent_request: Rc<RefCell<Option<SourceRequest>>>,

    // ── Sidebar ─────────────────────────────────────────────────────
    /// Sidebar backing store (list of `SourceObject`s with headers).
    /// Used by: discovery_handler, source_connect, playlist_actions, context_menu, window.
    pub sidebar_store: gtk::gio::ListStore,

    /// Sidebar selection model.
    /// Used by: discovery_handler, source_connect, window.
    pub sidebar_selection: gtk::SingleSelection,

    /// True only while the authoritative playlist snapshot is replacing
    /// model rows. Source navigation ignores the intermediate GTK selection
    /// signals; the replacement publishes its one final target afterward.
    /// Used by: source_connect, window.
    pub playlist_sidebar_replacing: Rc<Cell<bool>>,

    // ── Browser + tracklist widgets ─────────────────────────────────
    /// The 3-pane genre/artist/album browser widget.
    /// Used by: discovery_handler, source_connect, context_menu, window.
    pub browser_widget: gtk::Box,

    /// Opaque browser state for rebuilding pane data.
    /// Used by: discovery_handler, source_connect, context_menu, window.
    pub browser_state: BrowserState,

    /// The "N tracks — HH:MM total" status label under the tracklist.
    /// Used by: discovery_handler, source_connect, context_menu, window.
    pub status_label: gtk::Label,

    /// The tracklist `ColumnView`.
    /// Used by: discovery_handler, source_connect, context_menu, window.
    pub column_view: gtk::ColumnView,

    /// Sorted model wrapping `track_store`, used for playback indexing.
    /// Used by: context_menu, window (playback wiring).
    pub sort_model: gtk::SortListModel,

    // ── Preferences ─────────────────────────────────────────────────
    /// Application configuration (column visibility, browser views, etc.).
    /// Used by: source_connect, window (preferences dialog).
    pub app_config: Rc<RefCell<preferences::AppConfig>>,

    // ── Connection guard ────────────────────────────────────────────
    /// Server and navigation intent currently being connected, if any.
    /// Prevents duplicate attempts and stale completion auto-selection.
    /// Used by: source_connect, window (library events).
    pub pending_connection: Rc<RefCell<Option<PendingConnection>>>,

    /// Sidebar position to revert to if a connection attempt fails.
    /// Used by: source_connect.
    pub pre_connect_selection: Rc<Cell<u32>>,
}
