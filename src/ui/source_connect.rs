//! Sidebar selection-changed handler — source switching + auth dialogs.
//!
//! Handles clicking sidebar items: switching between local, playlist,
//! USB, radio, connected remote, and unauthenticated remote sources.

use adw::prelude::*;
use gtk::glib;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use tracing::info;

use crate::architecture::SourceId;
use crate::local::engine::LibraryEvent;
use crate::server_credentials::{RememberedCredential, RememberedLookup, ServerEndpoint};
use crate::source_registry::RegularPlaylistTrackResolution;

use super::objects::{
    PlaylistOccurrenceBinding, PlaylistOccurrenceState, PlaylistRowUnavailableReason,
    PlaylistSidebarKind, SourceObject, TrackObject,
};
use super::playback::refresh_projected_library_uris;
use super::playlist_projection::{project_playlist_rows, PlaylistRowContent, PlaylistRowSpec};
use super::preferences;
use super::radio::{apply_radio_columns, handle_radio_nearme, is_radio_backend, radio_view_origin};
use super::remembered_credentials::{
    connect_remembered, remember_after, remembered_endpoint, sign_in_plan, RememberOffer,
    ServerCredentialsUi, SignInPlan,
};
use super::server_dialogs::{show_auth_dialog, validate_remote_server_url, CredentialPolicy};
use super::source_navigation::{
    CompletionDisposition, ConnectionIntentKind, PendingConnection, SourceNavigation, SourceRequest,
};
use super::tracklist;
use super::window::{
    arch_track_to_object, display_local_tracks, display_tracks, refresh_displayed_tracks,
};
use super::window_state::WindowState;

enum PlaylistLoadOutcome {
    Smart(Vec<crate::architecture::models::Track>),
    Regular {
        rows: Vec<PlaylistRowSpec>,
        authority: Vec<RegularPlaylistTrackResolution>,
    },
    Missing,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemoteFailureCategory {
    Authentication,
    Connection,
    Timeout,
    Response,
    AuthenticationMethod,
    Backend,
}

impl RemoteFailureCategory {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Authentication => "authentication",
            Self::Connection => "connection",
            Self::Timeout => "timeout",
            Self::Response => "response",
            Self::AuthenticationMethod => "authentication-method",
            Self::Backend => "backend",
        }
    }

    #[cfg(test)]
    pub(super) fn log_message(self) -> &'static str {
        match self {
            Self::Authentication => "Remote authentication rejected",
            Self::Connection => "Remote connection failed",
            Self::Timeout => "Remote connection timed out",
            Self::Response => "Remote response failed",
            Self::AuthenticationMethod => "Remote authentication method failed",
            Self::Backend => "Remote source failed",
        }
    }

    pub(super) fn user_message(self, backend_type: &str) -> String {
        let locale = rust_i18n::locale();
        self.user_message_for_locale(backend_type, &locale)
    }

    fn user_message_for_locale(self, backend_type: &str, locale: &str) -> String {
        match self {
            Self::Authentication => rust_i18n::t!(
                "errors.remote.authentication_rejected",
                locale = locale,
                backend = backend_type
            ),
            Self::Connection => rust_i18n::t!(
                "errors.remote.connection_failed",
                locale = locale,
                backend = backend_type
            ),
            Self::Timeout => rust_i18n::t!(
                "errors.remote.connection_timed_out",
                locale = locale,
                backend = backend_type
            ),
            Self::Response => rust_i18n::t!(
                "errors.remote.invalid_response",
                locale = locale,
                backend = backend_type
            ),
            Self::AuthenticationMethod => rust_i18n::t!(
                "errors.remote.authentication_method_unsupported",
                locale = locale,
                backend = backend_type
            ),
            Self::Backend => rust_i18n::t!(
                "errors.remote.source_failed",
                locale = locale,
                backend = backend_type
            ),
        }
        .into_owned()
    }
}

#[cfg(test)]
pub(super) fn remote_failure_category(
    error: &crate::architecture::error::BackendError,
) -> RemoteFailureCategory {
    use crate::architecture::error::BackendError;

    match error {
        BackendError::AuthenticationFailed { .. } => RemoteFailureCategory::Authentication,
        BackendError::ConnectionFailed { .. } | BackendError::Io(_) => {
            RemoteFailureCategory::Connection
        }
        BackendError::Timeout { .. } => RemoteFailureCategory::Timeout,
        BackendError::ParseError { .. } => RemoteFailureCategory::Response,
        BackendError::TokenAuthNotSupported { .. } => RemoteFailureCategory::AuthenticationMethod,
        BackendError::NotFound { .. }
        | BackendError::Unsupported { .. }
        | BackendError::Internal(_) => RemoteFailureCategory::Backend,
    }
}

pub(super) const fn lifecycle_failure_category(
    category: crate::source_lifecycle::FailureCategory,
) -> RemoteFailureCategory {
    use crate::source_lifecycle::FailureCategory;

    match category {
        FailureCategory::AuthenticationRejected => RemoteFailureCategory::Authentication,
        FailureCategory::Connection => RemoteFailureCategory::Connection,
        FailureCategory::Timeout => RemoteFailureCategory::Timeout,
        FailureCategory::InvalidResponse => RemoteFailureCategory::Response,
        FailureCategory::UnsupportedAuthentication => RemoteFailureCategory::AuthenticationMethod,
        FailureCategory::UnavailableOrPermission | FailureCategory::Backend => {
            RemoteFailureCategory::Backend
        }
    }
}

/// Return the retained, sanitized construction failure for one removable
/// source. Mount scanning starts before row selection, so an inactive failure
/// must remain available for the first later selection instead of looking like
/// an accepted empty catalogue.
fn retained_removable_connect_failure(
    source_registry: &crate::source_registry::SourceRegistry,
    source_id: crate::architecture::SourceId,
) -> Option<RemoteFailureCategory> {
    let snapshot = source_registry.snapshot(source_id)?;
    if !snapshot
        .provenance
        .contains(crate::source_lifecycle::SourceProvenance::Removable)
    {
        return None;
    }
    let failure = snapshot.failure?;
    (failure.failure.operation() == crate::source_lifecycle::FailureOperation::Connect)
        .then(|| lifecycle_failure_category(failure.failure.category()))
}

fn resolve_source_key(
    explicit_key: &str,
    stable_source_id: &str,
    server_url: &str,
    backend_type: &str,
) -> String {
    if backend_type == "local" || backend_type.is_empty() {
        "local".to_string()
    } else if backend_type == "usb-device" && !stable_source_id.is_empty() {
        stable_source_id.to_string()
    } else if !explicit_key.is_empty() {
        explicit_key.to_string()
    } else if !server_url.is_empty() && !stable_source_id.is_empty() {
        stable_source_id.to_string()
    } else if !server_url.is_empty() {
        server_url.to_string()
    } else {
        backend_type.to_string()
    }
}

fn playlist_navigation_id(source: &SourceObject) -> Option<String> {
    source
        .is_playlist()
        .then(|| source.playlist_id())
        .filter(|playlist_id| !playlist_id.is_empty())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PlaylistLoadKind {
    EditableRegular,
    EditableSmart,
    PullMirror,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PlaylistProjection {
    StoredEntries,
    SmartRules,
}

impl PlaylistLoadKind {
    const fn from_sidebar_kind(kind: PlaylistSidebarKind) -> Self {
        match kind {
            PlaylistSidebarKind::EditableRegular => Self::EditableRegular,
            PlaylistSidebarKind::EditableSmart => Self::EditableSmart,
            PlaylistSidebarKind::PullMirror { .. } => Self::PullMirror,
        }
    }

    const fn projection(self) -> PlaylistProjection {
        match self {
            Self::EditableRegular | Self::PullMirror => PlaylistProjection::StoredEntries,
            Self::EditableSmart => PlaylistProjection::SmartRules,
        }
    }
}

/// A committed change that can leave loaded playlist projections stale.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PlaylistChange {
    /// A local track's play count, last-played time or rating.
    PlayStatistics,
    /// Remote catalogue authority: a server's tracks appeared, changed or
    /// went away.
    RemoteCatalogue,
    /// Library tracks or playlist entries.
    Library,
}

impl PlaylistChange {
    /// Whether this change can alter which tracks the sidebar playlist
    /// `source` shows, or their order. Displayed play counts and ratings
    /// are updated in place instead, so they never require a reload.
    pub(super) fn affects(self, source: &SourceObject) -> bool {
        let Some(kind) = source.playlist_kind() else {
            return false;
        };
        let projection = PlaylistLoadKind::from_sidebar_kind(kind).projection();
        match self {
            Self::Library => true,
            // Smart playlists evaluate the local library only.
            Self::RemoteCatalogue => projection == PlaylistProjection::StoredEntries,
            Self::PlayStatistics => {
                projection == PlaylistProjection::SmartRules
                    && source.playlist_reads_play_statistics()
            }
        }
    }
}

/// How a completed playlist load replaces the rows on screen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PlaylistPublication {
    /// The user opened the playlist: a new view, so browser filters reset
    /// and the list starts at the top.
    Open,
    /// The playlist on screen changed underneath the user: still-valid
    /// filters, the search text and the scroll position survive.
    Refresh,
}

fn playlist_load_kind_for_id(
    sidebar_store: &gtk::gio::ListStore,
    playlist_id: &str,
) -> Option<PlaylistLoadKind> {
    (0..sidebar_store.n_items()).find_map(|position| {
        let source = sidebar_store
            .item(position)
            .and_downcast::<SourceObject>()?;
        (source.playlist_id() == playlist_id)
            .then(|| source.playlist_kind())
            .flatten()
            .map(PlaylistLoadKind::from_sidebar_kind)
    })
}

/// Admit one authentication-dialog submission against the exact live intent.
///
/// Dialogs can outlive navigation changes and mDNS route updates or removal.
/// The submitted credentials therefore gain authority only when the original
/// pending request is still current and the exact source row still exists.
/// Every rejected submission clears only the pending request it owns, leaving
/// a newer connection attempt untouched.
fn prepare_remote_auth_submission(
    pending_connection: &RefCell<Option<PendingConnection>>,
    source_navigation: &SourceNavigation,
    connection_request: &SourceRequest,
    sidebar_store: &gtk::gio::ListStore,
    server_url: &str,
    backend_type: &str,
) -> Option<(u32, SourceObject)> {
    let owns_pending = pending_connection
        .borrow()
        .as_ref()
        .is_some_and(|pending| pending.request() == connection_request);
    if !owns_pending {
        return None;
    }

    let current_source = source_navigation
        .is_current(connection_request)
        .then(|| {
            super::discovery_handler::remote_source_at(sidebar_store, server_url, backend_type)
        })
        .flatten()
        .filter(|(_, source)| !source.connected() && !source.connecting());

    if current_source.is_none() {
        *pending_connection.borrow_mut() = None;
    }
    current_source
}

fn restore_pending_selection(
    sidebar_store: &gtk::gio::ListStore,
    selection: &gtk::SingleSelection,
    pending_source_key: &str,
    fallback_source_key: &str,
) {
    let position = (0..sidebar_store.n_items()).find(|position| {
        sidebar_store
            .item(*position)
            .and_downcast_ref::<SourceObject>()
            .is_some_and(|source| {
                source
                    .source_id()
                    .is_some_and(|id| id.to_string() == pending_source_key)
                    || source.source_key() == pending_source_key
            })
    });
    if let Some(position) = position {
        if selection.selected() != position {
            selection.set_selected(position);
        }
    } else {
        super::window::select_sidebar_source_key(sidebar_store, selection, fallback_source_key);
    }
}

fn with_active_source_key_snapshot<T>(
    active_source_key: &Rc<RefCell<String>>,
    use_key: impl FnOnce(&str) -> T,
) -> T {
    // The callback may change GtkSingleSelection and synchronously re-enter a
    // handler that mutates this cell, so clone and release the guard first.
    let key = active_source_key.borrow().clone();
    use_key(&key)
}

/// Cache a completed source load if it is still the newest request for that
/// source, and report whether it also owns the visible projection.
pub(super) fn cache_source_completion(
    navigation: &Rc<RefCell<SourceNavigation>>,
    request: &SourceRequest,
    source_tracks: &Rc<RefCell<HashMap<String, Vec<TrackObject>>>>,
    objects: &[TrackObject],
    active_source_key: &Rc<RefCell<String>>,
) -> bool {
    match navigation.borrow().completion(request) {
        CompletionDisposition::Ignore => false,
        CompletionDisposition::CacheOnly => {
            source_tracks
                .borrow_mut()
                .insert(request.source_key().to_string(), objects.to_vec());
            false
        }
        CompletionDisposition::CacheAndRender => {
            source_tracks
                .borrow_mut()
                .insert(request.source_key().to_string(), objects.to_vec());
            *active_source_key.borrow() == request.source_key()
        }
    }
}

fn evict_source_completion(
    navigation: &Rc<RefCell<SourceNavigation>>,
    request: &SourceRequest,
    source_tracks: &Rc<RefCell<HashMap<String, Vec<TrackObject>>>>,
    active_source_key: &Rc<RefCell<String>>,
) -> bool {
    match navigation.borrow().completion(request) {
        CompletionDisposition::Ignore => false,
        CompletionDisposition::CacheOnly => {
            source_tracks.borrow_mut().remove(request.source_key());
            false
        }
        CompletionDisposition::CacheAndRender => {
            source_tracks.borrow_mut().remove(request.source_key());
            *active_source_key.borrow() == request.source_key()
        }
    }
}

fn playlist_unavailable_reason_text(reason: PlaylistRowUnavailableReason) -> String {
    playlist_unavailable_reason_text_for_locale(reason, &rust_i18n::locale())
}

fn playlist_unavailable_reason_text_for_locale(
    reason: PlaylistRowUnavailableReason,
    locale: &str,
) -> String {
    let key = match reason {
        PlaylistRowUnavailableReason::LocalTrackMissing
        | PlaylistRowUnavailableReason::LocalTrackUnmatched
        | PlaylistRowUnavailableReason::TrackMissing => "regular_playlist.track_missing",
        PlaylistRowUnavailableReason::SourceUnavailable => "regular_playlist.source_unavailable",
        PlaylistRowUnavailableReason::UnsupportedSource => "regular_playlist.source_unsupported",
        PlaylistRowUnavailableReason::InvalidCatalogue => {
            "regular_playlist.source_catalogue_unavailable"
        }
    };
    rust_i18n::t!(key, locale = locale).into_owned()
}

fn unavailable_playlist_row(binding: PlaylistOccurrenceBinding) -> TrackObject {
    let reason = match binding.state() {
        PlaylistOccurrenceState::Unavailable(reason) => reason,
        PlaylistOccurrenceState::AvailableLocal | PlaylistOccurrenceState::AvailableRemote(_) => {
            unreachable!("unavailable content carries a closed unavailable binding")
        }
    };
    let row = TrackObject::new(
        0,
        rust_i18n::t!("regular_playlist.unavailable_track").as_ref(),
        0,
        &playlist_unavailable_reason_text(reason),
        "",
        "",
        "",
        0,
        "",
        0,
        0,
        0,
        "",
        "",
    );
    row.set_playlist_occurrence_binding(binding);
    row
}

fn remote_playlist_row(
    binding: PlaylistOccurrenceBinding,
    track: crate::source_registry::RegularPlaylistTrack,
) -> TrackObject {
    let metadata = track.metadata();
    let genre = metadata.genre().map_or_else(
        || rust_i18n::t!("browser.unknown_genre"),
        std::borrow::Cow::Borrowed,
    );
    let row = TrackObject::new(
        metadata.track_number().unwrap_or(0),
        metadata.title(),
        metadata.duration_secs().unwrap_or(0),
        metadata.artist_name(),
        metadata.album_title(),
        &genre,
        metadata.composer().unwrap_or(""),
        metadata.year().unwrap_or(0),
        &metadata
            .date_modified()
            .map(|date| date.format("%Y-%m-%d").to_string())
            .unwrap_or_default(),
        metadata.bitrate_kbps().unwrap_or(0),
        metadata.sample_rate_hz().unwrap_or(0),
        metadata.play_count().unwrap_or(0),
        metadata.format().unwrap_or(""),
        "",
    );
    if let Some(album_artist) = metadata.album_artist_name() {
        row.set_album_artist(album_artist);
    }
    row.set_disc_number(metadata.disc_number().unwrap_or(0));
    row.set_rating(metadata.rating());
    let guard = track.guard();
    row.set_source_session_epoch(guard.session_epoch());
    row.set_source_catalogue_generation(guard.catalogue_generation());
    row.set_playlist_occurrence_binding(binding);
    row
}

pub(super) fn playlist_row_to_object(spec: PlaylistRowSpec) -> TrackObject {
    let (binding, content) = spec.into_parts();
    match content {
        PlaylistRowContent::AvailableLocal(track) => {
            let architecture_track = crate::local::engine::db_model_to_track(&track);
            let row = arch_track_to_object(&architecture_track);
            row.set_playlist_occurrence_binding(binding);
            row
        }
        PlaylistRowContent::AvailableRemote(track) => remote_playlist_row(binding, track),
        PlaylistRowContent::Unavailable => unavailable_playlist_row(binding),
    }
}

/// Load and publish a playlist through the same generation-owned path used by
/// both explicit navigation and post-reconciliation refreshes.
#[allow(clippy::too_many_arguments)]
pub(super) fn load_playlist_source(
    rt_handle: tokio::runtime::Handle,
    source_registry: crate::source_registry::SourceRegistry,
    sidebar_store: gtk::gio::ListStore,
    playlist_id: String,
    request: SourceRequest,
    publication: PlaylistPublication,
    navigation: Rc<RefCell<SourceNavigation>>,
    source_tracks: Rc<RefCell<HashMap<String, Vec<TrackObject>>>>,
    active_source_key: Rc<RefCell<String>>,
    track_store: gtk::gio::ListStore,
    master_tracks: Rc<RefCell<Vec<TrackObject>>>,
    browser_widget: gtk::Box,
    browser_state: super::browser::BrowserState,
    status_label: gtk::Label,
    column_view: gtk::ColumnView,
) {
    let Some(load_kind) = playlist_load_kind_for_id(&sidebar_store, &playlist_id) else {
        tracing::debug!(
            playlist_id_byte_len = playlist_id.len(),
            "Skipping playlist load without a current typed sidebar identity"
        );
        return;
    };
    let (tracks_tx, tracks_rx) = async_channel::bounded::<PlaylistLoadOutcome>(1);
    let registry_for_load = source_registry.clone();
    let playlist_id_for_load = playlist_id.clone();

    rt_handle.spawn(async move {
        let outcome = match crate::db::connection::init_db().await {
            Ok(db) => {
                let manager = crate::local::playlist_manager::PlaylistManager::new(db);
                match manager.get_playlist(&playlist_id_for_load).await {
                    Ok(Some(_)) => {
                        if load_kind.projection() == PlaylistProjection::SmartRules {
                            match manager
                                .evaluate_smart_playlist(&playlist_id_for_load)
                                .await
                            {
                                Ok(models) => PlaylistLoadOutcome::Smart(
                                    models
                                        .iter()
                                        .map(crate::local::engine::db_model_to_track)
                                        .collect(),
                                ),
                                Err(error) => {
                                    tracing::warn!(%error, "Failed to evaluate smart playlist");
                                    PlaylistLoadOutcome::Failed
                                }
                            }
                        } else {
                            match manager.load_playlist_entries(&playlist_id_for_load).await {
                                Ok(entries) => {
                                    let remote_keys = entries
                                        .iter()
                                        .filter(|entry| {
                                            entry.stored.source_id != SourceId::local()
                                        })
                                        .filter_map(|entry| entry.stored.media_key())
                                        .collect::<Vec<_>>();
                                    let authority = registry_for_load
                                        .resolve_regular_playlist_tracks(&remote_keys);
                                    match project_playlist_rows(entries, authority.clone()) {
                                        Ok(rows)
                                            if registry_for_load
                                                .are_regular_playlist_tracks_current(&authority) =>
                                        {
                                            PlaylistLoadOutcome::Regular { rows, authority }
                                        }
                                        Ok(_) => {
                                            tracing::debug!(
                                                "Playlist catalogue changed while rows were projected"
                                            );
                                            PlaylistLoadOutcome::Failed
                                        }
                                        Err(error) => {
                                            tracing::warn!(%error, "Playlist projection failed closed");
                                            PlaylistLoadOutcome::Failed
                                        }
                                    }
                                }
                                Err(error) => {
                                    tracing::warn!(%error, "Failed to load regular playlist entries");
                                    PlaylistLoadOutcome::Failed
                                }
                            }
                        }
                    }
                    Ok(None) => {
                        tracing::debug!("Playlist disappeared before its tracks were loaded");
                        PlaylistLoadOutcome::Missing
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Failed to identify playlist type");
                        PlaylistLoadOutcome::Failed
                    }
                }
            }
            Err(error) => {
                tracing::error!(%error, "Failed to open DB for playlist");
                PlaylistLoadOutcome::Failed
            }
        };
        let _ = tracks_tx.send(outcome).await;
    });

    glib::MainContext::default().spawn_local(async move {
        let Ok(outcome) = tracks_rx.recv().await else {
            return;
        };
        if playlist_load_kind_for_id(&sidebar_store, &playlist_id) != Some(load_kind) {
            tracing::debug!(
                playlist_id_byte_len = playlist_id.len(),
                generation = request.generation(),
                "Discarding playlist result after its typed sidebar identity changed"
            );
            return;
        }
        let objects = match outcome {
            PlaylistLoadOutcome::Smart(tracks) => {
                tracks.iter().map(arch_track_to_object).collect::<Vec<_>>()
            }
            PlaylistLoadOutcome::Regular { rows, authority } => {
                if !source_registry.are_regular_playlist_tracks_current(&authority) {
                    tracing::debug!(
                        playlist_id_byte_len = playlist_id.len(),
                        generation = request.generation(),
                        "Discarding playlist rows whose catalogue authority changed before publication"
                    );
                    return;
                }
                rows.into_iter().map(playlist_row_to_object).collect()
            }
            PlaylistLoadOutcome::Missing => {
                if evict_source_completion(
                    &navigation,
                    &request,
                    &source_tracks,
                    &active_source_key,
                ) {
                    display_tracks(
                        &[],
                        &track_store,
                        &master_tracks,
                        &browser_widget,
                        &browser_state,
                        &status_label,
                        &column_view,
                    );
                }
                return;
            }
            PlaylistLoadOutcome::Failed => {
                // A transient database/query failure is not an empty playlist.
                // Preserve the last successful cache and visible stale-while-
                // revalidate snapshot for a later retry.
                return;
            }
        };

        // A paired rename may commit while this database result is in flight.
        // Overlay the latest committed local paths at the GTK publication
        // boundary so either callback order converges on the live URI.
        if let Some(local_tracks) = source_tracks.borrow().get("local") {
            refresh_projected_library_uris(&objects, local_tracks);
        }

        let should_render = cache_source_completion(
            &navigation,
            &request,
            &source_tracks,
            &objects,
            &active_source_key,
        );
        if should_render {
            match publication {
                PlaylistPublication::Open => display_tracks(
                    &objects,
                    &track_store,
                    &master_tracks,
                    &browser_widget,
                    &browser_state,
                    &status_label,
                    &column_view,
                ),
                PlaylistPublication::Refresh => refresh_displayed_tracks(
                    &objects,
                    &master_tracks,
                    &browser_widget,
                    &browser_state,
                ),
            }
        } else {
            tracing::debug!(
                playlist_id_byte_len = playlist_id.len(),
                generation = request.generation(),
                "Playlist result cached or ignored without rendering"
            );
        }
    });
}

/// Wire the sidebar selection-changed signal.
///
/// This function owns all the logic for switching between sources when
/// the user clicks a sidebar row: local library, playlists, USB devices,
/// internet radio, already-connected remote servers, and unauthenticated
/// servers (which trigger auth dialogs).
pub fn setup_source_connect(state: &WindowState) {
    let sel = state.sidebar_selection.clone();
    let engine_tx = state.engine_tx.clone();
    let rt_handle = state.rt_handle.clone();
    let win = state.window.clone();
    let track_store = state.track_store.clone();
    let master_tracks = state.master_tracks.clone();
    let source_tracks = state.source_tracks.clone();
    let active_source_key = state.active_source_key.clone();
    let source_navigation = state.source_navigation.clone();
    let near_me_consent_request = state.near_me_consent_request.clone();
    let browser_widget = state.browser_widget.clone();
    let browser_state = state.browser_state.clone();
    let status_label = state.status_label.clone();
    let column_view = state.column_view.clone();
    let app_config = state.app_config.clone();
    let sidebar_store = state.sidebar_store.clone();
    let pending_connection = state.pending_connection.clone();
    let pre_connect_selection = state.pre_connect_selection.clone();
    let source_registry = state.source_registry.clone();
    let server_credentials = state.server_credentials.clone();
    let playlist_sidebar_replacing = state.playlist_sidebar_replacing.clone();

    sel.connect_selection_changed(move |sel, _, _| {
        if playlist_sidebar_replacing.get() {
            return;
        }
        let Some(item) = sel.selected_item() else {
            return;
        };
        let Some(src) = item.downcast_ref::<SourceObject>() else {
            return;
        };
        if src.is_header() {
            return;
        }

        // ── Connection guard: ignore clicks while a connection is pending ──
        // This prevents duplicate auth dialogs and duplicate connection
        // tasks when the user clicks a server that is still connecting
        // (applies to all network sources: Subsonic, Jellyfin, Plex, DAAP).
        if pending_connection.borrow().is_some() {
            let pending = pending_connection.borrow().clone();
            if let Some(pending) = pending {
                // If clicking the same server that's already connecting, just ignore.
                if src
                    .source_id()
                    .is_some_and(|id| id.to_string() == pending.source_key())
                {
                    return;
                }
                // If clicking a different server while one is connecting,
                // also ignore — let the first connection finish first.
                if src.connecting() || (!src.connected() && !src.server_url().is_empty()) {
                    with_active_source_key_snapshot(&active_source_key, |fallback_source_key| {
                        restore_pending_selection(
                            &sidebar_store,
                            sel,
                            pending.source_key(),
                            fallback_source_key,
                        );
                    });
                    return;
                }
            }
        }

        // Environment and manual startup attempts do not own a deferred
        // navigation token. A click on their spinner must never open a second
        // dialog or supersede the credential-bearing generation (especially
        // with a passwordless DAAP retry).
        if src.connecting() {
            with_active_source_key_snapshot(&active_source_key, |fallback_source_key| {
                super::window::select_sidebar_source_key(&sidebar_store, sel, fallback_source_key);
            });
            return;
        }

        let backend_type = src.backend_type();

        // Determine the navigation/cache key. Device rows carry an explicit
        // logical key and remote rows prefer their stable SourceId; only a
        // malformed legacy remote row can fall back to its server URL. Local
        // static sources retain the built-in "local" view key.
        let explicit_key = src.source_key();
        let stable_source_id = src.source_id().map(|id| id.to_string()).unwrap_or_default();
        let url = src.server_url();
        let key = resolve_source_key(&explicit_key, &stable_source_id, &url, &backend_type);
        let playlist_id = playlist_navigation_id(src);

        // ── Local source: switch to local view ───────────────────
        // Typed playlist identity wins even if a malformed compatibility
        // backend string happens to resolve to the built-in Local key.
        if playlist_id.is_none() && key == "local" {
            source_navigation.borrow_mut().select("local");
            *active_source_key.borrow_mut() = "local".to_string();
            pre_connect_selection.set(sel.selected());

            // Restore music column layout if coming from radio.
            apply_radio_columns(&column_view, false);
            let cfg = app_config.borrow();
            preferences::apply_column_visibility(&column_view, &cfg.visible_columns);
            preferences::update_browser_visibility(&browser_widget, &cfg.browser_views);
            drop(cfg);

            let st = source_tracks.borrow();
            let local_tracks = st.get("local").cloned().unwrap_or_default();
            display_local_tracks(
                &local_tracks,
                &track_store,
                &master_tracks,
                &browser_widget,
                &browser_state,
                &status_label,
                &column_view,
                &app_config,
            );
            return;
        }

        // ── Playlist source: fetch playlist tracks ───────────────
        if let Some(playlist_id) = playlist_id {
            let playlist_source_key =
                format!("{}{playlist_id}", super::playback::PLAYLIST_SOURCE_PREFIX);
            let request = source_navigation
                .borrow_mut()
                .select(playlist_source_key.clone());
            *active_source_key.borrow_mut() = playlist_source_key.clone();
            pre_connect_selection.set(sel.selected());

            // Restore music column layout (not radio).
            apply_radio_columns(&column_view, false);
            // Restore column + browser visibility from config (issue #38:
            // opening a playlist must not reset hidden columns to default).
            let cfg = app_config.borrow();
            preferences::apply_column_visibility(&column_view, &cfg.visible_columns);
            preferences::update_browser_visibility(&browser_widget, &cfg.browser_views);
            drop(cfg);

            let cached = source_tracks.borrow().get(&playlist_source_key).cloned();
            display_tracks(
                cached.as_deref().unwrap_or_default(),
                &track_store,
                &master_tracks,
                &browser_widget,
                &browser_state,
                &status_label,
                &column_view,
            );

            load_playlist_source(
                rt_handle.clone(),
                source_registry.clone(),
                sidebar_store.clone(),
                playlist_id,
                request,
                PlaylistPublication::Open,
                source_navigation.clone(),
                source_tracks.clone(),
                active_source_key.clone(),
                track_store.clone(),
                master_tracks.clone(),
                browser_widget.clone(),
                browser_state.clone(),
                status_label.clone(),
                column_view.clone(),
            );
            return;
        }

        // ── USB device source: display its lifecycle catalogue ──
        if backend_type == "usb-device" {
            source_navigation.borrow_mut().select(key.clone());
            *active_source_key.borrow_mut() = key.clone();
            pre_connect_selection.set(sel.selected());

            let retained_failure = src.source_id().and_then(|source_id| {
                retained_removable_connect_failure(&source_registry, source_id)
            });

            // Restore music column layout if coming from radio.
            apply_radio_columns(&column_view, false);
            let cfg = app_config.borrow();
            preferences::apply_column_visibility(&column_view, &cfg.visible_columns);
            preferences::update_browser_visibility(&browser_widget, &cfg.browser_views);
            drop(cfg);

            // The removable controller starts registry-owned scanning at
            // mount arrival. Selection never opens the mount or constructs a
            // competing scan; it displays only the latest accepted pathless
            // snapshot, or an empty projection while the first scan is live.
            let tracks = source_tracks
                .borrow()
                .get(&key)
                .cloned()
                .unwrap_or_default();
            display_tracks(
                &tracks,
                &track_store,
                &master_tracks,
                &browser_widget,
                &browser_state,
                &status_label,
                &column_view,
            );
            if let Some(category) = retained_failure {
                status_label.set_text(
                    &category.user_message(&rust_i18n::t!("errors.remote.removable_backend")),
                );
            }
            return;
        }

        // ── Radio source: request one lifecycle-owned view ──────
        if is_radio_backend(&backend_type) {
            let request = source_navigation.borrow_mut().select(backend_type.clone());
            *active_source_key.borrow_mut() = backend_type.clone();
            pre_connect_selection.set(sel.selected());

            // Switch to radio column layout.
            apply_radio_columns(&column_view, true);
            // Hide browser for radio.
            browser_widget.set_visible(false);

            // Show a prior completed result while refreshing. If this source
            // has never loaded, clear the old source immediately.
            if let Some(cached) = source_tracks.borrow().get(&backend_type).cloned() {
                display_tracks(
                    &cached,
                    &track_store,
                    &master_tracks,
                    &browser_widget,
                    &browser_state,
                    &status_label,
                    &column_view,
                );
            } else {
                track_store.remove_all();
                tracklist::update_status(&status_label, &[]);
                *master_tracks.borrow_mut() = Vec::new();
            }

            let view_origin = radio_view_origin(&backend_type)
                .expect("exact built-in radio keys have a typed view origin");
            let registry = source_registry.clone();
            let refresh = Rc::new(move || {
                if registry
                    .refresh_builtin_radio_view(view_origin.clone())
                    .is_none()
                {
                    // Constructor failures are retained and deduplicated by
                    // the lifecycle reducer. `None` can also mean shutdown,
                    // so this call site must not manufacture a second or
                    // stale user-visible error.
                    tracing::debug!(view = ?view_origin, "Radio view refresh was not admitted");
                }
            });

            // Near Me requires explicit location consent before the registry
            // may ask its adapter to perform geolocation. The other static
            // views have no GTK-side prerequisite.
            if backend_type == super::radio::NEARME_SOURCE_KEY {
                let app_config = app_config.clone();
                let track_store = track_store.clone();
                let master_tracks = master_tracks.clone();
                let browser_widget = browser_widget.clone();
                let browser_state = browser_state.clone();
                let status_label = status_label.clone();
                let column_view = column_view.clone();
                let active_source_key = active_source_key.clone();
                let source_navigation = source_navigation.clone();
                let near_me_consent_request = near_me_consent_request.clone();
                let sidebar_selection = sel.clone();
                let source_tracks = source_tracks.clone();
                let sidebar_store = sidebar_store.clone();
                let win = win.clone();

                handle_radio_nearme(
                    &win,
                    app_config,
                    track_store,
                    master_tracks,
                    browser_widget,
                    browser_state,
                    status_label,
                    column_view,
                    active_source_key,
                    source_navigation,
                    request,
                    near_me_consent_request,
                    sidebar_store,
                    sidebar_selection,
                    source_tracks,
                    refresh,
                );
            } else {
                refresh();
            }
            return;
        }

        // ── Connected source: switch view ───────────────────────
        if src.connected() {
            source_navigation.borrow_mut().select(key.clone());
            *active_source_key.borrow_mut() = key.clone();
            pre_connect_selection.set(sel.selected());

            // Restore music column layout if coming from radio.
            apply_radio_columns(&column_view, false);
            // Restore column + browser visibility from config (issue #38:
            // connecting a remote source must not reset hidden columns to
            // default).
            let cfg = app_config.borrow();
            preferences::apply_column_visibility(&column_view, &cfg.visible_columns);
            preferences::update_browser_visibility(&browser_widget, &cfg.browser_views);
            drop(cfg);

            let st = source_tracks.borrow();
            let tracks = st.get(&key).cloned().unwrap_or_default();
            display_tracks(
                &tracks,
                &track_store,
                &master_tracks,
                &browser_widget,
                &browser_state,
                &status_label,
                &column_view,
            );
            return;
        }

        // ── Discovered (unauthenticated) ────────────────────────
        let server_name = src.name();
        let server_url = src.server_url();
        let advertised_route = src.advertised_route();
        let engine_tx = engine_tx.clone();
        let win = win.clone();
        let sidebar_store = sidebar_store.clone();
        let selected_pos = sel.selected();

        let backend_type = src.backend_type();
        let name_for_closure = server_name.clone();
        let url_for_closure = server_url.clone();
        let requires_password = src.requires_password();

        // Saved rows can predate the current URL policy. Reject an unsafe
        // standard-backend URL before it is displayed in an auth dialog,
        // logged by a connection task, or registered as source ownership.
        // The fixed error text cannot echo user-info or query credentials from
        // the rejected row.
        if let Err(message) = validate_remote_server_url(&server_url) {
            tracing::warn!(error = message, "Remote server URL rejected");
            let _ = engine_tx.try_send(LibraryEvent::Error(message.to_string()));
            return;
        }

        // Backend/session generations protect remote ownership, but they do
        // not say whether the user still wants this pending connection to
        // change the selected source when it completes.
        let connection_request = source_navigation.borrow_mut().select(key.clone());

        // For passwordless DAAP servers, bypass the dialog entirely
        // and connect directly.
        if backend_type == "daap" && !requires_password {
            let Some(source_id) = src.source_id() else {
                tracing::warn!("Remote source has no stable identity");
                return;
            };
            *pending_connection.borrow_mut() = Some(PendingConnection::new(
                key.clone(),
                connection_request.clone(),
            ));

            let server_url = url_for_closure.clone();
            let advertised_route = advertised_route.clone();
            let source = src.clone();
            let sidebar_store_for_generation = sidebar_store.clone();
            let sidebar_selection_for_generation = sel.clone();
            let pending_for_generation = pending_connection.clone();
            let request_for_generation = connection_request.clone();
            let generation = source_registry.connect_daap(
                source_id,
                move |generation| {
                    let bound = pending_for_generation
                        .borrow_mut()
                        .as_mut()
                        .filter(|pending| pending.request() == &request_for_generation)
                        .is_some_and(|pending| {
                            pending.bind_lifecycle(
                                source_id,
                                generation,
                                ConnectionIntentKind::PasswordlessDaap,
                            )
                        });
                    debug_assert!(bound, "passwordless DAAP intent is bound before spawn");
                    source.set_connecting_generation(generation);
                    super::window::rebind_sidebar_source(
                        &sidebar_store_for_generation,
                        &sidebar_selection_for_generation,
                        selected_pos,
                        &source,
                        true,
                    );
                },
                move || async move {
                    info!("Connecting to passwordless DAAP server...");
                    crate::daap::DaapBackend::login_with_route(&server_url, None, advertised_route)
                        .await
                },
            );
            if generation.is_none() {
                *pending_connection.borrow_mut() = None;
                tracing::debug!("Skipping DAAP connect during shutdown or after source retirement");
            }
            return;
        }

        // Set the pending-connection guard *before* the keyring lookup or
        // the auth dialog so a second sidebar click meanwhile is ignored at
        // the top of this handler. The submit closure and the cancel callback
        // clear it when appropriate.
        *pending_connection.borrow_mut() = Some(PendingConnection::new(
            key.clone(),
            connection_request.clone(),
        ));

        let sign_in = RemoteSignIn {
            window: win.clone(),
            pending_connection: pending_connection.clone(),
            source_navigation: source_navigation.clone(),
            connection_request,
            selection: (*sel).clone(),
            sidebar_store: sidebar_store.clone(),
            active_source_key: active_source_key.clone(),
            source_registry: source_registry.clone(),
            server_credentials: server_credentials.clone(),
            server_name: name_for_closure,
            server_url: url_for_closure,
            backend_type,
        };

        match sign_in_plan(src, &server_credentials) {
            SignInPlan::LookUp(source_id, endpoint) => {
                sign_in.look_up_remembered(source_id, endpoint);
            }
            SignInPlan::Dialog(offer) => sign_in.show_dialog(offer),
        }
    });
}

/// One user intent to sign in to a remote row, shared by the keyring lookup,
/// the auth dialog, and the connection it starts.
#[derive(Clone)]
struct RemoteSignIn {
    window: adw::ApplicationWindow,
    pending_connection: Rc<RefCell<Option<PendingConnection>>>,
    source_navigation: Rc<RefCell<SourceNavigation>>,
    connection_request: SourceRequest,
    selection: gtk::SingleSelection,
    sidebar_store: gtk::gio::ListStore,
    active_source_key: Rc<RefCell<String>>,
    source_registry: crate::source_registry::SourceRegistry,
    server_credentials: ServerCredentialsUi,
    server_name: String,
    server_url: String,
    backend_type: String,
}

impl RemoteSignIn {
    /// The exact row this intent may still act on. A stale intent releases
    /// only its own pending guard.
    fn admit(&self) -> Option<(u32, SourceObject)> {
        prepare_remote_auth_submission(
            &self.pending_connection,
            &self.source_navigation.borrow(),
            &self.connection_request,
            &self.sidebar_store,
            &self.server_url,
            &self.backend_type,
        )
    }

    /// Read the keyring off the GTK thread, then sign in silently or show the
    /// dialog. With no keyring, or a locked one, the dialog says so.
    fn look_up_remembered(self, source_id: SourceId, endpoint: ServerEndpoint) {
        let lookup = self
            .server_credentials
            .service()
            .lookup(source_id, endpoint);
        glib::MainContext::ref_thread_default().spawn_local(async move {
            match lookup.await {
                RememberedLookup::Use(credential) => {
                    self.connect_remembered(source_id, &credential);
                }
                RememberedLookup::Ask { can_remember } => {
                    if self.admit().is_none() {
                        tracing::debug!("Sign-in was abandoned during the keyring lookup");
                        return;
                    }
                    self.show_dialog(if can_remember {
                        RememberOffer::Available
                    } else {
                        RememberOffer::Unavailable
                    });
                }
            }
        });
    }

    fn connect_remembered(&self, source_id: SourceId, credential: &RememberedCredential) {
        let Some((current_pos, source)) = self.admit() else {
            tracing::debug!("Ignoring remembered credentials for an abandoned sign-in");
            return;
        };
        // Re-check the binding against the row as it is now: the secret is
        // used only by the saved server it was stored for, at the exact
        // endpoint that accepted it.
        let secret = remembered_endpoint(&source, &self.server_credentials)
            .filter(|_| source.source_id() == Some(source_id))
            .filter(|_| !source.remembered_credentials_rejected())
            .and_then(|endpoint| credential.secret_for(&endpoint).cloned());
        let Some(secret) = secret else {
            *self.pending_connection.borrow_mut() = None;
            tracing::debug!("Remembered credentials no longer match this server");
            return;
        };
        let on_generation = self.on_generation(
            source_id,
            current_pos,
            source.clone(),
            ConnectionIntentKind::RememberedCredentials,
        );
        let generation = connect_remembered(
            &self.source_registry,
            source_id,
            self.server_name.clone(),
            source.server_url(),
            secret,
            on_generation,
        );
        if generation.is_none() {
            *self.pending_connection.borrow_mut() = None;
            tracing::debug!(
                backend = %self.backend_type,
                "Skipping remote connect during shutdown or after source retirement"
            );
        }
    }

    fn on_generation(
        &self,
        source_id: SourceId,
        current_pos: u32,
        source: SourceObject,
        kind: ConnectionIntentKind,
    ) -> impl FnOnce(u64) {
        let store = self.sidebar_store.clone();
        let selection = self.selection.clone();
        let pending = self.pending_connection.clone();
        let request = self.connection_request.clone();
        move |generation| {
            let bound = pending
                .borrow_mut()
                .as_mut()
                .filter(|pending| pending.request() == &request)
                .is_some_and(|pending| pending.bind_lifecycle(source_id, generation, kind));
            debug_assert!(bound, "remote intent is bound before spawn");
            source.set_connecting_generation(generation);
            super::window::rebind_sidebar_source(&store, &selection, current_pos, &source, true);
        }
    }

    /// If the user cancels / escapes the auth dialog, drop the
    /// pending-connection guard so the next sidebar click works.
    fn on_cancel(&self) -> impl FnOnce() {
        let pending = self.pending_connection.clone();
        let navigation = self.source_navigation.clone();
        let request = self.connection_request.clone();
        let selection = self.selection.clone();
        let store = self.sidebar_store.clone();
        let active_key = self.active_source_key.clone();
        move || {
            let owns_pending = pending
                .borrow()
                .as_ref()
                .is_some_and(|pending| pending.request() == &request);
            if owns_pending {
                *pending.borrow_mut() = None;
                if navigation.borrow().is_current(&request) {
                    with_active_source_key_snapshot(&active_key, |fallback_source_key| {
                        super::window::select_sidebar_source_key(
                            &store,
                            &selection,
                            fallback_source_key,
                        );
                    });
                }
            }
        }
    }

    fn show_dialog(self, remember: RememberOffer) {
        let window = self.window.clone();
        let server_name = self.server_name.clone();
        let server_url = self.server_url.clone();
        let policy = CredentialPolicy::for_backend(&self.backend_type);
        let on_cancel = self.on_cancel();
        show_auth_dialog(
            &window,
            &server_name,
            &server_url,
            policy,
            remember,
            move |user, pass, remember| self.submit(user, pass, remember),
            on_cancel,
        );
    }

    fn submit(&self, user: String, pass: String, remember: bool) {
        // Discovery may update or withdraw the route while the user is
        // typing. A dialog response owns no authority by itself: require the
        // original pending/navigation intent and snapshot the exact current
        // row only at submission time.
        let Some((current_pos, submitted_source)) = self.admit() else {
            tracing::debug!("Ignoring stale, withdrawn, or duplicate authentication submission");
            return;
        };
        let advertised_route = submitted_source.advertised_route();
        let Some(source_id) = submitted_source.source_id() else {
            *self.pending_connection.borrow_mut() = None;
            tracing::warn!("Remote source has no stable identity");
            return;
        };
        let on_generation = self.on_generation(
            source_id,
            current_pos,
            submitted_source.clone(),
            ConnectionIntentKind::Interactive,
        );
        // Only a saved row, connecting through its configured URL, may
        // remember what its server accepts.
        let sink = remembered_endpoint(&submitted_source, &self.server_credentials)
            .filter(|_| advertised_route.is_none())
            .and_then(|_| {
                self.server_credentials.sink(
                    remember,
                    source_id,
                    &self.server_name,
                    &self.backend_type,
                    &submitted_source.server_url(),
                )
            });
        let server_url = self.server_url.clone();
        let server_name = self.server_name.clone();
        let source_registry = &self.source_registry;

        let generation = match self.backend_type.as_str() {
            "jellyfin" => source_registry.connect_jellyfin_session(
                source_id,
                on_generation,
                move || async move {
                    info!("Authenticating with Jellyfin...");
                    let client = crate::jellyfin::client::JellyfinClient::authenticate_with_route(
                        &server_url,
                        &user,
                        &pass,
                        advertised_route,
                    )
                    .await?;
                    if let Some(sink) = &sink {
                        sink.jellyfin(&client);
                    }
                    Ok(crate::jellyfin::JellyfinBackend::stage_authenticated(
                        &server_name,
                        client,
                    ))
                },
            ),
            "plex" => {
                // A purely discovered host is unverified: it gets no plex.tv
                // token until plex.tv vouches for it.
                let discovered =
                    !super::discovery_handler::is_configured_source(source_registry, source_id);
                source_registry.connect_standard(source_id, on_generation, move || async move {
                    use crate::plex::client::PlexClient;
                    info!("Authenticating with Plex...");
                    let client = if discovered {
                        PlexClient::authenticate_discovered(
                            &server_url,
                            &user,
                            &pass,
                            advertised_route,
                        )
                        .await?
                    } else {
                        PlexClient::authenticate_with_route(
                            &server_url,
                            &user,
                            &pass,
                            advertised_route,
                        )
                        .await?
                    };
                    let token = sink.as_ref().map(|_| client.auth_token());
                    let backend = crate::plex::PlexBackend::from_client(&server_name, client).await;
                    remember_after(backend, || {
                        if let (Some(sink), Some(token)) = (&sink, token) {
                            sink.plex(token);
                        }
                    })
                })
            }
            "daap" => source_registry.connect_daap(source_id, on_generation, move || async move {
                info!("Connecting to DAAP server...");
                let password = (!pass.is_empty()).then_some(pass.as_str());
                let backend = crate::daap::DaapBackend::login_with_route(
                    &server_url,
                    password,
                    advertised_route,
                )
                .await;
                remember_after(backend, || {
                    if let (Some(sink), Some(password)) = (&sink, password) {
                        sink.daap(password);
                    }
                })
            }),
            _ => source_registry.connect_standard(source_id, on_generation, move || async move {
                info!("Authenticating with Subsonic...");
                let backend = crate::subsonic::SubsonicBackend::connect_with_route(
                    &server_url,
                    &user,
                    &pass,
                    advertised_route,
                )
                .await;
                remember_after(backend, || {
                    if let Some(sink) = &sink {
                        sink.subsonic(&user, &pass);
                    }
                })
            }),
        };
        if generation.is_none() {
            *self.pending_connection.borrow_mut() = None;
            tracing::debug!(
                backend = %self.backend_type,
                "Skipping remote connect during shutdown or after source retirement"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::rc::Rc;

    use url::Url;

    use super::{
        cache_source_completion, evict_source_completion, playlist_load_kind_for_id,
        playlist_navigation_id, playlist_unavailable_reason_text_for_locale,
        prepare_remote_auth_submission, remote_failure_category, resolve_source_key,
        retained_removable_connect_failure, with_active_source_key_snapshot, PendingConnection,
        PlaylistLoadKind, PlaylistProjection, PlaylistRowUnavailableReason, RemoteFailureCategory,
        SourceNavigation, SourceObject, TrackObject,
    };
    use crate::architecture::error::BackendError;
    use crate::architecture::AdvertisedHttpRoute;
    use crate::local::playlist_sidebar::{PlaylistSidebarEntry, PlaylistSidebarKind};

    fn projected_track(label: &str) -> TrackObject {
        TrackObject::new(
            1,
            label,
            60,
            "Fixture Artist",
            "Fixture Album",
            "Fixture Genre",
            "",
            2026,
            "2026-07-17",
            320,
            48_000,
            0,
            "flac",
            &format!("file:///fixture/{label}.flac"),
        )
    }

    #[test]
    fn stable_removable_identity_and_explicit_view_keys_precede_legacy_fallbacks() {
        assert_eq!(
            resolve_source_key(
                "device:uuid:123",
                "stable-id",
                "file:///legacy",
                "usb-device"
            ),
            "stable-id"
        );
        assert_eq!(
            resolve_source_key("", "stable-id", "https://music.example.test", "subsonic"),
            "stable-id"
        );
        assert_eq!(
            resolve_source_key("", "", "", "radio-topvote"),
            "radio-topvote"
        );
        assert_eq!(resolve_source_key("", "stable-id", "", "local"), "local");
        assert_eq!(resolve_source_key("", "", "", ""), "local");
    }

    #[test]
    fn playlist_connect_routing_uses_typed_identity_not_compatibility_backend() {
        let playlist = SourceObject::playlist_entry(&PlaylistSidebarEntry::new(
            "typed-id",
            "Typed",
            PlaylistSidebarKind::EditableSmart,
        ));
        for compatibility_backend in ["unexpected-legacy-value", "local"] {
            playlist.set_compatibility_backend_type_for_test(compatibility_backend);
            assert_eq!(
                playlist_navigation_id(&playlist).as_deref(),
                Some("typed-id")
            );
        }

        let impostor = SourceObject::source("Impostor", "playlist", "view-list-symbolic");
        assert_eq!(playlist_navigation_id(&impostor), None);
    }

    #[test]
    fn linked_smart_parent_corruption_uses_mirror_projection_and_stale_kind_fails_closed() {
        use crate::db::entities::server_playlist_link::{
            ServerPlaylistLocalState, ServerPlaylistRemoteState,
        };

        let store = gtk::gio::ListStore::new::<SourceObject>();
        let mirror = SourceObject::playlist_entry(&PlaylistSidebarEntry::new(
            "typed-id",
            "Mirror",
            PlaylistSidebarKind::PullMirror {
                local_state: ServerPlaylistLocalState::Clean,
                remote_state: ServerPlaylistRemoteState::Present,
            },
        ));
        store.append(&mirror);

        // Link presence already won over a corrupt parent `is_smart` bit when
        // the engine published this typed row. The loader never consults that
        // compatibility bit and must therefore choose stored mirror entries.
        let captured = playlist_load_kind_for_id(&store, "typed-id");
        assert_eq!(captured, Some(PlaylistLoadKind::PullMirror));
        assert_eq!(
            captured.expect("typed mirror").projection(),
            PlaylistProjection::StoredEntries
        );

        store.remove(0);
        store.append(&SourceObject::playlist_entry(&PlaylistSidebarEntry::new(
            "typed-id",
            "Now smart",
            PlaylistSidebarKind::EditableSmart,
        )));
        assert_ne!(playlist_load_kind_for_id(&store, "typed-id"), captured);

        store.remove(0);
        store.append(&SourceObject::playlist_entry(&PlaylistSidebarEntry::new(
            "typed-id",
            "Mirror with new state",
            PlaylistSidebarKind::PullMirror {
                local_state: ServerPlaylistLocalState::Conflict,
                remote_state: ServerPlaylistRemoteState::Missing,
            },
        )));
        assert_eq!(
            playlist_load_kind_for_id(&store, "typed-id"),
            captured,
            "durable status changes do not change the mirror projection class"
        );
    }

    #[test]
    fn connecting_and_auth_cancel_selection_release_active_key_before_reentry() {
        let active_source_key = Rc::new(RefCell::new("local".to_string()));

        // Both the connecting-row guard and auth-cancel callback use this
        // boundary immediately before a synchronous selection change. Model
        // the re-entered Local handler by mutably borrowing the same cell.
        for replacement in ["local-after-connecting", "local-after-cancel"] {
            with_active_source_key_snapshot(&active_source_key, |snapshot| {
                assert!(snapshot.starts_with("local"));
                *active_source_key.borrow_mut() = replacement.to_string();
            });
        }

        assert_eq!(&*active_source_key.borrow(), "local-after-cancel");
    }

    #[test]
    fn production_completion_boundary_rejects_reversed_source_results() {
        let navigation = Rc::new(RefCell::new(SourceNavigation::new("local")));
        let source_tracks = Rc::new(RefCell::new(HashMap::new()));
        let active_source_key = Rc::new(RefCell::new("local".to_string()));

        let stale = navigation.borrow_mut().select("playlist:fixture");
        navigation.borrow_mut().select("local");
        let current = navigation.borrow_mut().select("playlist:fixture");
        *active_source_key.borrow_mut() = "playlist:fixture".to_string();

        assert!(cache_source_completion(
            &navigation,
            &current,
            &source_tracks,
            &[projected_track("current")],
            &active_source_key,
        ));
        assert!(!cache_source_completion(
            &navigation,
            &stale,
            &source_tracks,
            &[projected_track("stale")],
            &active_source_key,
        ));
        assert!(
            !evict_source_completion(&navigation, &stale, &source_tracks, &active_source_key,),
            "a stale missing-result callback must not evict the newer projection"
        );
        assert_eq!(
            source_tracks.borrow()["playlist:fixture"][0].title(),
            "current"
        );

        let background = navigation.borrow_mut().select("radio-topvote");
        navigation.borrow_mut().select("local");
        *active_source_key.borrow_mut() = "local".to_string();
        assert!(!cache_source_completion(
            &navigation,
            &background,
            &source_tracks,
            &[projected_track("background")],
            &active_source_key,
        ));
        assert_eq!(
            source_tracks.borrow()["radio-topvote"][0].title(),
            "background"
        );
    }

    #[tokio::test]
    async fn removable_selection_replays_a_retained_background_scan_failure() {
        let registry =
            crate::source_registry::SourceRegistry::new(tokio::runtime::Handle::current());
        let source_id = crate::architecture::SourceId::removable("test:retained-scan-failure")
            .expect("removable source identity");
        let claim = registry
            .claim_provenance(
                source_id,
                crate::source_lifecycle::SourceProvenance::Removable,
            )
            .expect("claim removable provenance");
        let missing_mount = std::env::temp_dir().join(format!(
            "tributary-missing-removable-{}",
            uuid::Uuid::new_v4()
        ));
        registry
            .connect_removable(source_id, missing_mount, |_| {})
            .expect("admit failing removable scan");

        let category = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Some(category) = retained_removable_connect_failure(&registry, source_id) {
                    break category;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("removable failure becomes visible");
        assert_eq!(category, RemoteFailureCategory::Backend);
        let message = category.user_message("Removable media");
        assert!(message.contains("Removable media"));
        assert!(!message.contains("tributary-missing-removable"));
        assert_eq!(
            retained_removable_connect_failure(&registry, source_id),
            Some(RemoteFailureCategory::Backend),
            "reading the UI status must not consume the retained lifecycle failure"
        );

        assert!(registry.release_provenance(source_id, claim));
        registry.shutdown().wait().await;
    }

    fn advertised_route(address: &str) -> AdvertisedHttpRoute {
        AdvertisedHttpRoute::new(
            &Url::parse("http://mini.local:4533").expect("route origin"),
            [address.parse::<SocketAddr>().expect("route address")],
        )
        .expect("advertised route")
    }

    #[test]
    fn auth_submission_snapshots_the_current_discovery_route() {
        let store = gtk::gio::ListStore::new::<super::SourceObject>();
        let source = super::SourceObject::manual(
            "Subsonic",
            "subsonic",
            "http://mini.local:4533",
            crate::architecture::SourceId::random(),
        );
        source.set_advertised_route(Some(advertised_route("127.0.0.1:1")));
        store.append(&source);

        let mut navigation = SourceNavigation::new("local");
        let request = navigation.select("http://mini.local:4533");
        let pending = RefCell::new(Some(PendingConnection::new(
            "http://mini.local:4533",
            request.clone(),
        )));

        let refreshed_route = advertised_route("127.0.0.2:2");
        source.set_advertised_route(Some(refreshed_route.clone()));
        let (_, admitted) = prepare_remote_auth_submission(
            &pending,
            &navigation,
            &request,
            &store,
            "HTTP://MINI.LOCAL:4533/",
            "subsonic",
        )
        .expect("current submission");

        assert_eq!(admitted.advertised_route(), Some(refreshed_route));
        assert!(pending.borrow().is_some());
    }

    #[test]
    fn stale_or_withdrawn_auth_submission_releases_only_its_own_guard() {
        let store = gtk::gio::ListStore::new::<super::SourceObject>();
        let mut navigation = SourceNavigation::new("local");
        let stale = navigation.select("http://mini.local:4533");
        let pending = RefCell::new(Some(PendingConnection::new(
            "http://mini.local:4533",
            stale.clone(),
        )));
        navigation.select("local");

        assert!(prepare_remote_auth_submission(
            &pending,
            &navigation,
            &stale,
            &store,
            "http://mini.local:4533",
            "subsonic",
        )
        .is_none());
        assert!(pending.borrow().is_none());

        let old = navigation.select("http://mini.local:4533");
        let newer = navigation.select("http://mini.local:4533");
        *pending.borrow_mut() = Some(PendingConnection::new(
            "http://mini.local:4533",
            newer.clone(),
        ));
        assert!(prepare_remote_auth_submission(
            &pending,
            &navigation,
            &old,
            &store,
            "http://mini.local:4533",
            "subsonic",
        )
        .is_none());
        assert_eq!(
            pending.borrow().as_ref().map(PendingConnection::request),
            Some(&newer)
        );

        assert!(prepare_remote_auth_submission(
            &pending,
            &navigation,
            &newer,
            &store,
            "http://mini.local:4533",
            "subsonic",
        )
        .is_none());
        assert!(pending.borrow().is_none());
    }

    #[test]
    fn remote_failures_have_typed_secret_free_categories_and_messages() {
        const SECRET: &str = "server-supplied-secret";
        let connection = BackendError::ConnectionFailed {
            message: SECRET.to_string(),
            source: None,
        };
        let cases = [
            (connection, RemoteFailureCategory::Connection),
            (
                BackendError::Timeout { duration_secs: 10 },
                RemoteFailureCategory::Timeout,
            ),
            (
                BackendError::AuthenticationFailed {
                    message: SECRET.to_string(),
                },
                RemoteFailureCategory::Authentication,
            ),
            (
                BackendError::ParseError {
                    message: SECRET.to_string(),
                    source: None,
                },
                RemoteFailureCategory::Response,
            ),
        ];
        for (error, expected) in cases {
            let category = remote_failure_category(&error);
            assert_eq!(category, expected);
            assert!(!category.as_str().contains(SECRET));
            assert!(!category.log_message().contains(SECRET));
            assert!(!category.user_message("Subsonic").contains(SECRET));
        }
    }

    #[test]
    fn remote_json_parse_failures_keep_category_without_response_content() {
        let sentinel = "UI-PARSE-SENTINEL-1b7e";
        let body = format!(r#""{sentinel}""#);
        let error = crate::architecture::remote_json::parse_remote_json::<u32>(
            "Failed to parse remote JSON",
            body.as_bytes(),
        )
        .expect_err("wrong-type body must fail");

        // The fixed categories consumers rely on are preserved...
        assert_eq!(
            remote_failure_category(&error),
            RemoteFailureCategory::Response
        );
        assert_eq!(
            crate::source_registry::failure_category(&error),
            crate::source_lifecycle::FailureCategory::InvalidResponse
        );

        // ...while every user-facing and diagnostic projection stays
        // content-free.
        let category = remote_failure_category(&error);
        assert!(!category.as_str().contains(sentinel));
        assert!(!category.log_message().contains(sentinel));
        assert!(!category.user_message("Subsonic").contains(sentinel));
        let rendered = format!(
            "{error:?}\n{error}\n{}",
            crate::architecture::remote_json::rendered_error_chain(&error)
        );
        assert!(
            !rendered.contains(sentinel),
            "UI/log projection leaked response content: {rendered}"
        );
    }

    #[test]
    fn remote_failure_messages_are_localized_for_every_catalog() {
        const BACKEND: &str = "TestBackend";
        let categories = [
            RemoteFailureCategory::Authentication,
            RemoteFailureCategory::Connection,
            RemoteFailureCategory::Timeout,
            RemoteFailureCategory::Response,
            RemoteFailureCategory::AuthenticationMethod,
            RemoteFailureCategory::Backend,
        ];

        for category in categories {
            let english = category.user_message_for_locale(BACKEND, "en");
            assert!(english.contains(BACKEND));
            assert!(!english.contains("%{backend}"));

            for locale in rust_i18n::available_locales!() {
                let localized = category.user_message_for_locale(BACKEND, &locale);
                assert!(
                    localized.contains(BACKEND),
                    "{locale} must interpolate the backend name for {category:?}"
                );
                assert!(!localized.contains("%{backend}"));
                if locale != "en" {
                    assert_ne!(
                        localized, english,
                        "{locale} must not fall back to English for {category:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn every_playlist_unavailable_state_has_non_fallback_localized_copy() {
        let reasons = [
            PlaylistRowUnavailableReason::LocalTrackMissing,
            PlaylistRowUnavailableReason::LocalTrackUnmatched,
            PlaylistRowUnavailableReason::SourceUnavailable,
            PlaylistRowUnavailableReason::UnsupportedSource,
            PlaylistRowUnavailableReason::InvalidCatalogue,
            PlaylistRowUnavailableReason::TrackMissing,
        ];
        let english_title =
            rust_i18n::t!("regular_playlist.unavailable_track", locale = "en").into_owned();
        let english_reasons =
            reasons.map(|reason| playlist_unavailable_reason_text_for_locale(reason, "en"));

        for locale in rust_i18n::available_locales!() {
            let title =
                rust_i18n::t!("regular_playlist.unavailable_track", locale = locale).into_owned();
            assert!(!title.is_empty(), "{locale}: empty unavailable title");
            for (reason, english) in reasons.into_iter().zip(english_reasons.iter()) {
                let localized = playlist_unavailable_reason_text_for_locale(reason, &locale);
                assert!(!localized.is_empty(), "{locale}: empty {reason:?} copy");
                if locale != "en" {
                    assert_ne!(
                        localized,
                        english.as_str(),
                        "{locale}: fallback for {reason:?}"
                    );
                }
            }
            if locale != "en" {
                assert_ne!(title, english_title, "{locale}: unavailable title fallback");
            }
        }
    }
}
