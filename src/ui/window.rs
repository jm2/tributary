//! Main application window — assembles all UI components and bridges
//! the background library engine, the GStreamer player, and the OS
//! media controls to the GTK main thread.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use chrono::Utc;
use gtk::glib;
use tracing::{info, warn};

use crate::audio::local_output::LocalOutput;
use crate::audio::output::AudioOutput;
use crate::audio::{PlayerEvent, PlayerEventGeneration, PlayerState};
use crate::desktop_integration::{relative_seek_target, MediaAction};
use crate::local::engine::{
    LibraryEngine, LibraryEvent, RootReauthorizationOutcome, RootReauthorizationRequest,
};
use crate::local::playlist_sidebar::{
    PlaylistSidebarEntry, PlaylistSidebarRevision, PlaylistSidebarSnapshot, PlaylistSidebarState,
};
use crate::ui::header_bar::RepeatMode;

use super::browser;
use super::folder_browser;
use super::header_bar;
use super::local_row_batch::LocalRowBatch;
use super::objects::{HeaderKind, SourceObject, TrackObject};
use super::output_dialogs::{load_saved_outputs_reporting, show_add_output_dialog};
use super::persistence::{
    extract_hwnd, load_css, load_repeat_mode, load_shuffle, load_window_geometry,
    restore_sort_state, save_repeat_mode, save_shuffle, save_sort_state, save_window_geometry,
};
use super::playback::{
    admit_history_credit, advance_track, advance_track_from_user, display_duration_ms,
    play_or_start, play_track_at, previous_or_restart_from_user, recover_from_failed_load,
    refresh_projected_library_uris, replay_current, retry_pending_history_credit_before_transition,
    shows_local_library_track, stop_playback, toggle_or_start, BufferingTracker, LoadFailure,
    PlaybackContext, PlaybackSession, QueueTrackRefresh, PLAYLIST_SOURCE_PREFIX,
};
use super::preferences;
use super::root_trust;
use super::server_dialogs::{load_saved_servers, remove_saved_server, show_add_server_dialog};
use super::sidebar;
use super::source_connect::{PlaylistChange, PlaylistPublication};
use super::source_navigation::{
    ConnectionIntentKind, PendingConnection, SourceNavigation, SourceRequest,
};
use super::tracklist;
use super::window_state::WindowState;

/// Default window dimensions.
const DEFAULT_WIDTH: i32 = 1400;
const DEFAULT_HEIGHT: i32 = 850;

/// Sidebar paned default position (px from left): room for a playlist name
/// of about 25 characters. `window.json` keeps the user's own.
const SIDEBAR_POS: i32 = 240;

/// Browser paned default position (px from top of right content area):
/// about six rows in each pane. `window.json` keeps the user's own.
const BROWSER_POS: i32 = 260;

type SharedAudioOutput = Rc<RefCell<Box<dyn AudioOutput>>>;
type PlaybackUiReset = Rc<dyn Fn()>;
type SourcePlaybackInvalidator = Rc<dyn Fn(&str)>;
type PlaylistPlaybackInvalidator = Rc<dyn Fn(crate::architecture::SourceId)>;

#[cfg(target_os = "windows")]
fn try_enable_snap_layout(
    window: &adw::ApplicationWindow,
    header: &adw::HeaderBar,
    attempt: &'static str,
) -> Option<bool> {
    let hwnd = extract_hwnd(window)?;
    tracing::info!(attempt, "Installing Windows Snap Layout subclass");
    Some(super::win32_snap::enable_snap_layout(hwnd, window, header))
}

/// Keep coordinator ingress ahead of the history/UI reducers for one current
/// player event.  The two callbacks make the ordering explicit and keep the
/// rule independently testable without a GTK main loop.
fn observe_player_event_before_history<T>(
    observe: impl FnOnce(),
    record_history: impl FnOnce() -> T,
) -> T {
    observe();
    record_history()
}

/// Apply one scrubber intent without carrying a session or output borrow
/// across the coordinator discontinuity boundary.
///
/// Every callback is invoked to completion before the next one begins.  A
/// stale generation returns before reading the output or mutating any owner.
fn apply_current_seek_intent(
    generation: PlayerEventGeneration,
    target_ms: u64,
    accepts: impl FnOnce(PlayerEventGeneration) -> bool,
    position_ms: impl FnOnce() -> u64,
    record_history: impl FnOnce(PlayerEventGeneration, u64, u64),
    observe_discontinuity: impl FnOnce(PlayerEventGeneration),
    seek_output: impl FnOnce(u64),
) -> bool {
    if !accepts(generation) {
        return false;
    }

    let actual_position_ms = position_ms();
    record_history(generation, actual_position_ms, target_ms);
    observe_discontinuity(generation);
    seek_output(target_ms);
    true
}

/// Seek the current item for the user, recording the jump for play history
/// and Last.fm. `generation` is the item the request was made for; a stale
/// one is ignored.
fn seek_current_item(
    session: &RefCell<PlaybackSession>,
    output: &RefCell<Box<dyn AudioOutput>>,
    lastfm: &crate::lastfm::playback_coordinator::LastFmPlaybackCoordinatorBinding,
    generation: PlayerEventGeneration,
    target_ms: u64,
) -> bool {
    apply_current_seek_intent(
        generation,
        target_ms,
        |generation| session.borrow().accepts_event_generation(generation),
        || output.borrow().position_ms().unwrap_or(0),
        |generation, actual_position_ms, target_ms| {
            let _ = session.borrow_mut().observe_history_seek(
                generation,
                actual_position_ms,
                target_ms,
            );
        },
        |generation| {
            let _ = lastfm.observe_discontinuity(generation);
        },
        |target_ms| output.borrow().seek_to(target_ms),
    )
}

/// Seek the current item for the desktop's media controls.
fn seek_from_desktop(ctx: &PlaybackContext, target_ms: u64) {
    super::open_files::invalidate_admission();
    let generation = ctx.session.borrow().current_event_generation();
    let _ = seek_current_item(
        &ctx.session,
        &ctx.active_output,
        &ctx.lastfm_playback,
        generation,
        target_ms,
    );
}

/// Upper bound on the close drain. A tracked operation stuck in kernel I/O
/// must not leave an inert window on screen forever; past this deadline the
/// window closes and the process exits with the drain unfinished.
const CLOSE_DRAIN_DEADLINE: Duration = Duration::from_secs(30);

/// The close-drain step in progress, logged if the deadline expires.
#[derive(Clone, Copy, Debug)]
enum CloseDrainStage {
    LastFm,
    LibraryFlush,
    Sources,
    ServerPlaylists,
}

/// Join the application-owned bridge/runtime generation before terminating
/// the process coordinator or revoking source authority.
///
/// The GTK close callback starts the application drain synchronously, then
/// hands its unique join side to this asynchronous phase. Keeping the
/// downstream callbacks behind the awaited future makes the ordering
/// independently testable without a GTK main loop.
async fn drain_lastfm_application_before_sources<ApplicationDrain, Coordinator, Sources>(
    application_drain: ApplicationDrain,
    shutdown_coordinator: impl FnOnce() -> Coordinator,
    shutdown_sources: impl FnOnce() -> Sources,
) -> (ApplicationDrain::Output, Coordinator, Sources)
where
    ApplicationDrain: Future,
{
    let application_result = application_drain.await;
    let coordinator_result = shutdown_coordinator();
    let source_barrier = shutdown_sources();
    (application_result, coordinator_result, source_barrier)
}

/// Resume the account a previous session connected, once the persisted
/// policy grants consent and enablement. A refused start (no stored account,
/// locked vault) leaves the owner dormant; the settings surface can retry.
async fn resume_lastfm_account(
    application: &crate::lastfm::production::LastFmApplicationHandle,
    policy: &crate::lastfm::policy::LastFmLivePolicy,
) {
    let Ok(activation) =
        crate::lastfm::production::LastFmApplicationActivation::issue_from_policy_generation(
            &policy.snapshot(),
        )
    else {
        return;
    };
    match application.try_activate(activation) {
        Ok(operation) => match operation.wait().await {
            Ok(()) => info!("Last.fm scrobbling resumed"),
            Err(error) => info!(category = %error, "Last.fm scrobbling did not resume"),
        },
        Err(error) => warn!(category = %error, "Last.fm resume was not admitted"),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LastFmDatabaseCompositionOutcome {
    UnavailableBuild,
    Attached,
    AlreadyAttached,
    Retired,
    Rejected(crate::lastfm::production::LastFmApplicationAdmissionError),
    Failed(crate::lastfm::production::LastFmApplicationCommandError),
}

/// Attach the migrated application database only while the production owner
/// is waiting for its first attachment.
///
/// Passing attachment through a callback is deliberate: a phase already known
/// to be unavailable, attached, or retired avoids even cloning the database.
/// A concurrent close can still reject the callback's short-lived clone. The
/// returned fixed category keeps local-library startup independent from this
/// optional integration while making the shipping decision directly testable.
async fn compose_lastfm_database<Attach, Completion>(
    phase: crate::lastfm::production::LastFmApplicationPhase,
    attach: Attach,
) -> LastFmDatabaseCompositionOutcome
where
    Attach:
        FnOnce() -> Result<Completion, crate::lastfm::production::LastFmApplicationAdmissionError>,
    Completion:
        Future<Output = Result<(), crate::lastfm::production::LastFmApplicationCommandError>>,
{
    use crate::lastfm::production::{
        LastFmApplicationAdmissionError, LastFmApplicationCommandError, LastFmApplicationPhase,
    };

    match phase {
        LastFmApplicationPhase::UnavailableBuild => {
            LastFmDatabaseCompositionOutcome::UnavailableBuild
        }
        LastFmApplicationPhase::AwaitingDatabase => match attach() {
            Ok(completion) => match completion.await {
                Ok(()) => LastFmDatabaseCompositionOutcome::Attached,
                Err(LastFmApplicationCommandError::OwnerStopped) => {
                    LastFmDatabaseCompositionOutcome::Retired
                }
                Err(error) => LastFmDatabaseCompositionOutcome::Failed(error),
            },
            Err(LastFmApplicationAdmissionError::Closed) => {
                LastFmDatabaseCompositionOutcome::Retired
            }
            Err(LastFmApplicationAdmissionError::DatabaseAlreadyAttached) => {
                LastFmDatabaseCompositionOutcome::AlreadyAttached
            }
            Err(error) => LastFmDatabaseCompositionOutcome::Rejected(error),
        },
        LastFmApplicationPhase::AwaitingConsent
        | LastFmApplicationPhase::Starting
        | LastFmApplicationPhase::Active => LastFmDatabaseCompositionOutcome::AlreadyAttached,
        LastFmApplicationPhase::ShuttingDown
        | LastFmApplicationPhase::Stopped
        | LastFmApplicationPhase::Failed => LastFmDatabaseCompositionOutcome::Retired,
    }
}

/// Registry transitions re-check the active proof rather than globally
/// retiring playback.  This preserves an unrelated source's occurrence and
/// lets same-session catalogue refreshes be decided by exact authority.
fn revalidate_before_source_reconciliation<T>(
    revalidate_active_authority: impl FnOnce(),
    reconcile_source_projection: impl FnOnce() -> T,
) -> T {
    revalidate_active_authority();
    reconcile_source_projection()
}

/// Apply a synchronous registry-driven invalidation without waiting for the
/// asynchronous lifecycle reducer. Exact authority is revalidated first; an
/// unrelated source therefore stops at `clear_owned == false`. If the local
/// queue must still be cleared, typed retirement precedes the first output
/// call and is idempotent when revalidation already retired the occurrence.
fn invalidate_owned_playback_after_registry_change(
    revalidate_active_authority: impl FnOnce(),
    clear_owned: impl FnOnce() -> bool,
    retire_cleared_occurrence: impl FnOnce(),
    stop_output: impl FnOnce(),
    reset_ui: impl FnOnce(),
) -> bool {
    revalidate_active_authority();
    if !clear_owned() {
        return false;
    }

    retire_cleared_occurrence();
    stop_output();
    reset_ui();
    true
}

/// Terminal event handling must revoke the session proof before coordinator
/// retirement, then stop output before releasing source authority. Keeping
/// the sequence behind one helper prevents EOS and error branches from
/// drifting apart as active Last.fm ownership is introduced.
fn retire_terminal_playback_in_order(
    clear_session: impl FnOnce(),
    retire_coordinator: impl FnOnce(),
    stop_output: impl FnOnce(),
    retire_source: impl FnOnce(),
) {
    clear_session();
    retire_coordinator();
    stop_output();
    retire_source();
}

/// A receiver-facing external lease cannot be retried after its registry
/// owner is retired. Local/protected failures keep their queue item and exact
/// retry path, so only the external branch receives terminal retirement.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum PlaybackErrorDisposition {
    Retry,
    RetireExternal {
        source_id: crate::architecture::SourceId,
        retirement: crate::lastfm::playback_coordinator::LastFmPlaybackRetirement,
    },
}

fn playback_error_disposition(
    external_source: Option<crate::architecture::SourceId>,
) -> PlaybackErrorDisposition {
    match external_source {
        Some(source_id) => PlaybackErrorDisposition::RetireExternal {
            source_id,
            retirement: crate::lastfm::playback_coordinator::LastFmPlaybackRetirement::Terminal,
        },
        None => PlaybackErrorDisposition::Retry,
    }
}

fn configured_server_url(variable: &'static str) -> Option<String> {
    let raw = std::env::var(variable).ok()?;
    match crate::http_security::parse_base_url(&raw) {
        Ok(url) => Some(url.to_string()),
        Err(error) => {
            // The rejected value may itself contain a password/token. Log only
            // the fixed validation category and the non-secret variable name.
            warn!(variable, error, "Ignoring invalid configured server URL");
            None
        }
    }
}

fn remote_source_id(backend_type: &str, server_url: &str) -> crate::architecture::SourceId {
    let parsed = crate::http_security::parse_base_url(server_url)
        .expect("configured and discovered remote URLs are prevalidated");
    crate::architecture::SourceId::remote(backend_type, &parsed)
        .expect("supported remote backend produces a stable source ID")
}

#[derive(Clone, Copy)]
struct EnvironmentConnectionAttempt {
    source_id: crate::architecture::SourceId,
}

/// Add an environment-configured row or reuse the saved/discovered owner of
/// the same canonical `(backend, endpoint)` pair.
///
/// Saved rows are loaded first, so their persisted identity wins over the
/// deterministic environment identity. The returned ID must be used by the
/// connection attempt; recomputing it from the URL would split one logical
/// source across two registry owners.
fn upsert_environment_source(
    sources: &mut Vec<SourceObject>,
    name: &str,
    backend_type: &str,
    server_url: &str,
) -> EnvironmentConnectionAttempt {
    if let Some(source) = sources.iter().find(|source| {
        super::server_dialogs::same_remote_endpoint(
            &source.backend_type(),
            &source.server_url(),
            backend_type,
            server_url,
        )
    }) {
        let source_id = source
            .source_id()
            .expect("validated remote source has a stable identity");
        source.set_connecting(true);
        return EnvironmentConnectionAttempt { source_id };
    }

    ensure_category_header_vec(sources, backend_type);
    let source = SourceObject::discovered(name, backend_type, server_url);
    let source_id = source
        .source_id()
        .unwrap_or_else(|| remote_source_id(backend_type, server_url));
    source.set_connecting(true);
    sources.push(source);
    EnvironmentConnectionAttempt { source_id }
}

fn set_remote_connecting_generation(
    store: &gtk::gio::ListStore,
    selection: &gtk::SingleSelection,
    source_id: crate::architecture::SourceId,
    generation: u64,
) {
    for index in 0..store.n_items() {
        let Some(source) = store.item(index).and_downcast::<SourceObject>() else {
            continue;
        };
        if source.source_id() != Some(source_id) {
            continue;
        }
        source.set_connecting_generation(generation);
        rebind_sidebar_source(store, selection, index, &source, true);
        return;
    }
}

#[derive(Clone)]
struct SourceReducerContext {
    rt_handle: tokio::runtime::Handle,
    source_registry: crate::source_registry::SourceRegistry,
    sidebar_store: gtk::gio::ListStore,
    sidebar_selection: gtk::SingleSelection,
    source_tracks: Rc<RefCell<HashMap<String, Vec<TrackObject>>>>,
    active_source_key: Rc<RefCell<String>>,
    source_navigation: Rc<RefCell<SourceNavigation>>,
    near_me_consent_request: Rc<RefCell<Option<SourceRequest>>>,
    pending_connection: Rc<RefCell<Option<PendingConnection>>>,
    track_store: gtk::gio::ListStore,
    master_tracks: Rc<RefCell<Vec<TrackObject>>>,
    browser_widget: gtk::Box,
    browser_state: browser::BrowserState,
    status_label: gtk::Label,
    toast_overlay: adw::ToastOverlay,
    column_view: gtk::ColumnView,
    app_config: Rc<RefCell<preferences::AppConfig>>,
    server_credentials: super::remembered_credentials::ServerCredentialsUi,
    invalidate_source_playback: SourcePlaybackInvalidator,
    invalidate_playlist_playback: PlaylistPlaybackInvalidator,
}

#[derive(Default)]
struct SourceReducerState {
    published_catalogues: HashMap<crate::architecture::SourceId, (u64, u64)>,
    published_views: HashMap<
        (
            crate::architecture::SourceId,
            crate::architecture::ViewOrigin,
        ),
        (u64, u64),
    >,
    radio_session_epoch: Option<u64>,
    seen_failures:
        HashMap<crate::architecture::SourceId, (u64, crate::source_lifecycle::FailureCategory)>,
    seen_refresh_failures: HashMap<
        (
            crate::architecture::SourceId,
            crate::architecture::ViewOrigin,
        ),
        (u64, crate::source_lifecycle::FailureCategory),
    >,
}

struct SourceBaselinePlan {
    present_sources: HashSet<crate::architecture::SourceId>,
    hidden_sources: HashSet<crate::architecture::SourceId>,
    clear_projections: Vec<crate::architecture::SourceId>,
    clear_radio_projection: bool,
    radio_session_epoch: Option<u64>,
}

impl SourceBaselinePlan {
    fn new(
        reducer: &SourceReducerState,
        baseline: &crate::source_lifecycle::LifecycleBaseline<crate::source_registry::AcceptedView>,
        active_source_key: &str,
        radio_prerequisite_pending: bool,
        ui_owned_sources: &HashSet<crate::architecture::SourceId>,
    ) -> Self {
        let mut present_sources = HashSet::new();
        let mut catalogue_sources = HashSet::new();
        let mut hidden_sources = HashSet::new();
        for (source_id, snapshot) in &baseline.sources {
            if snapshot.visibility == crate::source_lifecycle::SourceVisibility::Hidden {
                hidden_sources.insert(*source_id);
            } else {
                present_sources.insert(*source_id);
                if *source_id != crate::architecture::SourceId::radio_browser()
                    && snapshot.catalogue.is_some()
                {
                    catalogue_sources.insert(*source_id);
                }
            }
        }

        let radio_id = crate::architecture::SourceId::radio_browser();
        // Hidden external-file registrations never publish an ordinary GTK
        // projection. A formerly visible source can still own a sidebar,
        // navigation, or pending-connection projection before its first
        // catalogue; clear only those explicit UI owners plus catalogues the
        // reducer actually published. Terminal external retirement belongs to
        // playback hooks, not observer visibility.
        let mut clear_projections: HashSet<_> = hidden_sources
            .intersection(ui_owned_sources)
            .copied()
            .collect();
        clear_projections.extend(
            reducer
                .published_catalogues
                .keys()
                .filter(|source_id| !catalogue_sources.contains(source_id))
                .copied(),
        );

        let mut clear_projections: Vec<_> = clear_projections.into_iter().collect();
        clear_projections.sort_by_key(ToString::to_string);
        let radio_snapshot = baseline
            .sources
            .iter()
            .find(|(source_id, _)| *source_id == radio_id)
            .map(|(_, snapshot)| snapshot);
        let radio_session_epoch = radio_snapshot
            .filter(|snapshot| {
                snapshot.visibility != crate::source_lifecycle::SourceVisibility::Hidden
            })
            .and_then(|snapshot| snapshot.session_epoch);
        let radio_connect_pending = radio_snapshot.is_some_and(|snapshot| {
            snapshot.visibility != crate::source_lifecycle::SourceVisibility::Hidden
                && snapshot.pending_connect.is_some()
        });
        let radio_was_projected = reducer
            .published_views
            .keys()
            .any(|(source_id, _)| *source_id == radio_id);
        let radio_is_selected = super::radio::is_radio_backend(active_source_key);
        let radio_epoch_replaced = reducer
            .radio_session_epoch
            .zip(radio_session_epoch)
            .is_some_and(|(previous, current)| previous != current);
        let radio_source_lost = radio_session_epoch.is_none()
            && !radio_connect_pending
            && !radio_prerequisite_pending
            && (reducer.radio_session_epoch.is_some() || radio_was_projected || radio_is_selected);

        Self {
            present_sources,
            hidden_sources,
            clear_projections,
            clear_radio_projection: radio_epoch_replaced || radio_source_lost,
            radio_session_epoch,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RemotePublicationSelection {
    Inactive,
    AlreadyActivated,
    Select(u32),
    Reactivate(u32),
}

impl RemotePublicationSelection {
    fn activates(self) -> bool {
        self != Self::Inactive
    }

    fn apply(self, mut select: impl FnMut(u32)) {
        match self {
            Self::Inactive | Self::AlreadyActivated => {}
            Self::Select(index) => select(index),
            Self::Reactivate(index) => {
                select(gtk::INVALID_LIST_POSITION);
                select(index);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AcceptedRemotePublication {
    index: u32,
    rebound: bool,
}

impl SourceReducerContext {
    fn from_window(
        state: &WindowState,
        invalidate_source_playback: SourcePlaybackInvalidator,
        invalidate_playlist_playback: PlaylistPlaybackInvalidator,
    ) -> Self {
        Self {
            rt_handle: state.rt_handle.clone(),
            source_registry: state.source_registry.clone(),
            sidebar_store: state.sidebar_store.clone(),
            sidebar_selection: state.sidebar_selection.clone(),
            source_tracks: state.source_tracks.clone(),
            active_source_key: state.active_source_key.clone(),
            source_navigation: state.source_navigation.clone(),
            near_me_consent_request: state.near_me_consent_request.clone(),
            pending_connection: state.pending_connection.clone(),
            track_store: state.track_store.clone(),
            master_tracks: state.master_tracks.clone(),
            browser_widget: state.browser_widget.clone(),
            browser_state: state.browser_state.clone(),
            status_label: state.status_label.clone(),
            toast_overlay: state.toast_overlay.clone(),
            column_view: state.column_view.clone(),
            app_config: state.app_config.clone(),
            server_credentials: state.server_credentials.clone(),
            invalidate_source_playback,
            invalidate_playlist_playback,
        }
    }
}

/// Remove a confirmed manually added server and release its Saved claim.
///
/// Persisted absence is the authority for releasing Saved, so a failed write
/// leaves both the row and the claim untouched. The lifecycle baseline
/// reducer then owns Saved demotion, final projection clearing, row removal,
/// and active-source fallback.
///
/// Remembered credentials are deleted once the removal committed, after a
/// remembered Jellyfin session is signed out.
fn remove_manual_server(
    source_registry: &crate::source_registry::SourceRegistry,
    remote_provenance: &crate::source_registry::ProvenanceClaims,
    server_credentials: &super::remembered_credentials::ServerCredentialsUi,
    toast_overlay: &adw::ToastOverlay,
    source_id: crate::architecture::SourceId,
    server_name: String,
) {
    if !remove_saved_server(source_id) {
        tracing::warn!(%source_id, "Could not persist saved server removal");
        return;
    }
    if !remote_provenance.release(
        source_registry,
        source_id,
        crate::source_lifecycle::SourceProvenance::Saved,
        "saved-config",
    ) {
        tracing::warn!(%source_id, "Saved source claim was unavailable after removal");
    }
    // Queued after every save already admitted; with the claim released, no
    // later save of this server is admitted.
    super::remembered_credentials::forget(
        server_credentials,
        source_id,
        server_name,
        super::remembered_credentials::ForgetReason::ServerRemoved,
        toast_overlay.clone(),
    );
}

fn sidebar_source_by_id(
    store: &gtk::gio::ListStore,
    source_id: crate::architecture::SourceId,
) -> Option<(u32, SourceObject)> {
    (0..store.n_items()).find_map(|index| {
        store
            .item(index)
            .and_downcast::<SourceObject>()
            .filter(|source| source.source_id() == Some(source_id))
            .map(|source| (index, source))
    })
}

fn rebind_remote_source(
    context: &SourceReducerContext,
    index: u32,
    source: &SourceObject,
    keep_selected: bool,
) {
    let was_selected = context.sidebar_selection.selected() == index;
    rebind_sidebar_source(
        &context.sidebar_store,
        &context.sidebar_selection,
        index,
        source,
        keep_selected,
    );
    if was_selected && !keep_selected {
        restore_visible_sidebar_selection(context);
    }
}

/// Refresh plain GTK-side source fields without letting remove/insert
/// transiently select an adjacent row and re-enter source navigation.
pub(super) fn rebind_sidebar_source(
    store: &gtk::gio::ListStore,
    selection: &gtk::SingleSelection,
    index: u32,
    source: &SourceObject,
    keep_selected: bool,
) {
    let was_selected = selection.selected() == index;
    if was_selected {
        // Prevent GtkSingleSelection from transiently selecting the adjacent
        // row while remove/insert refreshes plain GTK-side state.
        selection.set_selected(gtk::INVALID_LIST_POSITION);
    }
    store.remove(index);
    store.insert(index, source);
    if was_selected && keep_selected {
        selection.set_selected(index);
    }
}

fn source_matches_navigation_key(source: &SourceObject, key: &str) -> bool {
    if source.is_playlist() {
        return format!(
            "{}{}",
            super::playback::PLAYLIST_SOURCE_PREFIX,
            source.playlist_id()
        ) == key;
    }
    if source.source_id().is_some_and(|id| id.to_string() == key) || source.source_key() == key {
        return true;
    }
    let backend = source.backend_type();
    (backend == "local" && key == "local") || (backend.starts_with("radio-") && backend == key)
}

/// Restore a selection by stable navigation identity rather than a list
/// position that category insertion/removal may have shifted asynchronously.
pub(super) fn select_sidebar_source_key(
    store: &gtk::gio::ListStore,
    selection: &gtk::SingleSelection,
    key: &str,
) -> bool {
    let Some(index) = (0..store.n_items()).find(|index| {
        store
            .item(*index)
            .and_downcast_ref::<SourceObject>()
            .is_some_and(|source| source_matches_navigation_key(source, key))
    }) else {
        return false;
    };
    if selection.selected() != index {
        selection.set_selected(index);
    }
    true
}

fn restore_visible_sidebar_selection(context: &SourceReducerContext) {
    let key = context.active_source_key.borrow().clone();
    if !select_sidebar_source_key(&context.sidebar_store, &context.sidebar_selection, &key) {
        select_sidebar_source_key(&context.sidebar_store, &context.sidebar_selection, "local");
    }
}

fn remote_backend_label(source: Option<&SourceObject>) -> std::borrow::Cow<'static, str> {
    match source.map(SourceObject::backend_type).as_deref() {
        Some("subsonic") => "Subsonic".into(),
        Some("jellyfin") => "Jellyfin".into(),
        Some("plex") => "Plex".into(),
        Some("daap") => "DAAP".into(),
        Some("usb-device") => rust_i18n::t!("errors.remote.removable_backend"),
        _ => rust_i18n::t!("errors.remote.generic_backend"),
    }
}

fn remote_failure_category(
    category: crate::source_lifecycle::FailureCategory,
) -> super::source_connect::RemoteFailureCategory {
    super::source_connect::lifecycle_failure_category(category)
}

fn apply_local_navigation_fallback(
    navigation: &mut SourceNavigation,
    active_source_key: &mut String,
    retired_key: &str,
) -> bool {
    if active_source_key != retired_key {
        return false;
    }
    navigation.select("local");
    *active_source_key = "local".to_string();
    true
}

fn display_local_fallback(context: &SourceReducerContext, retired_key: &str) {
    // Drop both RefCell guards before changing GtkSingleSelection: its signal
    // handlers run synchronously and may update these same navigation cells.
    let changed = {
        let mut navigation = context.source_navigation.borrow_mut();
        let mut active_source_key = context.active_source_key.borrow_mut();
        apply_local_navigation_fallback(&mut navigation, &mut active_source_key, retired_key)
    };
    if !changed {
        return;
    }
    select_sidebar_source_key(&context.sidebar_store, &context.sidebar_selection, "local");
    if super::radio::is_radio_backend(retired_key) {
        super::radio::apply_radio_columns(&context.column_view, false);
        let config = context.app_config.borrow();
        preferences::apply_column_visibility(&context.column_view, &config.visible_columns);
        preferences::update_browser_visibility(&context.browser_widget, &config.browser_views);
    }
    let local_tracks = context
        .source_tracks
        .borrow()
        .get("local")
        .cloned()
        .unwrap_or_default();
    display_local_tracks(
        &local_tracks,
        &context.track_store,
        &context.master_tracks,
        &context.browser_widget,
        &context.browser_state,
        &context.status_label,
        &context.column_view,
        &context.app_config,
    );
}

fn clear_remote_projection(
    context: &SourceReducerContext,
    source_id: crate::architecture::SourceId,
) {
    let source_key = source_id.to_string();
    (context.invalidate_source_playback)(&source_key);
    context
        .source_navigation
        .borrow_mut()
        .invalidate_key(&source_key);
    context.source_tracks.borrow_mut().remove(&source_key);
    display_local_fallback(context, &source_key);
}

/// Revoke every built-in radio projection together because all lanes
/// share one source epoch and one playback authority.
fn clear_radio_projections(context: &SourceReducerContext) {
    let source_id = crate::architecture::SourceId::radio_browser();
    (context.invalidate_source_playback)(&source_id.to_string());

    let active_radio_key = {
        let active = context.active_source_key.borrow();
        super::radio::is_radio_backend(&active).then(|| active.clone())
    };
    for key in super::radio::RADIO_SOURCE_KEYS {
        context.source_navigation.borrow_mut().invalidate_key(key);
        context.source_tracks.borrow_mut().remove(key);
    }

    // Include the selected exact view even before its first accepted refresh.
    // Otherwise source-construction failure/loss would leave a blank radio
    // projection selected indefinitely merely because no cache existed yet.
    if let Some(active_radio_key) = active_radio_key {
        display_local_fallback(context, &active_radio_key);
    }
}

fn clear_remote_pending_intent(
    context: &SourceReducerContext,
    source_id: crate::architecture::SourceId,
) {
    let source_key = source_id.to_string();
    let pending = {
        let mut slot = context.pending_connection.borrow_mut();
        if slot
            .as_ref()
            .is_some_and(|pending| pending.source_key() == source_key)
        {
            slot.take()
        } else {
            None
        }
    };
    if pending.as_ref().is_some_and(|pending| {
        context
            .source_navigation
            .borrow()
            .is_current(pending.request())
    }) {
        // A remote intent can be current while the previous projection stays
        // visible during authentication. Return navigation ownership to that
        // visible projection without manufacturing a stale remote request.
        context
            .source_navigation
            .borrow_mut()
            .select(context.active_source_key.borrow().clone());
    }
}

fn reconcile_cancelled_remote_intent(
    context: &SourceReducerContext,
    source_id: crate::architecture::SourceId,
    generation: u64,
) {
    let pending_was_current = context
        .pending_connection
        .borrow()
        .as_ref()
        .filter(|pending| pending.matches_lifecycle(source_id, generation))
        .is_some_and(|pending| {
            context
                .source_navigation
                .borrow()
                .is_current(pending.request())
        });
    if !context
        .pending_connection
        .borrow()
        .as_ref()
        .is_some_and(|pending| pending.matches_lifecycle(source_id, generation))
    {
        return;
    }
    *context.pending_connection.borrow_mut() = None;

    if let Some((index, source)) = sidebar_source_by_id(&context.sidebar_store, source_id) {
        if source.clear_connecting_generation(generation) {
            rebind_remote_source(context, index, &source, source.connected());
        }
    }
    if pending_was_current {
        restore_visible_sidebar_selection(context);
    }
    tracing::debug!(%source_id, generation, "Remote connection intent was cancelled");
}

fn reconcile_remote_failure(
    context: &SourceReducerContext,
    source_id: crate::architecture::SourceId,
    generation: u64,
    category: crate::source_lifecycle::FailureCategory,
    show_status: bool,
) {
    let row = sidebar_source_by_id(&context.sidebar_store, source_id);
    let pending = context
        .pending_connection
        .borrow()
        .as_ref()
        .filter(|pending| pending.matches_lifecycle(source_id, generation))
        .cloned();
    let pending_was_current = pending.as_ref().is_some_and(|pending| {
        context
            .source_navigation
            .borrow()
            .is_current(pending.request())
    });
    let passwordless_reprompt = pending.as_ref().is_some_and(|pending| {
        pending.intent_kind_for(source_id, generation)
            == Some(ConnectionIntentKind::PasswordlessDaap)
            && category == crate::source_lifecycle::FailureCategory::AuthenticationRejected
    });
    // The server rejected credentials remembered in the keyring: they are
    // stale. Delete them and let the sign-in dialog own the retry.
    let remembered_reprompt = pending.as_ref().is_some_and(|pending| {
        super::remembered_credentials::rejects_remembered_credentials(
            pending.intent_kind_for(source_id, generation),
            category,
        )
    });

    if pending.is_some() {
        *context.pending_connection.borrow_mut() = None;
    }

    if let Some((index, source)) = row.as_ref() {
        if remembered_reprompt {
            glib::MainContext::ref_thread_default().spawn_local(
                super::remembered_credentials::retire_rejected(
                    &context.server_credentials,
                    source,
                    source_id,
                ),
            );
        }
        if source.clear_connecting_generation(generation) {
            if passwordless_reprompt {
                source.set_requires_password(true);
            }
            rebind_remote_source(context, *index, source, source.connected());
        }
    }

    if pending_was_current {
        if passwordless_reprompt || remembered_reprompt {
            if let Some((index, _)) = sidebar_source_by_id(&context.sidebar_store, source_id) {
                // The exact passwordless or remembered intent was rejected.
                // Re-fire selection only after the row says so, so the normal
                // credential dialog owns the retry.
                context.sidebar_selection.set_selected(index);
            }
        } else {
            restore_visible_sidebar_selection(context);
        }
    }

    let ui_category = remote_failure_category(category);
    let backend = if source_id == crate::architecture::SourceId::radio_browser() {
        "Radio-Browser".into()
    } else {
        remote_backend_label(row.as_ref().map(|(_, source)| source))
    };
    tracing::error!(
        %source_id,
        generation,
        category = ui_category.as_str(),
        "Source connection failed"
    );
    if show_status {
        context
            .status_label
            .set_text(&ui_category.user_message(&backend));
    }
}

/// The notice for a server whose library loaded incompletely when it
/// connected. A complete load shows none.
fn incomplete_catalogue_notice(
    locale: &str,
    incomplete: bool,
    server_name: &str,
) -> Option<String> {
    incomplete.then(|| {
        rust_i18n::t!(
            "errors.remote.catalogue_incomplete",
            locale = locale,
            server = server_name
        )
        .into_owned()
    })
}

fn reconcile_radio_refresh_failure(
    context: &SourceReducerContext,
    view: &crate::architecture::ViewOrigin,
    generation: u64,
    category: crate::source_lifecycle::FailureCategory,
) {
    let Some(source_key) = super::radio::radio_source_key(view) else {
        return;
    };
    tracing::error!(
        source = %crate::architecture::SourceId::radio_browser(),
        ?view,
        generation,
        category = ?category,
        "Radio-Browser view refresh failed"
    );
    if *context.active_source_key.borrow() == source_key
        && context.source_navigation.borrow().is_key(source_key)
    {
        // A failed refresh is not an accepted empty feed. Preserve any last
        // accepted rows in the cache/tracklist and expose a retryable error.
        let category = remote_failure_category(category);
        context
            .status_label
            .set_text(&category.user_message("Radio-Browser"));
    }
}

fn selected_radio_projection_owns_status(
    active_source_key: &str,
    navigation: &SourceNavigation,
) -> bool {
    super::radio::is_radio_backend(active_source_key) && navigation.is_key(active_source_key)
}

fn source_connect_failure_owns_status(
    source_id: crate::architecture::SourceId,
    removable: bool,
    active_source_key: &str,
    navigation: &SourceNavigation,
    radio_failure_was_selected: bool,
) -> bool {
    if removable {
        let source_key = source_id.to_string();
        return active_source_key == source_key && navigation.is_key(&source_key);
    }

    source_id != crate::architecture::SourceId::radio_browser() || radio_failure_was_selected
}

fn current_near_me_prerequisite(
    active_source_key: &str,
    navigation: &SourceNavigation,
    pending: Option<&SourceRequest>,
) -> bool {
    active_source_key == super::radio::NEARME_SOURCE_KEY
        && pending.is_some_and(|request| navigation.is_current(request))
}

fn publish_radio_view(
    context: &SourceReducerContext,
    view: &crate::architecture::ViewOrigin,
    accepted: &crate::source_lifecycle::AcceptedSnapshot<crate::source_registry::AcceptedView>,
) {
    let Some(source_key) = super::radio::radio_source_key(view) else {
        return;
    };
    let objects: Vec<TrackObject> = accepted
        .value
        .tracks()
        .iter()
        .map(|track| {
            arch_remote_track_to_object(
                track,
                crate::architecture::SourceId::radio_browser(),
                accepted.session_epoch,
                accepted.generation,
            )
        })
        .collect();
    context
        .source_tracks
        .borrow_mut()
        .insert(source_key.to_string(), objects.clone());

    if *context.active_source_key.borrow() == source_key
        && context.source_navigation.borrow().is_key(source_key)
    {
        // This deliberately publishes an accepted empty feed as an empty
        // tracklist. Refresh failures take the separate stale-preserving path.
        display_tracks(
            &objects,
            &context.track_store,
            &context.master_tracks,
            &context.browser_widget,
            &context.browser_state,
            &context.status_label,
            &context.column_view,
        );
        if objects.is_empty() && source_key == super::radio::MY_STATIONS_SOURCE_KEY {
            context
                .status_label
                .set_text(&rust_i18n::t!("radio_stations.empty"));
        }
    }
}

fn reconcile_source_baseline(
    context: &SourceReducerContext,
    reducer: &mut SourceReducerState,
    baseline: crate::source_lifecycle::LifecycleBaseline<crate::source_registry::AcceptedView>,
) {
    let mut ui_owned_sources = HashSet::new();
    for index in 0..context.sidebar_store.n_items() {
        if let Some(source_id) = context
            .sidebar_store
            .item(index)
            .and_downcast::<SourceObject>()
            .and_then(|source| source.source_id())
        {
            ui_owned_sources.insert(source_id);
        }
    }
    if let Some(source_id) = context
        .pending_connection
        .borrow()
        .as_ref()
        .and_then(|pending| pending.source_key().parse().ok())
    {
        ui_owned_sources.insert(source_id);
    }
    if let Ok(source_id) = context.active_source_key.borrow().parse() {
        ui_owned_sources.insert(source_id);
    }

    let radio_failure_was_selected = {
        let active = context.active_source_key.borrow();
        selected_radio_projection_owns_status(&active, &context.source_navigation.borrow())
    };
    let radio_prerequisite_pending = {
        let active = context.active_source_key.borrow().clone();
        let pending = context.near_me_consent_request.borrow().clone();
        current_near_me_prerequisite(
            &active,
            &context.source_navigation.borrow(),
            pending.as_ref(),
        )
    };
    let SourceBaselinePlan {
        present_sources,
        hidden_sources,
        clear_projections,
        clear_radio_projection,
        radio_session_epoch,
    } = SourceBaselinePlan::new(
        reducer,
        &baseline,
        &context.active_source_key.borrow(),
        radio_prerequisite_pending,
        &ui_owned_sources,
    );
    let mut playlist_authority_changed = !clear_projections.is_empty();

    // Projection loss is authoritative before any plain row-state rebind.
    // In particular, a selected retained passwordless DAAP row must already
    // have fallen back to Local before connected=false causes remove/insert;
    // otherwise stable-key restoration can reselect it and start a new login.
    for source_id in clear_projections {
        reducer.published_catalogues.remove(&source_id);
        if hidden_sources.contains(&source_id) {
            reducer.seen_failures.remove(&source_id);
            clear_remote_pending_intent(context, source_id);
        }
        clear_remote_projection(context, source_id);
    }
    if clear_radio_projection {
        clear_radio_projections(context);
        reducer.published_views.retain(|(source_id, _), _| {
            *source_id != crate::architecture::SourceId::radio_browser()
        });
        reducer.seen_refresh_failures.retain(|(source_id, _), _| {
            *source_id != crate::architecture::SourceId::radio_browser()
        });
    }
    reducer.radio_session_epoch = radio_session_epoch;

    for (source_id, snapshot) in baseline.sources {
        if hidden_sources.contains(&source_id) {
            continue;
        }

        let connect_failure = snapshot.failure.filter(|failure| {
            failure.failure.operation() == crate::source_lifecycle::FailureOperation::Connect
        });
        if let Some(failure) = connect_failure {
            let identity = (failure.correlation.generation, failure.failure.category());
            if reducer.seen_failures.get(&source_id) != Some(&identity) {
                let removable = snapshot
                    .provenance
                    .contains(crate::source_lifecycle::SourceProvenance::Removable);
                let show_status = source_connect_failure_owns_status(
                    source_id,
                    removable,
                    &context.active_source_key.borrow(),
                    &context.source_navigation.borrow(),
                    radio_failure_was_selected,
                );
                reconcile_remote_failure(
                    context,
                    source_id,
                    failure.correlation.generation,
                    failure.failure.category(),
                    show_status,
                );
                reducer.seen_failures.insert(source_id, identity);
            }
        } else {
            reducer.seen_failures.remove(&source_id);
        }

        let pending_generation = {
            context
                .pending_connection
                .borrow()
                .as_ref()
                .and_then(|pending| pending.lifecycle_generation_for(source_id))
        };
        if let Some(generation) = pending_generation {
            let generation_still_owned = snapshot.pending_connect == Some(generation)
                || snapshot
                    .catalogue
                    .as_ref()
                    .is_some_and(|catalogue| catalogue.generation == generation)
                || connect_failure
                    .is_some_and(|failure| failure.correlation.generation == generation);
            if !generation_still_owned {
                reconcile_cancelled_remote_intent(context, source_id, generation);
            }
        }

        if let Some((index, source)) = sidebar_source_by_id(&context.sidebar_store, source_id) {
            let connected = snapshot.session_epoch.is_some();
            let manually_added = snapshot
                .provenance
                .contains(crate::source_lifecycle::SourceProvenance::Saved);
            let connected_changed = source.connected() != connected;
            if connected_changed {
                source.set_connected(connected);
            }
            let manually_added_changed = source.manually_added() != manually_added;
            if manually_added_changed {
                source.set_manually_added(manually_added);
            }
            let connecting_changed = if let Some(generation) = snapshot.pending_connect {
                if source.connecting_generation() != Some(generation) {
                    source.set_connecting_generation(generation);
                    true
                } else {
                    false
                }
            } else if let Some(generation) = source.connecting_generation() {
                source.clear_connecting_generation(generation);
                true
            } else {
                false
            };
            let changed = connected_changed || manually_added_changed || connecting_changed;
            if changed {
                let ui_pending = context
                    .pending_connection
                    .borrow()
                    .as_ref()
                    .is_some_and(|pending| pending.source_key() == source_id.to_string());
                rebind_remote_source(
                    context,
                    index,
                    &source,
                    connected || snapshot.pending_connect.is_some() || ui_pending,
                );
            }
        }

        if let Some(catalogue) = (source_id != crate::architecture::SourceId::radio_browser())
            .then_some(snapshot.catalogue)
            .flatten()
        {
            let identity = (catalogue.generation, catalogue.session_epoch);
            if reducer.published_catalogues.get(&source_id) != Some(&identity) {
                playlist_authority_changed = true;
                if reducer.published_catalogues.contains_key(&source_id) {
                    (context.invalidate_playlist_playback)(source_id);
                }
                if reducer
                    .published_catalogues
                    .get(&source_id)
                    .is_some_and(|(_, previous_epoch)| *previous_epoch != catalogue.session_epoch)
                {
                    let source_key = source_id.to_string();
                    (context.invalidate_source_playback)(&source_key);
                    context.source_tracks.borrow_mut().remove(&source_key);
                }
                let objects: Vec<TrackObject> = catalogue
                    .value
                    .tracks()
                    .iter()
                    .map(|track| {
                        arch_remote_track_to_object(
                            track,
                            source_id,
                            catalogue.session_epoch,
                            catalogue.generation,
                        )
                    })
                    .collect();
                publish_remote_library(
                    source_id,
                    catalogue.generation,
                    objects,
                    &context.source_tracks,
                    &context.sidebar_store,
                    &context.pending_connection,
                    &context.sidebar_selection,
                    &context.active_source_key,
                    &context.source_navigation,
                    &context.track_store,
                    &context.master_tracks,
                    &context.browser_widget,
                    &context.browser_state,
                    &context.status_label,
                    &context.column_view,
                );
                reducer.published_catalogues.insert(source_id, identity);
                // A server publishes one catalogue per connection, so this
                // notice appears once for the connection that loaded it.
                if let Some(notice) = sidebar_source_by_id(&context.sidebar_store, source_id)
                    .and_then(|(_, source)| {
                        incomplete_catalogue_notice(
                            &rust_i18n::locale(),
                            catalogue.value.incomplete(),
                            &source.name(),
                        )
                    })
                {
                    context.toast_overlay.add_toast(
                        adw::Toast::builder()
                            .title(notice)
                            .use_markup(false)
                            .build(),
                    );
                }
            }
        }

        if source_id == crate::architecture::SourceId::radio_browser() {
            for (view, accepted) in &snapshot.views {
                if super::radio::radio_source_key(view).is_none() {
                    continue;
                }
                let key = (source_id, view.clone());
                let identity = (accepted.generation, accepted.session_epoch);
                if reducer.published_views.get(&key) == Some(&identity) {
                    continue;
                }
                publish_radio_view(context, view, accepted);
                reducer.published_views.insert(key, identity);
            }

            let mut live_failures = HashSet::new();
            for (lane, failure) in &snapshot.refresh_failures {
                let crate::source_lifecycle::RefreshLane::View(view) = lane else {
                    continue;
                };
                if super::radio::radio_source_key(view).is_none() {
                    continue;
                }
                let key = (source_id, view.clone());
                live_failures.insert(key.clone());
                let identity = (failure.correlation.generation, failure.failure.category());
                if reducer.seen_refresh_failures.get(&key) == Some(&identity) {
                    continue;
                }
                reconcile_radio_refresh_failure(
                    context,
                    view,
                    failure.correlation.generation,
                    failure.failure.category(),
                );
                reducer.seen_refresh_failures.insert(key, identity);
            }
            reducer
                .seen_refresh_failures
                .retain(|key, _| key.0 != source_id || live_failures.contains(key));
        }
    }
    reducer
        .seen_failures
        .retain(|source_id, _| present_sources.contains(source_id));

    // A missing baseline row is authoritative proof that all provenance and
    // retirement work for that source was pruned. Remove any stale remote UI
    // row; Found/Add/environment publishers claim before inserting a row, so a
    // legitimate new row cannot fall into this branch.
    let mut index = context.sidebar_store.n_items();
    while index > 0 {
        index -= 1;
        let Some(source) = context
            .sidebar_store
            .item(index)
            .and_downcast::<SourceObject>()
        else {
            continue;
        };
        let backend = source.backend_type();
        if !matches!(backend.as_str(), "subsonic" | "jellyfin" | "plex" | "daap") {
            continue;
        }
        let Some(source_id) = source.source_id() else {
            continue;
        };
        if present_sources.contains(&source_id) {
            continue;
        }
        clear_remote_pending_intent(context, source_id);
        let backend = source.backend_type();
        if context.sidebar_selection.selected() == index {
            select_sidebar_source_key(&context.sidebar_store, &context.sidebar_selection, "local");
        }
        context.sidebar_store.remove(index);
        clear_remote_projection(context, source_id);
        remove_empty_category_header(&context.sidebar_store, header_kind_for_backend(&backend));
    }

    if baseline.shutting_down {
        tracing::debug!(
            revision = baseline.revision,
            "Source lifecycle reducer observed shutdown gate"
        );
    }

    if playlist_authority_changed && !baseline.shutting_down {
        invalidate_playlist_projections(
            PlaylistChange::RemoteCatalogue,
            &context.rt_handle,
            &context.source_registry,
            &context.sidebar_store,
            &context.source_navigation,
            &context.source_tracks,
            &context.active_source_key,
            &context.track_store,
            &context.master_tracks,
            &context.browser_widget,
            &context.browser_state,
            &context.status_label,
            &context.column_view,
        );
    }
}

fn setup_source_lifecycle_reducer(
    state: &WindowState,
    mut invalidations: tokio::sync::watch::Receiver<u64>,
    invalidate_source_playback: SourcePlaybackInvalidator,
    invalidate_playlist_playback: PlaylistPlaybackInvalidator,
    server_playlist_recovery: super::server_playlist_recovery::ServerPlaylistRecoveryController,
    server_playlist_browser: super::server_playlists::ServerPlaylistBrowserController,
    lastfm_playback: crate::lastfm::playback_coordinator::LastFmPlaybackCoordinatorBinding,
) {
    let context = SourceReducerContext::from_window(
        state,
        invalidate_source_playback,
        invalidate_playlist_playback,
    );
    glib::MainContext::default().spawn_local(async move {
        let mut reducer = SourceReducerState::default();
        let baseline = context.source_registry.snapshot_all();
        let mut revision = baseline.revision;
        let shutting_down = baseline.shutting_down;
        revalidate_before_source_reconciliation(
            || {
                let _ = lastfm_playback.revalidate_active_authority();
            },
            || reconcile_source_baseline(&context, &mut reducer, baseline),
        );
        server_playlist_recovery.source_lifecycle_changed();
        server_playlist_browser.source_lifecycle_changed();
        if shutting_down {
            return;
        }

        loop {
            // Mark the newest watch value seen only after comparing it with
            // our atomic baseline. This closes the subscribe/baseline race:
            // an invalidation arriving between those operations is either in
            // the baseline or remains strictly newer here.
            let observed = *invalidations.borrow_and_update();
            if observed <= revision && invalidations.changed().await.is_err() {
                return;
            }

            let baseline = context.source_registry.snapshot_all();
            revision = baseline.revision;
            let shutting_down = baseline.shutting_down;
            revalidate_before_source_reconciliation(
                || {
                    let _ = lastfm_playback.revalidate_active_authority();
                },
                || reconcile_source_baseline(&context, &mut reducer, baseline),
            );
            // Reconcile the authoritative sidebar first. The browser derives
            // its source choices from that store, so an independent watch
            // listener could otherwise observe a newly accepted session
            // before its row exists and remain stale until another revision.
            server_playlist_recovery.source_lifecycle_changed();
            server_playlist_browser.source_lifecycle_changed();
            if shutting_down {
                return;
            }
        }
    });
}

/// Build and present the main Tributary window.
#[allow(clippy::redundant_pub_crate)]
pub(crate) fn build_window(
    app: &adw::Application,
    rt_handle: tokio::runtime::Handle,
    engine_tx: async_channel::Sender<LibraryEvent>,
    engine_rx: async_channel::Receiver<LibraryEvent>,
    mut lastfm_playback_owner: crate::lastfm::playback_coordinator::LastFmPlaybackCoordinatorOwner,
) {
    info!("Building main window (Phase 4 — audio + desktop integration)");

    // Parse external source identities once, before they can be logged,
    // published to GTK, or handed to a connection registry. Invalid values
    // may contain credentials, so `configured_server_url` never returns or
    // formats them in an error.
    let subsonic_env = match (
        configured_server_url("SUBSONIC_URL"),
        std::env::var("SUBSONIC_USER"),
        std::env::var("SUBSONIC_PASS"),
    ) {
        (Some(url), Ok(user), Ok(pass)) => Some((url, user, pass)),
        _ => None,
    };
    let jellyfin_env = match (
        configured_server_url("JELLYFIN_URL"),
        std::env::var("JELLYFIN_API_KEY"),
        std::env::var("JELLYFIN_USER_ID"),
    ) {
        (Some(url), Ok(api_key), Ok(user_id)) => Some((url, api_key, user_id)),
        _ => None,
    };
    let plex_env = match (
        configured_server_url("PLEX_URL"),
        std::env::var("PLEX_TOKEN"),
    ) {
        (Some(url), Ok(token)) => Some((url, token)),
        _ => None,
    };
    let daap_env =
        configured_server_url("DAAP_URL").map(|url| (url, std::env::var("DAAP_PASSWORD").ok()));

    let source_registry = crate::source_registry::SourceRegistry::new(rt_handle.clone());
    let lastfm_playback = lastfm_playback_owner
        .bind_window(source_registry.clone())
        .expect("the unique process playback coordinator binds one window epoch");
    // The durable Last.fm policy generation starts closed and is published
    // once the migrated database becomes available. One live handle is
    // cloned into queue capture, dispatch, the application owner, and the
    // settings surface, so every consumer and the runtime's supervision
    // observe the same generation and every write goes through it.
    let lastfm_policy = crate::lastfm::policy::LastFmLivePolicy::default();
    // Compose the process application owner before asynchronous database
    // initialization. It stays dormant until the persisted policy grants
    // consent and a stored account exists; ordinary builds without injected
    // credentials perform no Last.fm database, vault, or network work.
    let (lastfm_application, lastfm_application_shutdown) =
        match crate::lastfm::production::spawn_lastfm_application_owner(
            lastfm_playback.clone(),
            rt_handle.clone(),
            lastfm_policy.clone(),
        ) {
            Ok(owner) => owner,
            Err(error) => {
                tracing::error!(category = %error, "Last.fm application owner unavailable");
                let _ = lastfm_playback_owner.shutdown();
                let _ = source_registry.shutdown();
                app.quit();
                return;
            }
        };
    let lastfm_application_shutdown = Rc::new(RefCell::new(Some(lastfm_application_shutdown)));
    let lastfm_settings = crate::ui::lastfm_settings::LastFmSettingsContext::new(
        lastfm_application.clone(),
        lastfm_policy.clone(),
        rt_handle.clone(),
    );
    // The owner is deliberately non-cloneable. Keep the unique value alive
    // for the native window and mutate it only at the close barrier; all
    // ordinary playback callbacks receive the epoch-scoped binding instead.
    let lastfm_playback_owner = Rc::new(RefCell::new(lastfm_playback_owner));
    // Subscribe before the first provenance claim or constructor. The GTK
    // reducer takes an atomic baseline later, then discards queued revisions
    // already represented by that baseline.
    let source_invalidations = source_registry.subscribe_invalidations();
    let server_playlist_invalidations = source_registry.subscribe_invalidations();
    // The GTK thread creates the coordinator's control and persistent drain
    // surfaces before asynchronous database initialisation. Its owner is
    // Tokio-only and remains capability-free until the engine supplies the
    // database-backed runtime adapter.
    let (server_playlist_coordinator, server_playlist_coordinator_shutdown) = {
        let _runtime = rt_handle.enter();
        crate::server_playlist_coordinator::spawn_server_playlist_coordinator()
    };
    let server_playlist_coordinator_barrier = server_playlist_coordinator_shutdown.barrier();
    let remote_provenance = crate::source_registry::ProvenanceClaims::default();
    let (server_credentials, remember_requests) =
        super::remembered_credentials::ServerCredentialsUi::new(
            crate::server_credentials::ServerCredentials::native(&rt_handle),
        );

    // ── Load and apply persisted preferences ─────────────────────────
    let (loaded_config, config_set_aside) = preferences::load_config();
    let app_config: Rc<RefCell<preferences::AppConfig>> = Rc::new(RefCell::new(loaded_config));
    let config_saves = preferences::ConfigSaveQueue::new(app_config.clone());
    let mut set_aside_settings: Vec<super::persistence::SetAsideFile> =
        config_set_aside.into_iter().collect();

    // ── Load custom CSS ──────────────────────────────────────────────
    load_css();

    // ── Sidebar sources ────────────────────────────────────────────────
    let mut sources = super::sidebar::build_sources();

    // Load manually-added servers from servers.json.
    let saved_servers = load_saved_servers();
    for entry in &saved_servers {
        ensure_category_header_vec(&mut sources, &entry.server_type);
        let src =
            SourceObject::manual(&entry.name, &entry.server_type, &entry.url, entry.source_id);
        let claimed = remote_provenance.ensure(
            &source_registry,
            entry.source_id,
            crate::source_lifecycle::SourceProvenance::Saved,
            "saved-config",
        );
        debug_assert!(claimed, "new lifecycle registry accepts saved provenance");
        sources.push(src);
        info!(
            name = %entry.name,
            backend = %entry.server_type,
            "Loaded saved server from servers.json"
        );
    }

    // If env vars are set, add pre-configured remote server entries
    // under their respective category headers.
    let subsonic_env_attempt = subsonic_env.as_ref().map(|(url, _user, _pass)| {
        upsert_environment_source(&mut sources, "Subsonic (env)", "subsonic", url)
    });
    if let Some(attempt) = subsonic_env_attempt.as_ref() {
        let claimed = remote_provenance.ensure(
            &source_registry,
            attempt.source_id,
            crate::source_lifecycle::SourceProvenance::Environment,
            "environment:SUBSONIC_URL",
        );
        debug_assert!(
            claimed,
            "new lifecycle registry accepts environment provenance"
        );
        info!("Subsonic server configured via env vars");
    }

    let jellyfin_env_attempt = jellyfin_env.as_ref().map(|(url, _key, _uid)| {
        upsert_environment_source(&mut sources, "Jellyfin (env)", "jellyfin", url)
    });
    if let Some(attempt) = jellyfin_env_attempt.as_ref() {
        let claimed = remote_provenance.ensure(
            &source_registry,
            attempt.source_id,
            crate::source_lifecycle::SourceProvenance::Environment,
            "environment:JELLYFIN_URL",
        );
        debug_assert!(
            claimed,
            "new lifecycle registry accepts environment provenance"
        );
        info!("Jellyfin server configured via env vars");
    }

    let plex_env_attempt = plex_env
        .as_ref()
        .map(|(url, _token)| upsert_environment_source(&mut sources, "Plex (env)", "plex", url));
    if let Some(attempt) = plex_env_attempt.as_ref() {
        let claimed = remote_provenance.ensure(
            &source_registry,
            attempt.source_id,
            crate::source_lifecycle::SourceProvenance::Environment,
            "environment:PLEX_URL",
        );
        debug_assert!(
            claimed,
            "new lifecycle registry accepts environment provenance"
        );
        info!("Plex server configured via env vars");
    }

    let daap_env_attempt = daap_env
        .as_ref()
        .map(|(url, _password)| upsert_environment_source(&mut sources, "DAAP (env)", "daap", url));
    if let Some(attempt) = daap_env_attempt.as_ref() {
        let claimed = remote_provenance.ensure(
            &source_registry,
            attempt.source_id,
            crate::source_lifecycle::SourceProvenance::Environment,
            "environment:DAAP_URL",
        );
        debug_assert!(
            claimed,
            "new lifecycle registry accepts environment provenance"
        );
        info!("DAAP server configured via env vars");
    }

    // ── Header Bar with all interactive widgets ──────────────────────
    let hb = header_bar::build_header_bar();

    let scan_spinner = gtk::Spinner::builder()
        .spinning(true)
        .tooltip_text(rust_i18n::t!("app.scanning").as_ref())
        .build();
    hb.header.pack_end(&scan_spinner);

    // ── Load saved radio stations ("My Stations") ───────────────────
    // The registry publishes them when the My Stations view is opened.
    {
        let (stations, stations_set_aside) = super::radio_stations::load_saved_stations();
        set_aside_settings.extend(stations_set_aside);
        source_registry.set_custom_stations(stations);
    }

    // ── Load saved outputs into the output selector popover ──────────
    {
        let (saved_outputs, outputs_set_aside) = load_saved_outputs_reporting();
        set_aside_settings.extend(outputs_set_aside);
        for output in &saved_outputs {
            let icon = match output.output_type.as_str() {
                "mpd" => "network-server-symbolic",
                _ => "audio-speakers-symbolic",
            };
            let row = header_bar::build_output_row(&output.name, icon, false);
            hb.output_list.append(&row);
        }
        if !saved_outputs.is_empty() {
            info!(
                count = saved_outputs.len(),
                "Loaded saved outputs from outputs.json"
            );
        }
    }

    // ── Restore persisted playback modes ─────────────────────────────
    {
        let saved_repeat = load_repeat_mode();
        hb.repeat_mode.set(saved_repeat);
        header_bar::apply_repeat_mode(&hb.repeat_button, saved_repeat);

        hb.shuffle_button.set_active(load_shuffle());
    }

    // ── Sidebar ──────────────────────────────────────────────────────
    // Late-bound per-row drop target context: the sidebar factory consults
    // this on every row setup, and `setup_context_menu` populates it once
    // `WindowState` is wired. Rows realized before that point will not
    // retroactively gain a drop target, so the factory must read the slot
    // lazily (and `setup_playlist_transfer` must run before the first
    // row is mapped, which is guaranteed by the build order below).
    let playlist_row_drop: Rc<RefCell<Option<super::context_menu::PlaylistRowDropContext>>> =
        Rc::new(RefCell::new(None));
    // "Forget Saved Password" requests from a saved server's context menu.
    let (forget_password_tx, forget_password_rx) = async_channel::unbounded::<String>();
    let (
        sidebar_widget,
        sidebar_store,
        sidebar_selection,
        disconnect_rx,
        delete_rx,
        add_button,
        playlist_action_rx,
    ) = sidebar::build_sidebar(
        &sources,
        playlist_row_drop.clone(),
        server_credentials
            .supported()
            .then(|| forget_password_tx.clone()),
    );

    // Commands are queued synchronously on the GTK thread. Playback and
    // rating producers share one unbounded FIFO so admitted mutations cannot
    // silently wait behind detached tasks. A terminal marker below makes
    // normal shutdown wait for every earlier admitted command to finish.
    let (library_commands, library_command_rx) =
        super::library_commands::LibraryCommandAdmission::channel();
    // Cancelled synchronously by `close_and_flush` below so the engine's
    // initial scan stops admitting mutations instead of delaying the reserved
    // Flush drain. The token is `Send + Sync`, unlike the `Rc` admission gate,
    // so it can cross into the library runtime task.
    let engine_scan_cancellation = library_commands.scan_cancellation();
    let (playlist_sidebar_refresh, playlist_sidebar_refresh_rx) =
        crate::local::playlist_sidebar::playlist_sidebar_refresh_channel();
    let playlist_sidebar_replacing = Rc::new(Cell::new(false));
    // Subscribe/request before the engine owns its database so a fast GTK
    // construction cannot miss the initial authoritative publication.
    if matches!(
        playlist_sidebar_refresh.request(),
        crate::local::playlist_sidebar::PlaylistSidebarRefreshRequest::Closed
    ) {
        warn!("Playlist sidebar refresh lane closed during window construction");
    }

    // ── Tracklist (starts empty — populated by FullSync) ──────────────
    let empty_tracks: Vec<TrackObject> = Vec::new();
    let (
        tracklist_widget,
        track_store,
        status_label,
        column_view,
        sort_model,
        server_playlist_status_shell,
        column_widths,
    ) = tracklist::build_tracklist(&empty_tracks, library_commands.clone());

    // ── Shared playback state ────────────────────────────────────────
    let master_tracks: Rc<RefCell<Vec<TrackObject>>> = Rc::new(RefCell::new(Vec::new()));
    let playback_session = Rc::new(RefCell::new(PlaybackSession::default()));
    let seeking = Rc::new(Cell::new(false));
    let buffering_tracker = Rc::new(BufferingTracker::default());

    // Source discovery and deletion are wired before the audio output exists.
    // Keep indirection slots so those handlers can still retire playback
    // deterministically once the output/UI are installed later in this build.
    let active_output_slot: Rc<RefCell<Option<SharedAudioOutput>>> = Rc::new(RefCell::new(None));
    let playback_ui_reset_slot: Rc<RefCell<Option<PlaybackUiReset>>> = Rc::new(RefCell::new(None));
    let invalidate_source_playback: SourcePlaybackInvalidator = {
        let playback_session = playback_session.clone();
        let active_output_slot = active_output_slot.clone();
        let playback_ui_reset_slot = playback_ui_reset_slot.clone();
        let lastfm_playback = lastfm_playback.clone();
        Rc::new(move |source_key| {
            if invalidate_owned_playback_after_registry_change(
                || {
                    let _ = lastfm_playback.revalidate_active_authority();
                },
                || playback_session.borrow_mut().clear_if_source(source_key),
                || {
                    let _ = lastfm_playback.retire(
                        crate::lastfm::playback_coordinator::LastFmPlaybackRetirement::SourceRetirement,
                    );
                },
                || {
                    let active_output = active_output_slot.borrow().as_ref().cloned();
                    if let Some(active_output) = active_output {
                        active_output.borrow().stop();
                    }
                },
                || {
                    let clear_ui = playback_ui_reset_slot.borrow().as_ref().cloned();
                    if let Some(clear_ui) = clear_ui {
                        clear_ui();
                    }
                },
            ) {
                info!("Stopped playback owned by a retired source");
            }
        })
    };
    let invalidate_playlist_playback: PlaylistPlaybackInvalidator = {
        let playback_session = playback_session.clone();
        let active_output_slot = active_output_slot.clone();
        let playback_ui_reset_slot = playback_ui_reset_slot.clone();
        let lastfm_playback = lastfm_playback.clone();
        Rc::new(move |source_id| {
            if invalidate_owned_playback_after_registry_change(
                || {
                    let _ = lastfm_playback.revalidate_active_authority();
                },
                || {
                    playback_session
                        .borrow_mut()
                        .clear_if_playlist_authority(source_id)
                },
                || {
                    let _ = lastfm_playback.retire(
                        crate::lastfm::playback_coordinator::LastFmPlaybackRetirement::QueueAbandoned,
                    );
                },
                || {
                    let active_output = active_output_slot.borrow().as_ref().cloned();
                    if let Some(active_output) = active_output {
                        active_output.borrow().stop();
                    }
                },
                || {
                    let clear_ui = playback_ui_reset_slot.borrow().as_ref().cloned();
                    if let Some(clear_ui) = clear_ui {
                        clear_ui();
                    }
                },
            ) {
                info!(%source_id, "Stopped playlist playback after catalogue authority changed");
            }
        })
    };
    // Removing a saved radio station retires its identity like a server
    // removal retires a source: a queue that names it is stopped and cleared.
    let invalidate_station_playback: super::radio_stations::StationPlaybackInvalidator = {
        let playback_session = playback_session.clone();
        let active_output_slot = active_output_slot.clone();
        let playback_ui_reset_slot = playback_ui_reset_slot.clone();
        let lastfm_playback = lastfm_playback.clone();
        Rc::new(move |media_keys| {
            if invalidate_owned_playback_after_registry_change(
                || {
                    let _ = lastfm_playback.revalidate_active_authority();
                },
                || playback_session.borrow_mut().clear_if_media(media_keys),
                || {
                    let _ = lastfm_playback.retire(
                        crate::lastfm::playback_coordinator::LastFmPlaybackRetirement::SourceRetirement,
                    );
                },
                || {
                    let active_output = active_output_slot.borrow().as_ref().cloned();
                    if let Some(active_output) = active_output {
                        active_output.borrow().stop();
                    }
                },
                || {
                    let clear_ui = playback_ui_reset_slot.borrow().as_ref().cloned();
                    if let Some(clear_ui) = clear_ui {
                        clear_ui();
                    }
                },
            ) {
                info!("Stopped playback of a removed radio station");
            }
        })
    };

    // ── Connection guard ─────────────────────────────────────────────
    // Tracks which stable source identity is currently being connected, and
    // the sidebar position that was active before the connection attempt.
    // Used to (a) only auto-select on a remote sync if the source matches
    // the pending connection, and (b) revert the sidebar on failure.
    let pending_connection = Rc::new(RefCell::new(None));
    let pre_connect_selection: Rc<Cell<u32>> = Rc::new(Cell::new(1)); // default: local (index 1)

    // ── Per-source track storage ────────────────────────────────────
    // Key: "local" for the built-in local view, stable SourceId text for
    // remotes, and the explicit view/device keys documented by WindowState.
    let source_tracks: Rc<RefCell<HashMap<String, Vec<TrackObject>>>> =
        Rc::new(RefCell::new(HashMap::new()));
    let active_source_key: Rc<RefCell<String>> = Rc::new(RefCell::new("local".to_string()));
    let source_navigation = Rc::new(RefCell::new(SourceNavigation::new("local")));
    let playing_row = super::playing_row::PlayingRow::new(
        playback_session.clone(),
        &sort_model,
        active_source_key.clone(),
    );
    let near_me_consent_request: Rc<RefCell<Option<SourceRequest>>> = Rc::new(RefCell::new(None));

    // ── Browser (starts empty, updated by FullSync) ──────────────────
    let on_filter = browser_filter(
        track_store.clone(),
        status_label.clone(),
        master_tracks.clone(),
        app_config.clone(),
    );

    let initial_use_album_artist = app_config.borrow().group_by_album_artist;
    let initial_album_pane_artwork = app_config.borrow().album_pane_artwork;
    let initial_album_pane_artwork_size =
        preferences::AlbumArtSize::pixel_size(app_config.borrow().album_pane_artwork_size);
    let (browser_widget, browser_state) = browser::build_browser(
        &empty_tracks,
        initial_use_album_artist,
        initial_album_pane_artwork,
        initial_album_pane_artwork_size,
        on_filter,
    );
    // The album-art controller now needs the live source registry to
    // resolve credential-isolated remote artwork. Wire it in here so
    // the first bind (which may run as soon as the user scrolls the
    // album pane) sees the registry.
    browser::attach_source_registry(&browser_state, source_registry.clone());
    // The controller also needs the configured library roots to resolve
    // the built-in local library's retained artwork authority. Wire the
    // live config in here, next to the registry: the first bind (which
    // may run as soon as the user scrolls the album pane) then snapshots
    // the roots on the main thread.
    browser::attach_app_config(&browser_state, app_config.clone());
    // The built-in local library's retained artwork authority polls Tokio
    // time/blocking APIs, so the controller must run that arm on the
    // application runtime rather than the runtime-less GTK main context.
    browser::attach_runtime(&browser_state, rt_handle.clone());

    // ── Right content ────────────────────────────────────────────────
    let right_paned = gtk::Paned::builder()
        .orientation(gtk::Orientation::Vertical)
        .position(BROWSER_POS)
        .wide_handle(true)
        .vexpand(true)
        .hexpand(true)
        .start_child(&browser_widget)
        .end_child(&tracklist_widget)
        .shrink_start_child(false)
        .shrink_end_child(false)
        .build();

    let main_paned = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .position(SIDEBAR_POS)
        .wide_handle(true)
        .vexpand(true)
        .hexpand(true)
        .start_child(&sidebar_widget)
        .end_child(&right_paned)
        .shrink_start_child(false)
        .shrink_end_child(false)
        .build();

    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&hb.header);
    content.append(&main_paned);

    // The root-trust flow uses non-modal status feedback after a guarded
    // confirmation. Tributary previously had no window-level toast host.
    let toast_overlay = adw::ToastOverlay::new();
    let narrow_layout = super::narrow::NarrowLayout::new(&super::narrow::Parts {
        header: &hb,
        content: &content,
        main_paned: &main_paned,
        right_paned: &right_paned,
        sidebar: &sidebar_widget,
        sidebar_selection: &sidebar_selection,
        browser: &browser_widget,
        column_view: &column_view,
        column_widths: &column_widths,
        app_config: &app_config,
        active_source_key: &active_source_key,
    });
    toast_overlay.set_child(Some(narrow_layout.root()));
    // A settings file that could not be read was reset to defaults; say so,
    // and where the unreadable copy was kept, until the user dismisses it.
    for file in &set_aside_settings {
        toast_overlay.add_toast(
            adw::Toast::builder()
                .title(super::persistence::set_aside_notice(
                    file,
                    &rust_i18n::locale(),
                ))
                .use_markup(false)
                .timeout(0)
                .build(),
        );
    }

    // Restore persisted window geometry (size, maximized state, dividers).
    let saved_geo = load_window_geometry();
    if let Some(geo) = &saved_geo {
        narrow_layout.restore_dividers(geo.dividers());
    }
    let win_width = saved_geo.as_ref().map(|g| g.width).unwrap_or(DEFAULT_WIDTH);
    let win_height = saved_geo
        .as_ref()
        .map(|g| g.height)
        .unwrap_or(DEFAULT_HEIGHT);

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Tributary")
        .default_width(win_width)
        .default_height(win_height)
        .content(&toast_overlay)
        .build();

    let server_playlist_recovery =
        super::server_playlist_recovery::ServerPlaylistRecoveryController::new(
            &window,
            &sidebar_selection,
            server_playlist_status_shell,
            rt_handle.clone(),
        );
    let server_playlist_browser = super::server_playlists::ServerPlaylistBrowserController::new(
        &window,
        &sidebar_store,
        source_registry.clone(),
        rt_handle.clone(),
    );

    if saved_geo.is_some_and(|g| g.is_maximized) {
        window.maximize();
    }

    // Save geometry, retire playback, close the source lifecycle gate, and
    // drain local-library mutations before allowing the window to disappear.
    let shutdown_sources = source_registry.clone();
    let shutdown_playback = playback_session.clone();
    let shutdown_output_slot = active_output_slot.clone();
    let shutdown_library_commands = library_commands.clone();
    let shutdown_library_events = engine_rx.clone();
    let shutdown_playlist_actions = playlist_action_rx.clone();
    let shutdown_server_playlists = server_playlist_coordinator.clone();
    #[cfg(target_os = "android")]
    crate::android::window::set_up(app, &window, &narrow_layout.split());
    let shutdown_server_playlist_barrier = server_playlist_coordinator_barrier.clone();
    let shutdown_server_playlist_browser = server_playlist_browser.clone();
    let shutdown_lastfm_application = lastfm_application.clone();
    let shutdown_lastfm_application_owner = lastfm_application_shutdown.clone();
    let shutdown_lastfm_playback_owner = lastfm_playback_owner.clone();
    let shutdown_started = Rc::new(Cell::new(false));
    let shutdown_started_for_quit = shutdown_started.clone();
    let shutdown_complete = Rc::new(Cell::new(false));
    let shutdown_complete_for_quit = shutdown_complete.clone();
    // The quit path: everything that must happen once, before the window may
    // disappear for good. It runs at most once; the drain closes the window
    // again when it is done, and that second close request proceeds.
    let begin_shutdown: Rc<dyn Fn(&adw::ApplicationWindow)> = Rc::new(
        move |w: &adw::ApplicationWindow| {
            if shutdown_started_for_quit.replace(true) {
                return;
            }
            super::rhythmbox_migration::cancel_pending();
            // Close product activation and database ingress synchronously.
            // The unique join side is awaited below without blocking GTK;
            // an Active generation retires its bridge before its runtime.
            let _ = shutdown_lastfm_application.close_and_flush();
            let application_shutdown = shutdown_lastfm_application_owner.borrow_mut().take();
            // End the two window-scoped receiver loops even though their
            // application-side senders can outlive this native window. This
            // releases the controllers and window captures deterministically.
            shutdown_library_events.close();
            shutdown_playlist_actions.close();
            shutdown_server_playlist_browser.close_dialog();
            // Close server-playlist admission before source revocation. A
            // mutation already admitted at the coordinator edge retains both
            // guards through its database commit and is drained below.
            shutdown_server_playlists.close();
            // Close every UI producer before any widget, output, or source
            // teardown can synchronously re-enter GTK, then append the marker
            // in that same non-interleavable main-thread operation.
            let (flush_tx, flush_rx) = async_channel::bounded(1);
            let flush_queued = shutdown_library_commands.close_and_flush(flush_tx);
            if !flush_queued {
                warn!("Library mutation receiver stopped before shutdown flush");
            }
            // The close drain can wait behind an initial scan. Make the still-
            // visible window inert immediately; media-key and application
            // actions also consult the shared command-admission gate below.
            w.set_sensitive(false);
            super::open_files::invalidate_admission();
            let window = w.clone();
            let shutdown_complete = shutdown_complete_for_quit.clone();
            let server_playlist_barrier = shutdown_server_playlist_barrier.clone();
            let shutdown_lastfm_playback_owner = shutdown_lastfm_playback_owner.clone();
            let shutdown_playback = shutdown_playback.clone();
            let shutdown_output_slot = shutdown_output_slot.clone();
            let shutdown_sources = shutdown_sources.clone();
            glib::MainContext::default().spawn_local(async move {
                let stage = Rc::new(Cell::new(CloseDrainStage::LastFm));
                let drain_stage = stage.clone();
                let drain = async move {
                    let application_drain = async move {
                        match application_shutdown {
                            Some(shutdown) => shutdown.shutdown().await,
                            None => Err(
                                crate::lastfm::production::LastFmApplicationShutdownError,
                            ),
                        }
                    };
                    let (application_result, coordinator_result, source_barrier) =
                        drain_lastfm_application_before_sources(
                            application_drain,
                            || shutdown_lastfm_playback_owner.borrow_mut().shutdown(),
                            || {
                                let external_source =
                                    shutdown_playback.borrow().current_external_source_id();
                                // The application owner has retired the Active
                                // bridge and joined its runtime. Revoke the event
                                // generation before the first output call, then
                                // release source authority last.
                                shutdown_playback.borrow_mut().clear();
                                let shutdown_output =
                                    shutdown_output_slot.borrow().as_ref().cloned();
                                if let Some(shutdown_output) = shutdown_output {
                                    shutdown_output.borrow().stop();
                                }
                                if let Some(source_id) = external_source {
                                    let _ = shutdown_sources.retire_external(source_id);
                                }
                                shutdown_sources.shutdown()
                            },
                        )
                        .await;
                    if let Err(error) = application_result {
                        warn!(%error, "Last.fm application owner failed to drain");
                    }
                    if coordinator_result
                        != crate::lastfm::playback_coordinator::LastFmPlaybackCoordinatorOutcome::Applied
                    {
                        warn!(
                            outcome = ?coordinator_result,
                            "Last.fm playback coordinator failed to shut down cleanly"
                        );
                    }
                    drain_stage.set(CloseDrainStage::LibraryFlush);
                    if flush_queued && flush_rx.recv().await.is_err() {
                        warn!("Library mutation shutdown flush was not acknowledged");
                    }
                    drain_stage.set(CloseDrainStage::Sources);
                    source_barrier.wait().await;
                    drain_stage.set(CloseDrainStage::ServerPlaylists);
                    server_playlist_barrier.wait().await;
                };
                if glib::future_with_timeout(CLOSE_DRAIN_DEADLINE, drain)
                    .await
                    .is_err()
                {
                    warn!(
                        stage = ?stage.get(),
                        deadline_secs = CLOSE_DRAIN_DEADLINE.as_secs(),
                        "Close drain did not finish; closing anyway"
                    );
                }
                shutdown_complete.set(true);
                window.close();
            });
        },
    );
    // ── Background playback: the tray icon (#436) ────────────────────
    // With the tray on, a close request hides the window instead of running
    // the quit path above; the icon, its menu and the header's playback
    // buttons keep working while it is hidden.
    let background = super::background::Background::new(
        app,
        &window,
        Box::new(super::background::PlatformTray),
        app_config.borrow().show_in_tray,
        super::background::Commands::from_header(
            app,
            &hb.play_button,
            &hb.prev_button,
            &hb.next_button,
        ),
        super::background::labels(&rust_i18n::locale()),
        super::background::icon_images(),
    );
    {
        let background = background.clone();
        hb.play_button.connect_icon_name_notify(move |button| {
            background.set_playing(header_bar::play_button_shows_pause(button));
        });
    }
    let shutdown_config_saves = config_saves.clone();
    let shutdown_dividers = narrow_layout.wide_dividers();
    let close_background = background.clone();
    window.connect_close_request(move |w| {
        // Hiding saves these too, so a session ended by logout while hidden
        // still remembers the window.
        save_window_geometry(w, shutdown_dividers.get());
        shutdown_config_saves.flush();
        if shutdown_complete.get() {
            return glib::Propagation::Proceed;
        }
        close_background.close_requested(|| begin_shutdown(w))
    });

    // The engine validates every root-trust request against fresh filesystem
    // evidence before it can change persisted trust.
    let root_trust_prompts = root_trust::RootTrustPromptController::new(
        &window,
        &toast_overlay,
        library_commands.clone(),
    );

    // ── Start the library engine on tokio ────────────────────────────
    // Use the configured library paths from preferences, which default
    // to the XDG / platform music directory (e.g. ~/Musique on French
    // systems) via dirs::audio_dir() with a ~/Music fallback.
    let (music_dirs, pending_root_reauthorizations, forget_unconfigured_tracks) = {
        let config = app_config.borrow();
        let music_dirs = config
            .library_paths
            .iter()
            .map(std::path::PathBuf::from)
            .collect();
        let pending = config
            .pending_root_reauthorizations
            .iter()
            .map(|request| {
                RootReauthorizationRequest::new(
                    &request.request_id,
                    std::path::PathBuf::from(&request.old_path),
                    std::path::PathBuf::from(&request.new_path),
                )
            })
            .collect();
        (music_dirs, pending, config.library_paths_loaded)
    };

    let engine_tx_clone = engine_tx.clone();
    let engine_playlist_sidebar_refresh = playlist_sidebar_refresh.clone();
    let engine_server_playlist_coordinator = server_playlist_coordinator.clone();
    let engine_source_registry = source_registry.clone();
    let engine_lastfm_application = lastfm_application.clone();
    let engine_lastfm_policy = lastfm_policy.clone();
    let engine_lastfm_settings = lastfm_settings.clone();
    rt_handle.spawn(async move {
        match crate::db::connection::get_or_init_db().await {
            Ok(db) => {
                // Publish the persisted policy generation before anything can
                // capture a playback queue. A load failure keeps the closed
                // default: the feature stays off rather than guessing at a
                // malformed record.
                match crate::lastfm::policy::load_policy_generation(&db).await {
                    Ok(policy) => engine_lastfm_policy.publish(policy),
                    Err(error) => {
                        tracing::warn!(
                            category = %error,
                            "Last.fm policy remained closed after a load failure"
                        );
                    }
                }
                engine_lastfm_settings.attach_database(db.clone());
                let lastfm_phase = engine_lastfm_application.subscribe_status().borrow().phase;
                let lastfm_database_outcome = compose_lastfm_database(lastfm_phase, || {
                    engine_lastfm_application
                        .try_attach_database(db.clone())
                        .map(|operation| async move { operation.wait().await })
                })
                .await;
                match lastfm_database_outcome {
                    LastFmDatabaseCompositionOutcome::UnavailableBuild => {
                        info!("Last.fm unavailable in this build");
                    }
                    LastFmDatabaseCompositionOutcome::Attached => {
                        info!("Last.fm application database attached");
                        // The vault read may wait on a keyring unlock; it
                        // must not hold up the library engine below.
                        let application = engine_lastfm_application.clone();
                        let policy = engine_lastfm_policy.clone();
                        tokio::spawn(async move {
                            resume_lastfm_account(&application, &policy).await;
                        });
                    }
                    LastFmDatabaseCompositionOutcome::AlreadyAttached => {
                        warn!(
                            category = "database-already-attached",
                            "Last.fm database attachment skipped"
                        );
                    }
                    LastFmDatabaseCompositionOutcome::Retired => {
                        info!("Last.fm database attachment retired during shutdown");
                    }
                    LastFmDatabaseCompositionOutcome::Rejected(error) => {
                        warn!(
                            category = %error,
                            "Last.fm database attachment was not admitted"
                        );
                    }
                    LastFmDatabaseCompositionOutcome::Failed(error) => {
                        warn!(category = %error, "Last.fm database attachment failed");
                    }
                }
                #[cfg(target_os = "android")]
                crate::android::storage::access_decided().await;
                let services = crate::local::engine::LibraryEngineServices::new(
                    engine_playlist_sidebar_refresh,
                    playlist_sidebar_refresh_rx,
                    engine_server_playlist_coordinator,
                    server_playlist_coordinator_shutdown,
                    engine_source_registry,
                    server_playlist_invalidations,
                );
                let engine = LibraryEngine::new(
                    db,
                    music_dirs,
                    pending_root_reauthorizations,
                    forget_unconfigured_tracks,
                    engine_tx_clone,
                    library_command_rx,
                    services,
                    engine_scan_cancellation,
                );
                // Boxed: the engine's startup future carries the whole
                // scan/command state machine and exceeds clippy's
                // `large_futures` threshold for the GTK task stack frame.
                Box::pin(engine.run()).await;
            }
            Err(e) => {
                if let Err(error) = server_playlist_coordinator_shutdown.shutdown().await {
                    warn!(%error, "Server playlist coordinator owner failed after database error");
                }
                tracing::error!(error = %e, "Failed to initialise database");
                let _ = engine_tx_clone
                    .send(LibraryEvent::DatabaseUnavailable(e.failure().clone()))
                    .await;
            }
        }
    });

    // ── Start Subsonic backend if configured via env vars ──────────
    if let Some((url, user, pass)) = subsonic_env {
        let EnvironmentConnectionAttempt { source_id } =
            subsonic_env_attempt.expect("configured Subsonic source attempt");
        source_registry.connect_standard(
            source_id,
            |generation| {
                set_remote_connecting_generation(
                    &sidebar_store,
                    &sidebar_selection,
                    source_id,
                    generation,
                );
            },
            move || async move {
                info!("Connecting to Subsonic server...");
                crate::subsonic::SubsonicBackend::connect(&url, &user, &pass).await
            },
        );
    }

    // ── Start Jellyfin backend if configured via env vars ──────────
    if let Some((url, api_key, user_id)) = jellyfin_env {
        let EnvironmentConnectionAttempt { source_id } =
            jellyfin_env_attempt.expect("configured Jellyfin source attempt");
        source_registry.connect_jellyfin_api_key(
            source_id,
            |generation| {
                set_remote_connecting_generation(
                    &sidebar_store,
                    &sidebar_selection,
                    source_id,
                    generation,
                );
            },
            move || async move {
                info!("Connecting to Jellyfin server...");
                crate::jellyfin::JellyfinBackend::connect("Jellyfin", &url, &api_key, &user_id)
                    .await
            },
        );
    }

    // ── Start Plex backend if configured via env vars ──────────────
    if let Some((url, token)) = plex_env {
        let EnvironmentConnectionAttempt { source_id } =
            plex_env_attempt.expect("configured Plex source attempt");
        source_registry.connect_standard(
            source_id,
            |generation| {
                set_remote_connecting_generation(
                    &sidebar_store,
                    &sidebar_selection,
                    source_id,
                    generation,
                );
            },
            move || async move {
                info!("Connecting to Plex server...");
                crate::plex::PlexBackend::connect("Plex", &url, &token).await
            },
        );
    }

    // ── Start DAAP backend if configured via env vars ──────────────
    if let Some((url, password)) = daap_env {
        let EnvironmentConnectionAttempt { source_id } =
            daap_env_attempt.expect("configured DAAP source attempt");
        source_registry.connect_daap(
            source_id,
            |generation| {
                set_remote_connecting_generation(
                    &sidebar_store,
                    &sidebar_selection,
                    source_id,
                    generation,
                );
            },
            move || async move {
                info!("Connecting to DAAP server...");
                crate::daap::DaapBackend::login(&url, password.as_deref()).await
            },
        );
    }

    // ── mDNS zero-config discovery ─────────────────────────────────
    super::discovery_handler::setup_discovery(
        &WindowState {
            window: window.clone(),
            toast_overlay: toast_overlay.clone(),
            rt_handle: rt_handle.clone(),
            engine_tx: engine_tx.clone(),
            playlist_sidebar_refresh: playlist_sidebar_refresh.clone(),
            source_registry: source_registry.clone(),
            remote_provenance: remote_provenance.clone(),
            server_credentials: server_credentials.clone(),
            track_store: track_store.clone(),
            master_tracks: master_tracks.clone(),
            source_tracks: source_tracks.clone(),
            active_source_key: active_source_key.clone(),
            source_navigation: source_navigation.clone(),
            near_me_consent_request: near_me_consent_request.clone(),
            sidebar_store: sidebar_store.clone(),
            sidebar_selection: sidebar_selection.clone(),
            playlist_sidebar_replacing: playlist_sidebar_replacing.clone(),
            browser_widget: browser_widget.clone(),
            browser_state: browser_state.clone(),
            status_label: status_label.clone(),
            column_view: column_view.clone(),
            sort_model: sort_model.clone(),
            app_config: app_config.clone(),
            pending_connection: pending_connection.clone(),
            pre_connect_selection: pre_connect_selection.clone(),
        },
        &hb.output_list,
    );

    // ── Wire "+" add-server button ──────────────────────────────────
    {
        let win = window.clone();
        let store = sidebar_store.clone();
        let selection = sidebar_selection.clone();
        let engine_tx = engine_tx.clone();
        let source_registry = source_registry.clone();
        let remote_provenance = remote_provenance.clone();
        let server_credentials = server_credentials.clone();
        add_button.connect_clicked(move |_| {
            show_add_server_dialog(
                &win,
                &store,
                &selection,
                &engine_tx,
                &source_registry,
                &remote_provenance,
                &server_credentials,
            );
        });
    }

    // ── Remembered server credentials ───────────────────────────────
    super::remembered_credentials::spawn_remember_loop(
        server_credentials.clone(),
        remember_requests,
        sidebar_store.clone(),
        remote_provenance.clone(),
        toast_overlay.clone(),
    );
    {
        let source_registry = source_registry.clone();
        let server_credentials = server_credentials.clone();
        let sidebar_store = sidebar_store.clone();
        let toast_overlay = toast_overlay.clone();
        glib::MainContext::default().spawn_local(async move {
            while let Ok(source_key) = forget_password_rx.recv().await {
                let Ok(source_id) = source_key.parse::<crate::architecture::SourceId>() else {
                    tracing::warn!("Ignoring forget for invalid source identity");
                    continue;
                };
                let Some((_, source)) = sidebar_source_by_id(&sidebar_store, source_id)
                    .filter(|(_, source)| source.manually_added())
                else {
                    continue;
                };
                // Forgetting signs the server out: a remembered Jellyfin
                // session is revoked, so the live connection ends first.
                if source.connected() && source_registry.disconnect(source_id).is_none() {
                    tracing::warn!("Saved source lifecycle entry was unavailable");
                }
                super::remembered_credentials::forget(
                    &server_credentials,
                    source_id,
                    source.name(),
                    super::remembered_credentials::ForgetReason::Requested,
                    toast_overlay.clone(),
                );
            }
        });
    }

    // ── Wire output selector "+" button (now that window exists) ─────
    {
        let win = window.clone();
        let output_list = hb.output_list.clone();
        let toasts = toast_overlay.clone();
        if let Some(popover) = hb.output_button.popover() {
            if let Some(popover_box) = popover.child().and_then(|c| c.downcast::<gtk::Box>().ok()) {
                if let Some(add_btn) = popover_box
                    .last_child()
                    .and_then(|c| c.downcast::<gtk::Button>().ok())
                {
                    add_btn.connect_clicked(move |_| {
                        show_add_output_dialog(&win, &output_list, &toasts);
                    });
                }
            }
        }
    }

    // ── Manual server delete (trash) handler ────────────────────────
    {
        let source_registry = source_registry.clone();
        let remote_provenance = remote_provenance.clone();
        let server_credentials = server_credentials.clone();
        let toast_overlay = toast_overlay.clone();
        let win = window.downgrade();
        let sidebar_store = sidebar_store.clone();

        glib::MainContext::default().spawn_local(async move {
            while let Ok(source_key) = delete_rx.recv().await {
                info!("Manual server delete requested");
                let Ok(source_id) = source_key.parse::<crate::architecture::SourceId>() else {
                    tracing::warn!("Ignoring delete for invalid source identity");
                    continue;
                };
                let Some(win) = win.upgrade() else {
                    break;
                };
                let Some((_, source)) = sidebar_source_by_id(&sidebar_store, source_id) else {
                    continue;
                };
                let source_registry = source_registry.clone();
                let remote_provenance = remote_provenance.clone();
                let server_credentials = server_credentials.clone();
                let toast_overlay = toast_overlay.clone();
                let server_name = source.name();
                let dialog = super::confirm_dialog::remove_server(&source.name(), move || {
                    remove_manual_server(
                        &source_registry,
                        &remote_provenance,
                        &server_credentials,
                        &toast_overlay,
                        source_id,
                        server_name,
                    );
                });
                dialog.present(Some(&win));
            }
        });
    }

    // ── DAAP disconnect (eject) handler ─────────────────────────────
    {
        let source_registry = source_registry.clone();

        glib::MainContext::default().spawn_local(async move {
            while let Ok(source_key) = disconnect_rx.recv().await {
                info!("DAAP disconnect requested");
                let Ok(source_id) = source_key.parse::<crate::architecture::SourceId>() else {
                    tracing::warn!("Ignoring disconnect for invalid source identity");
                    continue;
                };
                if source_registry.disconnect(source_id).is_none() {
                    tracing::warn!("DAAP source lifecycle entry was unavailable");
                }
            }
        });
    }

    // ── Sidebar selection: source switching + auth dialog ───────────
    let sidebar_store_for_events = sidebar_store.clone();
    let sidebar_sel_for_events = sidebar_selection.clone();
    let pending_connection_for_events = pending_connection.clone();
    let source_connection_state = WindowState {
        window: window.clone(),
        toast_overlay: toast_overlay.clone(),
        rt_handle: rt_handle.clone(),
        engine_tx: engine_tx.clone(),
        playlist_sidebar_refresh: playlist_sidebar_refresh.clone(),
        source_registry: source_registry.clone(),
        remote_provenance: remote_provenance.clone(),
        server_credentials: server_credentials.clone(),
        track_store: track_store.clone(),
        master_tracks: master_tracks.clone(),
        source_tracks: source_tracks.clone(),
        active_source_key: active_source_key.clone(),
        source_navigation: source_navigation.clone(),
        near_me_consent_request: near_me_consent_request.clone(),
        sidebar_store: sidebar_store.clone(),
        sidebar_selection: sidebar_selection.clone(),
        playlist_sidebar_replacing: playlist_sidebar_replacing.clone(),
        browser_widget: browser_widget.clone(),
        browser_state: browser_state.clone(),
        status_label: status_label.clone(),
        column_view: column_view.clone(),
        sort_model: sort_model.clone(),
        app_config: app_config.clone(),
        pending_connection: pending_connection.clone(),
        pre_connect_selection: pre_connect_selection.clone(),
    };

    // Context-menu playlist mutations and track-to-playlist drag/drop are
    // library interactions, so they must survive audio construction failure.
    // Install them exactly once before `present()` can realize sidebar rows
    // and before the fallible player constructor can take its early return.
    let track_menu =
        super::context_menu::setup_context_menu(&source_connection_state, playlist_row_drop);
    narrow_layout.set_track_menu(track_menu);

    super::source_connect::setup_source_connect(&source_connection_state);
    setup_source_lifecycle_reducer(
        &source_connection_state,
        source_invalidations,
        invalidate_source_playback.clone(),
        invalidate_playlist_playback,
        server_playlist_recovery.clone(),
        server_playlist_browser.clone(),
        lastfm_playback.clone(),
    );

    // Playlist management, including the server-playlist browser, remains
    // usable when audio construction fails. Install these actions before the
    // playback-only early return below instead of coupling library management
    // to a working local audio pipeline.
    let browser_for_playlist_action = server_playlist_browser.clone();
    let browse_server_playlists: Rc<dyn Fn()> = Rc::new(move || {
        browser_for_playlist_action.show();
    });
    super::playlist_actions::setup_playlist_actions(
        &source_connection_state,
        playlist_action_rx,
        browse_server_playlists,
        shutdown_started.clone(),
    );

    // Rhythmbox migration is library management and remains available even
    // when audio output construction fails below.
    {
        let migration_window = window.clone();
        let migration_runtime = rt_handle.clone();
        let migration_admission = library_commands.clone();
        let migration_closing = shutdown_started.clone();
        let migrate_action = gtk::gio::SimpleAction::new("migrate-rhythmbox", None);
        migrate_action.connect_activate(move |_, _| {
            super::rhythmbox_migration::start(
                &migration_window,
                &migration_runtime,
                &migration_admission,
                migration_closing.clone(),
            );
        });
        window.add_action(&migrate_action);
    }

    // Saved radio stations are library management too: Add, Edit, and
    // Remove work whether or not audio output construction succeeds.
    super::radio_stations::install_station_actions(super::radio_stations::StationActionContext {
        window: window.clone(),
        registry: source_registry.clone(),
        toasts: toast_overlay.clone(),
        stop_playback: invalidate_station_playback,
    });

    // ═══════════════════════════════════════════════════════════════════
    // Phase 4: Audio Player + Desktop Integration
    // ═══════════════════════════════════════════════════════════════════

    // Present the window EARLY so that the native OS surface is
    // allocated.  On Windows, souvlaki needs the HWND which only
    // exists after the window has been realized and mapped.
    // `setup_context_menu` above has already populated `playlist_row_drop`
    // before `present()` can realize sidebar rows — see the ordering note at
    // the `playlist_row_drop` declaration above.
    window.present();
    info!("Main window presented");

    // GVolumeMonitor must stay on the GTK main thread. Its cached mount
    // metadata drives idempotent lifecycle reconciliation; each eligible mount
    // starts its registry-owned walk/tag parse on a bounded blocking worker.
    let set_scan_local_devices = super::removable_media::setup_removable_media(
        &source_connection_state,
        invalidate_source_playback.clone(),
        app_config.borrow().scan_local_devices,
    );

    // ── Create GStreamer player ──────────────────────────────────────
    let (player, player_rx) = match crate::audio::Player::new(rt_handle.clone()) {
        Ok(pair) => pair,
        Err(e) => {
            tracing::error!(error = %e, "Failed to create audio player — playback disabled");
            setup_library_events(
                &window,
                engine_rx,
                rt_handle.clone(),
                source_registry.clone(),
                track_store,
                status_label,
                master_tracks,
                source_tracks,
                active_source_key,
                source_navigation.clone(),
                &browser_widget,
                browser_state,
                &column_view,
                sidebar_store_for_events,
                sidebar_sel_for_events,
                playlist_sidebar_replacing.clone(),
                scan_spinner,
                pending_connection_for_events.clone(),
                playback_session.clone(),
                root_trust_prompts.clone(),
                app_config.clone(),
                server_playlist_recovery.clone(),
                server_playlist_browser.clone(),
                shutdown_started.clone(),
                toast_overlay.clone(),
            );
            return;
        }
    };
    // Grab the event sender before wrapping in LocalOutput — needed
    // to give MpdOutput (and future outputs) a sender into the same
    // player_rx event loop.
    let event_sender = player.event_sender();

    // Wrap the raw Player in LocalOutput → Box<dyn AudioOutput>.
    let local_output = LocalOutput::new(player);
    local_output.set_equalizer(&app_config.borrow().equalizer);
    let active_output: SharedAudioOutput = Rc::new(RefCell::new(Box::new(local_output)));
    *active_output_slot.borrow_mut() = Some(active_output.clone());
    let active_output_target = Rc::new(RefCell::new(super::output_switch::OutputTarget::Local));

    // Parking slot for the local output when an MPD output is active.
    // When switching to MPD we move the LocalOutput out of active_output
    // into this slot; when switching back we move it back.
    let parked_local: Rc<RefCell<Option<Box<dyn AudioOutput>>>> = Rc::new(RefCell::new(None));

    // Sync the volume slider to the output's persisted volume.
    hb.volume_adj.set_value(active_output.borrow().volume());

    // ── Extract native window handle (HWND on Windows) ──────────────
    let hwnd = extract_hwnd(&window);

    // ── Enable Windows 11 Snap Layout ───────────────────────────────
    // Install the narrowly scoped hit-test and work-area subclass on the
    // top-level HWND.
    //
    // `window.present()` is supposed to allocate the native surface,
    // but in practice on Windows the surface isn't always ready by the
    // time we read it back here. If `extract_hwnd` returns None, defer
    // the install to the first `notify::is-active`, which fires once
    // the window is mapped.
    #[cfg(target_os = "windows")]
    {
        let installed = Rc::new(Cell::new(false));
        match try_enable_snap_layout(&window, &hb.header, "immediate") {
            Some(result) => installed.set(result),
            None => {
                tracing::warn!(
                    "HWND not available immediately after window.present() — scheduling Snap Layout retries"
            );
            }
        }

        if !installed.get() {
            let installed_for_handler = installed.clone();
            let header_for_handler = hb.header.downgrade();
            window.connect_is_active_notify(move |w| {
                if installed_for_handler.get() {
                    return;
                }
                let Some(header) = header_for_handler.upgrade() else {
                    return;
                };
                if let Some(result) = try_enable_snap_layout(w, &header, "activation retry") {
                    installed_for_handler.set(result);
                }
            });

            // An already-active window might not emit another activation
            // notification. Retry once at idle after GTK has finished mapping;
            // later focus changes remain a fallback if this attempt also fails.
            let installed_for_idle = installed.clone();
            let window_for_idle = window.downgrade();
            let header_for_idle = hb.header.downgrade();
            glib::idle_add_local_once(move || {
                if installed_for_idle.get() {
                    return;
                }
                let Some((window, header)) =
                    window_for_idle.upgrade().zip(header_for_idle.upgrade())
                else {
                    return;
                };
                if let Some(result) = try_enable_snap_layout(&window, &header, "idle retry") {
                    installed_for_idle.set(result);
                }
            });
        }
    }

    // ── Create OS media controls ────────────────────────────────────
    //
    // The Next / Previous handlers need a `PlaybackContext`, which in
    // turn references the album-art widget, title/artist labels, and
    // the OS media controller itself. We capture the fields up-front
    // into the spawn_local closure (cloned each iteration so the
    // PlaybackContext can be built fresh per event without moving the
    // captured Rc's out of the closure).
    let media_ctrl: Rc<RefCell<Option<crate::desktop_integration::MediaController>>> =
        Rc::new(RefCell::new(None));

    let playback_progress = super::playback::ProgressDisplay {
        scale: hb.progress.clone(),
        position_label: hb.position_label.clone(),
        duration_label: hb.duration_label.clone(),
        seeking: seeking.clone(),
    };
    let playback_notices = super::playback::PlaybackNotices::new(toast_overlay.clone());

    // Every terminal/reset path uses this one operation. Besides resetting the
    // visible controls it invalidates delayed spinner callbacks and both local
    // and remote artwork workers before installing the idle placeholder.
    let clear_playback_ui: PlaybackUiReset = {
        let play_button = hb.play_button.clone();
        let title_label = hb.title_label.clone();
        let artist_label = hb.artist_label.clone();
        let album_art = hb.album_art.clone();
        let playback_progress = playback_progress.clone();
        let media_ctrl = media_ctrl.clone();
        let buffering_tracker = buffering_tracker.clone();
        let playing_row = playing_row.clone();
        Rc::new(move || {
            buffering_tracker.invalidate();
            playing_row.clear();
            header_bar::show_play_button_state(&play_button, false);
            title_label.set_label(&rust_i18n::t!("app.not_playing"));
            artist_label.set_label("");
            super::album_art::invalidate();
            album_art.set_icon_name(Some("audio-x-generic-symbolic"));
            playback_progress.clear();
            if let Some(ref mut ctrl) = *media_ctrl.borrow_mut() {
                ctrl.set_stopped();
            }
        })
    };
    *playback_ui_reset_slot.borrow_mut() = Some(clear_playback_ui.clone());

    match crate::desktop_integration::MediaController::new(hwnd) {
        Ok((ctrl, media_rx)) => {
            *media_ctrl.borrow_mut() = Some(ctrl);

            // The overlay shows the header's artwork, exported to a file,
            // whenever the header's artwork changes.
            if let Some(cache_dir) = crate::paths::cache_dir() {
                super::album_art::enable_now_playing_cover_export(
                    cache_dir.join("tributary").join("now-playing"),
                );
            }
            {
                let media_ctrl = media_ctrl.clone();
                hb.album_art.connect_paintable_notify(move |_| {
                    if let Some(ctrl) = media_ctrl.borrow().as_ref() {
                        ctrl.update_cover(super::album_art::now_playing_cover().as_deref());
                    }
                });
            }

            let active_output = active_output.clone();
            let album_art = hb.album_art.clone();
            let title_label = hb.title_label.clone();
            let artist_label = hb.artist_label.clone();
            let sm = sort_model.clone();
            let active_source_key = active_source_key.clone();
            let playback_session = playback_session.clone();
            let repeat_mode = hb.repeat_mode.clone();
            let shuffle = hb.shuffle_button.clone();
            let ctrl_for_ctx = media_ctrl.clone();
            let column_view_for_keys = column_view.clone();
            let playing_row = playing_row.clone();
            let clear_playback_ui = clear_playback_ui.clone();
            let playback_rt = rt_handle.clone();
            let playback_config = app_config.clone();
            let playback_source_registry = source_registry.clone();
            let playback_lastfm = lastfm_playback.clone();
            let playback_lastfm_policy = lastfm_policy.clone();
            let playback_progress = playback_progress.clone();
            let playback_notices = playback_notices.clone();
            let media_playback_admission = library_commands.clone();
            let media_background = background.clone();
            let media_app = app.downgrade();

            glib::MainContext::default().spawn_local(async move {
                while let Ok(action) = media_rx.recv().await {
                    if !media_playback_admission.is_open() {
                        tracing::debug!(?action, "Ignoring OS media action during shutdown");
                        continue;
                    }
                    info!(?action, "OS media key");
                    let ctx = PlaybackContext {
                        model: sm.clone(),
                        active_source_key: active_source_key.clone(),
                        active_output: active_output.clone(),
                        album_art: album_art.clone(),
                        title_label: title_label.clone(),
                        artist_label: artist_label.clone(),
                        media_ctrl: ctrl_for_ctx.clone(),
                        session: playback_session.clone(),
                        app_config: playback_config.clone(),
                        rt_handle: playback_rt.clone(),
                        column_view: column_view_for_keys.clone(),
                        playing_row: playing_row.clone(),
                        source_registry: playback_source_registry.clone(),
                        lastfm_playback: playback_lastfm.clone(),
                        lastfm_policy: playback_lastfm_policy.clone(),
                        progress: playback_progress.clone(),
                        notices: playback_notices.clone(),
                    };
                    match action {
                        MediaAction::Play => {
                            if play_or_start(&ctx, shuffle.is_active()) {
                                if let Some(ref mut ctrl) = *ctrl_for_ctx.borrow_mut() {
                                    ctrl.update_playback(true);
                                }
                            }
                        }
                        MediaAction::Pause => {
                            super::open_files::invalidate_admission();
                            if playback_session
                                .borrow_mut()
                                .cancel_pending_resolution_for_retry()
                            {
                                // No media has reached the output yet. Stop is
                                // cleanup only; the cancelled resolver cannot
                                // claim the session, and the next Play resolves
                                // the protected reference again.
                                active_output.borrow().stop();
                                if let Some(ref mut ctrl) = *ctrl_for_ctx.borrow_mut() {
                                    ctrl.update_playback(false);
                                }
                            } else if playback_session.borrow().has_current() {
                                active_output.borrow().pause();
                                if let Some(ref mut ctrl) = *ctrl_for_ctx.borrow_mut() {
                                    ctrl.update_playback(false);
                                }
                            }
                        }
                        MediaAction::Toggle => {
                            toggle_or_start(&ctx, shuffle.is_active());
                        }
                        // Also brings back a window hidden to the tray.
                        MediaAction::Raise => media_background.show_window(None),
                        MediaAction::Quit => {
                            if let Some(app) = media_app.upgrade() {
                                app.activate_action("quit", None);
                            }
                        }
                        MediaAction::Stop => {
                            stop_playback(&ctx);
                            clear_playback_ui();
                        }
                        MediaAction::Next => {
                            advance_track_from_user(&ctx, repeat_mode.get(), shuffle.is_active());
                        }
                        MediaAction::Previous => {
                            previous_or_restart_from_user(
                                &ctx,
                                repeat_mode.get(),
                                shuffle.is_active(),
                            );
                        }
                        // Only a track with a known length can be seeked. As
                        // MPRIS specifies, an absolute position past the end
                        // is ignored and a relative seek past it skips ahead.
                        MediaAction::SetPosition(target_ms) => {
                            let duration_ms = ctrl_for_ctx
                                .borrow()
                                .as_ref()
                                .and_then(crate::desktop_integration::MediaController::duration_ms);
                            if duration_ms.is_some_and(|duration_ms| target_ms <= duration_ms) {
                                seek_from_desktop(&ctx, target_ms);
                            }
                        }
                        MediaAction::SeekBy(offset_ms) => {
                            let duration_ms = ctrl_for_ctx
                                .borrow()
                                .as_ref()
                                .and_then(crate::desktop_integration::MediaController::duration_ms);
                            if let Some(duration_ms) = duration_ms {
                                let position_ms = active_output.borrow().position_ms().unwrap_or(0);
                                match relative_seek_target(position_ms, offset_ms, duration_ms) {
                                    Some(target_ms) => seek_from_desktop(&ctx, target_ms),
                                    None => {
                                        advance_track_from_user(
                                            &ctx,
                                            repeat_mode.get(),
                                            shuffle.is_active(),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            });
        }
        Err(e) => {
            warn!(error = %e, "Media controls unavailable — media keys disabled");
        }
    }

    // ── Wire play/pause button ──────────────────────────────────────
    // If nothing is playing, start from track 0 (or random if shuffle).
    {
        let active_output = active_output.clone();
        let media_ctrl = media_ctrl.clone();
        let album_art = hb.album_art.clone();
        let title_label = hb.title_label.clone();
        let artist_label = hb.artist_label.clone();
        let sort_model = sort_model.clone();
        let active_source_key = active_source_key.clone();
        let playback_session = playback_session.clone();
        let shuffle = hb.shuffle_button.clone();
        let column_view_c = column_view.clone();
        let playing_row = playing_row.clone();
        let playback_rt = rt_handle.clone();
        let playback_config = app_config.clone();
        let playback_source_registry = source_registry.clone();
        let playback_lastfm = lastfm_playback.clone();
        let playback_lastfm_policy = lastfm_policy.clone();
        let playback_progress = playback_progress.clone();
        let playback_notices = playback_notices.clone();
        let playback_admission = library_commands.clone();

        hb.play_button.connect_clicked(move |_| {
            if !playback_admission.is_open() {
                return;
            }
            toggle_or_start(
                &PlaybackContext {
                    model: sort_model.clone(),
                    active_source_key: active_source_key.clone(),
                    active_output: active_output.clone(),
                    album_art: album_art.clone(),
                    title_label: title_label.clone(),
                    artist_label: artist_label.clone(),
                    media_ctrl: media_ctrl.clone(),
                    session: playback_session.clone(),
                    app_config: playback_config.clone(),
                    rt_handle: playback_rt.clone(),
                    column_view: column_view_c.clone(),
                    playing_row: playing_row.clone(),
                    source_registry: playback_source_registry.clone(),
                    lastfm_playback: playback_lastfm.clone(),
                    lastfm_policy: playback_lastfm_policy.clone(),
                    progress: playback_progress.clone(),
                    notices: playback_notices.clone(),
                },
                shuffle.is_active(),
            );
        });
    }

    // ── Persist repeat/shuffle on change ────────────────────────────
    {
        let mode = hb.repeat_mode.clone();
        hb.repeat_button.connect_clicked(move |_| {
            save_repeat_mode(mode.get());
        });
    }
    {
        let playback_session = playback_session.clone();
        hb.shuffle_button.connect_toggled(move |btn| {
            playback_session.borrow_mut().reset_shuffle_navigation();
            save_shuffle(btn.is_active());
        });
    }

    // ── Wire output selector row-click handler ──────────────────────
    {
        super::output_switch::setup_output_selector(
            &hb.output_list,
            &hb.output_button,
            &active_output,
            &parked_local,
            &active_output_target,
            &playback_session,
            clear_playback_ui.clone(),
            &event_sender,
            &hb.volume_scale,
            &rt_handle,
            &source_registry,
            &lastfm_playback,
            &app_config,
        );
    }

    // ── Wire volume scale ───────────────────────────────────────────
    // Throttled (trailing): a slider drag emits a burst of value-changed
    // signals, and for MPD/Chromecast outputs each set_volume spawns a
    // worker thread + connection. Collapse the burst to ~one command per
    // window; the final value always lands within the window.
    {
        let active_output = active_output.clone();
        let volume_admission = library_commands.clone();
        let pending: Rc<Cell<Option<f64>>> = Rc::new(Cell::new(None));
        let scheduled = Rc::new(Cell::new(false));
        hb.volume_adj.connect_value_changed(move |adj| {
            if !volume_admission.is_open() {
                pending.set(None);
                return;
            }
            pending.set(Some(adj.value()));
            if scheduled.replace(true) {
                return;
            }
            let active_output = active_output.clone();
            let volume_admission = volume_admission.clone();
            let pending = pending.clone();
            let scheduled = scheduled.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(60), move || {
                scheduled.set(false);
                if !volume_admission.is_open() {
                    pending.set(None);
                    return;
                }
                if let Some(v) = pending.take() {
                    active_output.borrow_mut().set_volume(v);
                }
            });
        });
    }

    // ── Wire progress scrubber (seek on user interaction) ───────────
    // Same trailing-throttle as the volume slider, and skip programmatic
    // position-poll updates (guarded by `seeking`) so they never seek.
    {
        let active_output = active_output.clone();
        let playback_session = playback_session.clone();
        let seeking = seeking.clone();
        let playback_lastfm = lastfm_playback.clone();
        let playback_admission = library_commands.clone();
        let pending: Rc<Cell<Option<(PlayerEventGeneration, u64)>>> = Rc::new(Cell::new(None));
        let scheduled = Rc::new(Cell::new(false));
        hb.progress_adj.connect_value_changed(move |adj| {
            if seeking.get() || !playback_admission.is_open() {
                return;
            }
            super::open_files::invalidate_admission();
            pending.set(Some((
                playback_session.borrow().current_event_generation(),
                adj.value() as u64,
            )));
            if scheduled.replace(true) {
                return;
            }
            let active_output = active_output.clone();
            let playback_session = playback_session.clone();
            let playback_admission = playback_admission.clone();
            let pending = pending.clone();
            let seeking = seeking.clone();
            let scheduled = scheduled.clone();
            let playback_lastfm = playback_lastfm.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(80), move || {
                scheduled.set(false);
                let intent = pending.take();
                // Re-check the guard: don't fire a stale seek if a
                // programmatic update is in progress when the timer lands.
                if seeking.get() {
                    return;
                }
                if !playback_admission.is_open() {
                    return;
                }
                let Some((generation, target_ms)) = intent else {
                    return;
                };
                let _ = seek_current_item(
                    &playback_session,
                    &active_output,
                    &playback_lastfm,
                    generation,
                    target_ms,
                );
            });
        });
    }

    // ── Persist and restore column sort ────────────────────────────
    restore_sort_state(&column_view);
    if let Some(sorter) = column_view.sorter() {
        let cv = column_view.clone();
        let active_source_key = active_source_key.clone();
        sorter.connect_changed(move |_, _| {
            // Don't persist sort state while viewing a radio station: radio
            // mode repurposes the Artist/Album columns as Country and
            // State/Province, so a station sort is not the user's music sort.
            if super::radio::is_radio_backend(&active_source_key.borrow()) {
                return;
            }
            save_sort_state(&cv);
        });
    }

    // ── Wire tracklist double-click → load track ────────────────────
    {
        let active_output = active_output.clone();
        let media_ctrl = media_ctrl.clone();
        let album_art = hb.album_art.clone();
        let title_label = hb.title_label.clone();
        let artist_label = hb.artist_label.clone();
        let sm = sort_model.clone();
        let active_source_key = active_source_key.clone();
        let playback_session = playback_session.clone();
        let cv = column_view.clone();
        let playing_row = playing_row.clone();
        let playback_rt = rt_handle.clone();
        let playback_config = app_config.clone();
        let playback_source_registry = source_registry.clone();
        let playback_lastfm = lastfm_playback.clone();
        let playback_lastfm_policy = lastfm_policy.clone();
        let playback_progress = playback_progress.clone();
        let playback_notices = playback_notices.clone();
        let playback_admission = library_commands.clone();

        column_view.connect_activate(move |_view, position| {
            if !playback_admission.is_open() {
                return;
            }
            play_track_at(
                position,
                &PlaybackContext {
                    model: sm.clone(),
                    active_source_key: active_source_key.clone(),
                    active_output: active_output.clone(),
                    album_art: album_art.clone(),
                    title_label: title_label.clone(),
                    artist_label: artist_label.clone(),
                    media_ctrl: media_ctrl.clone(),
                    session: playback_session.clone(),
                    app_config: playback_config.clone(),
                    rt_handle: playback_rt.clone(),
                    column_view: cv.clone(),
                    playing_row: playing_row.clone(),
                    source_registry: playback_source_registry.clone(),
                    lastfm_playback: playback_lastfm.clone(),
                    lastfm_policy: playback_lastfm_policy.clone(),
                    progress: playback_progress.clone(),
                    notices: playback_notices.clone(),
                },
            );
        });
    }

    // ── Wire Next button ────────────────────────────────────────────
    {
        let active_output = active_output.clone();
        let media_ctrl = media_ctrl.clone();
        let album_art = hb.album_art.clone();
        let title_label = hb.title_label.clone();
        let artist_label = hb.artist_label.clone();
        let sm = sort_model.clone();
        let active_source_key = active_source_key.clone();
        let playback_session = playback_session.clone();
        let repeat_mode = hb.repeat_mode.clone();
        let shuffle = hb.shuffle_button.clone();
        let cv = column_view.clone();
        let playing_row = playing_row.clone();
        let playback_rt = rt_handle.clone();
        let playback_config = app_config.clone();
        let playback_source_registry = source_registry.clone();
        let playback_lastfm = lastfm_playback.clone();
        let playback_lastfm_policy = lastfm_policy.clone();
        let playback_progress = playback_progress.clone();
        let playback_notices = playback_notices.clone();
        let playback_admission = library_commands.clone();

        hb.next_button.connect_clicked(move |_| {
            if !playback_admission.is_open() {
                return;
            }
            advance_track_from_user(
                &PlaybackContext {
                    model: sm.clone(),
                    active_source_key: active_source_key.clone(),
                    active_output: active_output.clone(),
                    album_art: album_art.clone(),
                    title_label: title_label.clone(),
                    artist_label: artist_label.clone(),
                    media_ctrl: media_ctrl.clone(),
                    session: playback_session.clone(),
                    app_config: playback_config.clone(),
                    rt_handle: playback_rt.clone(),
                    column_view: cv.clone(),
                    playing_row: playing_row.clone(),
                    source_registry: playback_source_registry.clone(),
                    lastfm_playback: playback_lastfm.clone(),
                    lastfm_policy: playback_lastfm_policy.clone(),
                    progress: playback_progress.clone(),
                    notices: playback_notices.clone(),
                },
                repeat_mode.get(),
                shuffle.is_active(),
            );
        });
    }

    // ── Wire Previous button ────────────────────────────────────────
    {
        let active_output = active_output.clone();
        let media_ctrl = media_ctrl.clone();
        let album_art = hb.album_art.clone();
        let title_label = hb.title_label.clone();
        let artist_label = hb.artist_label.clone();
        let sm = sort_model.clone();
        let active_source_key = active_source_key.clone();
        let playback_session = playback_session.clone();
        let repeat_mode = hb.repeat_mode.clone();
        let shuffle = hb.shuffle_button.clone();
        let cv = column_view.clone();
        let playing_row = playing_row.clone();
        let playback_rt = rt_handle.clone();
        let playback_config = app_config.clone();
        let playback_source_registry = source_registry.clone();
        let playback_lastfm = lastfm_playback.clone();
        let playback_lastfm_policy = lastfm_policy.clone();
        let playback_progress = playback_progress.clone();
        let playback_notices = playback_notices.clone();
        let playback_admission = library_commands.clone();

        hb.prev_button.connect_clicked(move |_| {
            if !playback_admission.is_open() {
                return;
            }
            previous_or_restart_from_user(
                &PlaybackContext {
                    model: sm.clone(),
                    active_source_key: active_source_key.clone(),
                    active_output: active_output.clone(),
                    album_art: album_art.clone(),
                    title_label: title_label.clone(),
                    artist_label: artist_label.clone(),
                    media_ctrl: media_ctrl.clone(),
                    session: playback_session.clone(),
                    app_config: playback_config.clone(),
                    rt_handle: playback_rt.clone(),
                    column_view: cv.clone(),
                    playing_row: playing_row.clone(),
                    source_registry: playback_source_registry.clone(),
                    lastfm_playback: playback_lastfm.clone(),
                    lastfm_policy: playback_lastfm_policy.clone(),
                    progress: playback_progress.clone(),
                    notices: playback_notices.clone(),
                },
                repeat_mode.get(),
                shuffle.is_active(),
            );
        });
    }

    // ── Receive PlayerEvents on GTK main thread ─────────────────────
    {
        let play_btn = hb.play_button.clone();
        let repeat_mode = hb.repeat_mode.clone();
        let shuffle = hb.shuffle_button.clone();
        let media_ctrl = media_ctrl.clone();
        let active_output = active_output.clone();
        let playback_session = playback_session.clone();
        let buffering_tracker = buffering_tracker.clone();
        let clear_playback_ui = clear_playback_ui.clone();
        let playback_source_registry = source_registry.clone();
        let playback_lastfm = lastfm_playback.clone();
        let playback_progress = playback_progress.clone();
        let playback_notices = playback_notices.clone();
        let playback_history_commands = library_commands.clone();
        let playback_shutdown_started = shutdown_started.clone();
        let ctx = PlaybackContext {
            model: sort_model.clone(),
            active_source_key: active_source_key.clone(),
            active_output: active_output.clone(),
            album_art: hb.album_art.clone(),
            title_label: hb.title_label.clone(),
            artist_label: hb.artist_label.clone(),
            media_ctrl: media_ctrl.clone(),
            session: playback_session.clone(),
            app_config: app_config.clone(),
            rt_handle: rt_handle.clone(),
            column_view: column_view.clone(),
            playing_row: playing_row.clone(),
            source_registry: playback_source_registry.clone(),
            lastfm_playback: playback_lastfm.clone(),
            lastfm_policy: lastfm_policy.clone(),
            progress: playback_progress.clone(),
            notices: playback_notices.clone(),
        };

        // Pre-build a spinner widget for the buffering state.
        let buffering_spinner = gtk::Spinner::builder()
            .spinning(true)
            .width_request(16)
            .height_request(16)
            .build();

        // Debounce: only show the spinner if buffering persists for
        // longer than this threshold.  Increased from 100 ms to 300 ms
        // to prevent sub-100 ms blinking on fast-loading local files.
        const BUFFERING_DELAY_MS: u32 = 300;
        glib::MainContext::default().spawn_local(async move {
            while let Ok(event) = player_rx.recv().await {
                if playback_shutdown_started.get() {
                    break;
                }
                let event_generation = event.generation();
                if !playback_session
                    .borrow()
                    .accepts_event_generation(event_generation)
                {
                    tracing::debug!(?event_generation, "Ignoring stale player event");
                    continue;
                }

                // Account before EOS repeat/advance or error recovery mutates
                // the occurrence. The session returns a qualified credit
                // candidate; the one-shot latch commits only when the bounded
                // FIFO admits the durable command. An overload retains the
                // credit inside the session so the next qualifying sample
                // re-earns it; an explicit shutdown close drops it quietly
                // because the FIFO has already been drained.
                let history_credit = observe_player_event_before_history(
                    || {
                        let _ = playback_lastfm.observe_event(&event);
                    },
                    || playback_session.borrow_mut().observe_history_event(&event),
                );
                admit_history_credit(
                    &playback_history_commands,
                    &playback_session,
                    history_credit,
                    Utc::now().timestamp_millis(),
                );
                match event {
                    PlayerEvent::StateChanged { state, .. } => {
                        match state {
                            PlayerState::Buffering => {
                                let generation = buffering_tracker.begin();
                                // Schedule the spinner after a short
                                // delay — if Playing arrives first the
                                // generation will have changed and the
                                // callback becomes a no-op.
                                let btn = play_btn.clone();
                                let spinner = buffering_spinner.clone();
                                let tracker = buffering_tracker.clone();
                                let session = playback_session.clone();
                                glib::timeout_add_local_once(
                                    Duration::from_millis(BUFFERING_DELAY_MS as u64),
                                    move || {
                                        if tracker.is_current(generation)
                                            && session
                                                .borrow()
                                                .accepts_event_generation(event_generation)
                                        {
                                            btn.set_child(Some(&spinner));
                                        }
                                    },
                                );
                            }
                            PlayerState::Playing => {
                                buffering_tracker.invalidate();
                                header_bar::show_play_button_state(&play_btn, true);
                            }
                            _ => {
                                buffering_tracker.invalidate();
                                // Stopped or Paused.
                                header_bar::show_play_button_state(&play_btn, false);
                            }
                        }
                        ctx.playing_row.show_state(state);

                        if let Some(ref mut ctrl) = *media_ctrl.borrow_mut() {
                            match state {
                                PlayerState::Playing => ctrl.update_playback(true),
                                PlayerState::Paused | PlayerState::Stopped => {
                                    ctrl.update_playback(false);
                                }
                                // OS media APIs do not expose Buffering. Keep
                                // the optimistic Playing state published when
                                // the session load was accepted.
                                PlayerState::Buffering => {}
                            }
                        }
                    }

                    PlayerEvent::PositionChanged {
                        position_ms,
                        duration_ms,
                        ..
                    } => {
                        // If we receive a position tick while still in
                        // the buffering state, audio is actually playing
                        // — clear the spinner definitively.  This is the
                        // sure-fire fix for remote streams where GStreamer
                        // never sends a clean Playing state change after
                        // buffering completes.
                        if buffering_tracker.is_buffering() {
                            buffering_tracker.invalidate();
                            header_bar::show_play_button_state(&play_btn, true);

                            if let Some(ref mut ctrl) = *media_ctrl.borrow_mut() {
                                ctrl.update_playback(true);
                            }
                        }

                        // Moving past the start is proof the item plays, so
                        // earlier failed loads no longer count toward giving
                        // up on skipping.
                        if position_ms > 0 {
                            playback_session.borrow_mut().reset_load_failures();
                        }

                        // Outputs report 0 when they cannot measure the
                        // stream (common for transcoded remote streams); the
                        // catalogue's duration then stands in, and only an
                        // item with neither is shown as live.
                        let catalogue_ms = playback_session.borrow().current_duration_ms();
                        let duration_ms = display_duration_ms(duration_ms, catalogue_ms);
                        playback_progress.show(position_ms, duration_ms);
                        if let Some(ctrl) = media_ctrl.borrow().as_ref() {
                            ctrl.update_timeline(position_ms, duration_ms);
                        }
                    }

                    PlayerEvent::TrackEnded { .. } => {
                        buffering_tracker.invalidate();
                        play_btn.set_child(Option::<&gtk::Widget>::None);
                        let mode = repeat_mode.get();

                        // Last delivery chance before the transition retires
                        // the occurrence: a play qualified at EOS and refused
                        // during overload has no later sample to re-earn
                        // through once this branch replays, advances, or
                        // clears.
                        retry_pending_history_credit_before_transition(
                            &playback_history_commands,
                            &playback_session,
                        );

                        // Repeat-one: replay the same track.
                        if mode == RepeatMode::One && replay_current(&ctx) {
                            continue;
                        }

                        // Auto-advance (shuffle-aware).
                        let advanced = advance_track(&ctx, mode, shuffle.is_active());

                        if !advanced {
                            // End of playlist — invalidate the event generation
                            // before stopping the output. This also revokes a
                            // receiver-facing local-file lease after natural
                            // completion; any synchronous Stopped event is
                            // already stale.
                            let external_source = playback_session
                                .borrow()
                                .external_source_for_terminal(event_generation, false);
                            if external_source.is_some() {
                                super::open_files::invalidate_admission();
                            }
                            retire_terminal_playback_in_order(
                                || playback_session.borrow_mut().clear(),
                                || {
                                    let _ = playback_lastfm.retire(
                                        crate::lastfm::playback_coordinator::LastFmPlaybackRetirement::QueueAbandoned,
                                    );
                                },
                                || active_output.borrow().stop(),
                                || {
                                    if let Some(source_id) = external_source {
                                        let _ = playback_source_registry.retire_external(source_id);
                                    }
                                },
                            );
                            clear_playback_ui();
                        }
                    }

                    PlayerEvent::Error { message, .. } => {
                        tracing::error!(error = %message, "Player error");
                        // Outputs reduce every failure to a fixed category or
                        // fixed actionable string before it can reach a
                        // player event — never server text, a URL, or a
                        // credential — so the message is safe to display
                        // verbatim.
                        let external_source = playback_session
                            .borrow()
                            .external_source_for_terminal(event_generation, false);
                        if let PlaybackErrorDisposition::RetireExternal {
                            source_id,
                            retirement,
                        } = playback_error_disposition(external_source)
                        {
                            playback_notices.show(&message);
                            super::open_files::invalidate_admission();
                            retire_terminal_playback_in_order(
                                || playback_session.borrow_mut().clear(),
                                || {
                                    let _ = playback_lastfm.retire(retirement);
                                },
                                || active_output.borrow().stop(),
                                || {
                                    let _ = playback_source_registry.retire_external(source_id);
                                },
                            );
                            clear_playback_ui();
                            continue;
                        }
                        // A protected or exact-local resolver has already
                        // handed media to the output at this point. If that
                        // load fails, keep the queue item but force the next
                        // Play through a new resolution instead of calling
                        // `play()` on an output that may never have accepted
                        // media.
                        if playback_session
                            .borrow_mut()
                            .mark_resolved_load_failed(event_generation)
                        {
                            active_output.borrow().stop();
                        }
                        // On error, restore the play icon (stop the spinner
                        // if we were buffering).
                        buffering_tracker.invalidate();
                        header_bar::show_play_button_state(&play_btn, false);
                        // The failed item no longer plays; a skip to the
                        // next one marks that one instead.
                        ctx.playing_row.show_state(PlayerState::Stopped);
                        if let Some(ref mut ctrl) = *media_ctrl.borrow_mut() {
                            ctrl.update_playback(false);
                        }
                        recover_from_failed_load(&ctx, LoadFailure::Output(message));
                    }
                }
            }
        });
    }

    // ── Apply persisted preferences (column visibility, order, browser) ─
    {
        let cfg = app_config.borrow();
        preferences::apply_column_visibility(&column_view, &cfg.visible_columns);
        preferences::apply_column_order(&column_view, &cfg.column_order);
        preferences::update_browser_visibility(&browser_widget, &cfg.browser_views);
    }
    // Column widths: the saved ones now, and each one the user drags later.
    {
        let source_key = active_source_key.clone();
        column_widths.persist(
            app_config.clone(),
            config_saves.clone(),
            Rc::new(move || {
                source_key
                    .try_borrow()
                    .ok()
                    .map(|key| super::radio::is_radio_backend(&key))
            }),
        );
    }

    // ── Persist column order on drag-and-drop reorder ────────────────
    // GTK commits a header drag in two synchronous steps — the dragged
    // column is removed from the model and then re-inserted at its drop
    // position — and the columns model emits `items-changed` for each.
    // Saving on the first emission would write a truncated order that is
    // missing the column still in flight (issue #208). Defer the save to
    // an idle callback so it always observes the stable post-drag column
    // list, and coalesce the two emissions into one disk write.
    {
        let config = app_config.clone();
        let cv = column_view.clone();
        let active_source_key = active_source_key.clone();
        let save_queued = Rc::new(Cell::new(false));
        column_view
            .columns()
            .connect_items_changed(move |_list, _pos, _removed, _added| {
                // Coalesce the remove + insert pair of a drag commit (and
                // any burst of programmatic moves) into a single save.
                if save_queued.replace(true) {
                    return;
                }
                let config = config.clone();
                let cv = cv.clone();
                let active_source_key = active_source_key.clone();
                let save_queued = save_queued.clone();
                glib::idle_add_local_once(move || {
                    save_queued.set(false);
                    // Skip persistence while in radio mode, which
                    // repurposes and hides columns; the saved order is the
                    // music layout.
                    if super::radio::is_radio_backend(&active_source_key.borrow()) {
                        return;
                    }
                    let order = preferences::read_column_order(&cv);
                    if !order.is_empty() {
                        let mut cfg = config.borrow_mut();
                        cfg.column_order = order;
                        preferences::save_config(&cfg);
                    }
                });
            });
    }

    // ── "Open With" pending-files action ────────────────────────────
    //
    // The OS file-open handler in main.rs queues paths in
    // `super::open_files`.  We expose a stateless application-level
    // GAction `app.play-pending-files` that drains the queue and plays
    // the file(s) on the active output.  The action is registered on
    // the GApplication (not the window) so the file-open handler can
    // look it up via `app.lookup_action`.
    {
        let active_output = active_output.clone();
        let media_ctrl = media_ctrl.clone();
        let album_art = hb.album_art.clone();
        let title_label = hb.title_label.clone();
        let artist_label = hb.artist_label.clone();
        let sm = sort_model.clone();
        let active_source_key = active_source_key.clone();
        let playback_session = playback_session.clone();
        let cv = column_view.clone();
        let playing_row = playing_row.clone();
        let playback_rt = rt_handle.clone();
        let playback_config = app_config.clone();
        let playback_source_registry = source_registry.clone();
        let playback_lastfm = lastfm_playback.clone();
        let playback_lastfm_policy = lastfm_policy.clone();
        let playback_progress = playback_progress.clone();
        let playback_notices = playback_notices.clone();
        let playback_admission = library_commands.clone();
        let open_toasts = toast_overlay.clone();

        // A launch or open that reaches a window whose close drain has started
        // is refused visibly: this process cannot build a second window.
        let closing_notice = gtk::gio::SimpleAction::new("closing-notice", None);
        {
            let admission = library_commands.clone();
            let toasts = toast_overlay.clone();
            closing_notice.connect_activate(move |_, _| {
                if !admission.is_open() {
                    show_closing_notice(&toasts);
                }
            });
        }
        app.add_action(&closing_notice);

        let play_pending = gtk::gio::SimpleAction::new("play-pending-files", None);
        play_pending.connect_activate(move |_, _| {
            if !playback_admission.is_open() {
                super::open_files::invalidate_admission();
                let _ = super::open_files::drain();
                let _ = super::open_files::take_unsupported_location();
                show_closing_notice(&open_toasts);
                return;
            }
            if super::open_files::take_unsupported_location() {
                open_toasts.add_toast(adw::Toast::new(&rust_i18n::t!(
                    "errors.open_files.unsupported_location"
                )));
            }
            let delivery = super::open_files::drain();
            if delivery.is_empty() {
                return;
            }

            let generation = delivery.generation();
            let registry = playback_source_registry.clone();
            let admission = playback_rt.spawn_blocking(move || {
                super::open_files::admit_first_accepted_audio(delivery, registry)
            });

            let active_output = active_output.clone();
            let media_ctrl = media_ctrl.clone();
            let album_art = album_art.clone();
            let title_label = title_label.clone();
            let artist_label = artist_label.clone();
            let sm = sm.clone();
            let active_source_key = active_source_key.clone();
            let playback_session = playback_session.clone();
            let cv = cv.clone();
            let playing_row = playing_row.clone();
            let playback_rt = playback_rt.clone();
            let playback_config = playback_config.clone();
            let playback_source_registry = playback_source_registry.clone();
            let playback_lastfm = playback_lastfm.clone();
            let playback_lastfm_policy = playback_lastfm_policy.clone();
            let playback_progress = playback_progress.clone();
            let playback_notices = playback_notices.clone();
            let playback_admission = playback_admission.clone();
            glib::MainContext::default().spawn_local(async move {
                match admission.await {
                    Ok(Some(pending))
                        if playback_admission.is_open()
                            && super::open_files::is_current(generation) =>
                    {
                        let ctx = super::playback::PlaybackContext {
                            model: sm,
                            active_source_key,
                            active_output,
                            album_art,
                            title_label,
                            artist_label,
                            media_ctrl,
                            session: playback_session,
                            app_config: playback_config,
                            rt_handle: playback_rt,
                            column_view: cv,
                            playing_row,
                            source_registry: playback_source_registry,
                            lastfm_playback: playback_lastfm,
                            lastfm_policy: playback_lastfm_policy,
                            progress: playback_progress,
                            notices: playback_notices,
                        };
                        if super::playback::play_external_session(pending.session(), &ctx) {
                            pending.commit();
                        }
                    }
                    Ok(Some(_) | None) => {}
                    Err(_) => {
                        // The worker owns no log-safe path or backend detail.
                        warn!("External media admission worker stopped unexpectedly");
                    }
                }
            });
        });
        app.add_action(&play_pending);

        // Drain any paths that arrived before the window was built
        // (the typical case on first-launch Open With).
        play_pending.activate(None);
    }

    // ── Wire preferences action to the window ────────────────────────
    {
        let win = window.clone();
        let layout = preferences::LayoutTargets {
            column_view: column_view.clone(),
            column_widths: column_widths.clone(),
            browser_box: browser_widget.clone(),
            active_source_key: active_source_key.clone(),
        };
        let bw = browser_widget.clone();
        let cfg = app_config.clone();
        let saves = config_saves.clone();
        let bs = browser_state.clone();
        let master_for_pref = master_tracks.clone();
        let lastfm_settings = lastfm_settings.clone();
        let prefs_background = background.clone();
        let prefs_action = gtk::gio::SimpleAction::new("show-preferences", None);
        prefs_action.connect_activate(move |_, _| {
            let bw_for_aa = bw.clone();
            let bs_for_aa = bs.clone();
            let master_for_aa = master_for_pref.clone();
            let on_aa_change: std::rc::Rc<dyn Fn(bool)> = std::rc::Rc::new(move |enabled: bool| {
                // Reset the browser snapshot so the album-artist
                // grouping change takes effect against the latest
                // library state, not just whatever was loaded when
                // the browser was first built. The grouping change
                // itself re-emits the composed filter afterwards.
                let tracks = master_for_aa.borrow().clone();
                browser::reset_browser_data(&bw_for_aa, &bs_for_aa, &tracks);
                browser::set_album_artist_grouping(&bw_for_aa, &bs_for_aa, enabled);
            });
            let bw_for_art = bw.clone();
            let bs_for_art = bs.clone();
            let on_art_change: std::rc::Rc<dyn Fn(bool)> =
                std::rc::Rc::new(move |enabled: bool| {
                    // The album pane is the 3rd child of the panes
                    // box; swapping the bind factory is the only path
                    // GTK's ListView exposes for changing factory
                    // behaviour, and rebuilding the pane also drops
                    // any cached `gdk::Texture` handles from the old
                    // size.
                    browser::set_album_pane_artwork(&bw_for_art, &bs_for_art, enabled);
                });
            let bw_for_size = bw.clone();
            let bs_for_size = bs.clone();
            let on_art_size_change: std::rc::Rc<dyn Fn(preferences::AlbumArtSize)> =
                std::rc::Rc::new(move |size: preferences::AlbumArtSize| {
                    browser::set_album_pane_artwork_size(
                        &bw_for_size,
                        &bs_for_size,
                        size.pixel_size(),
                    );
                });
            let set_scan = set_scan_local_devices.clone();
            let on_scan_devices_change: std::rc::Rc<dyn Fn(bool)> =
                std::rc::Rc::new(move |enabled: bool| set_scan(enabled));
            // A build without Last.fm credentials leaves the group out.
            let lastfm_group = lastfm_settings
                .available_in_build()
                .then(|| crate::ui::lastfm_settings::build_lastfm_group(&win, &lastfm_settings));
            // Platforms without a tray (Android) leave the background group out.
            let window_groups: Vec<adw::PreferencesGroup> = super::background::preferences_group(
                &prefs_background,
                &cfg,
                &saves,
                &rust_i18n::locale(),
            )
            .into_iter()
            .chain(lastfm_group)
            .collect();
            preferences::show_preferences(
                &win,
                &layout,
                &cfg,
                &saves,
                on_aa_change,
                on_art_change,
                on_art_size_change,
                on_scan_devices_change,
                &window_groups,
            );
        });
        window.add_action(&prefs_action);
    }

    // ── Equalizer window: the header's EQ button and the main menu ───
    {
        let equalizer = Rc::new(super::equalizer_panel::EqualizerWindow::new(
            &window,
            &app_config,
            &config_saves,
            &active_output,
            &hb.equalizer_button,
        ));
        let opener = equalizer.clone();
        let equalizer_action = gtk::gio::SimpleAction::new("show-equalizer", None);
        equalizer_action.connect_activate(move |_, _| opener.present());
        window.add_action(&equalizer_action);
        // Connected to run after the output selector's own handler, once the
        // selected output has changed.
        hb.output_list
            .connect_local("row-activated", true, move |_| {
                equalizer.output_changed();
                None
            });
    }

    // ── Rescan the local library on request ──────────────────────────
    {
        let admission = library_commands.clone();
        let spinner = scan_spinner.clone();
        let rescan_action = gtk::gio::SimpleAction::new("rescan-library", None);
        rescan_action.connect_activate(move |_, _| {
            if admission
                .try_send(crate::local::engine::LibraryCommand::Rescan)
                .is_accepted()
            {
                // The scan's ScanComplete hides it again.
                spinner.set_visible(true);
                spinner.set_spinning(true);
            }
        });
        window.add_action(&rescan_action);
    }

    // ── Ctrl+F: focus browser search entry ───────────────────────────
    {
        let bw = browser_widget.clone();
        let search_action = gtk::gio::SimpleAction::new("focus-search", None);
        search_action.connect_activate(move |_, _| {
            // The browser_widget is a vertical Box: SearchEntry on top,
            // panes_box below.  Find the SearchEntry (first child).
            if let Some(first) = bw.first_child() {
                if let Some(entry) = first.downcast_ref::<gtk::SearchEntry>() {
                    bw.set_visible(true);
                    entry.grab_focus();
                }
            }
        });
        window.add_action(&search_action);
    }
    app.set_accels_for_action("win.focus-search", &["<primary>f"]);

    // ── Ctrl+J: jump to the playing track ────────────────────────────
    {
        let session = playback_session.clone();
        let model = sort_model.clone();
        let source_key = active_source_key.clone();
        let view = column_view.clone();
        let jump_action = gtk::gio::SimpleAction::new("jump-to-playing", None);
        jump_action.connect_activate(move |_, _| {
            super::playback::jump_to_playing(&session, &model, &source_key, &view);
        });
        window.add_action(&jump_action);
    }
    app.set_accels_for_action("win.jump-to-playing", &["<primary>j"]);

    // ── Receive LibraryEvents on GTK main thread ─────────────────────
    setup_library_events(
        &window,
        engine_rx,
        rt_handle.clone(),
        source_registry,
        track_store,
        status_label,
        master_tracks,
        source_tracks,
        active_source_key,
        source_navigation,
        &browser_widget,
        browser_state,
        &column_view,
        sidebar_store_for_events,
        sidebar_sel_for_events,
        playlist_sidebar_replacing,
        scan_spinner,
        pending_connection_for_events,
        playback_session,
        root_trust_prompts,
        app_config,
        server_playlist_recovery,
        server_playlist_browser,
        shutdown_started,
        toast_overlay,
    );
}

// ═══════════════════════════════════════════════════════════════════════
// Helpers (kept in window.rs — used by multiple extracted modules)
// ═══════════════════════════════════════════════════════════════════════

/// The browser's filter callback: compose the visible rows from
/// `master_tracks` under the current genre/artist/album/folder/search
/// filter and replace the track store with them in one splice.
pub(super) fn browser_filter(
    track_store: gtk::gio::ListStore,
    status_label: gtk::Label,
    master_tracks: Rc<RefCell<Vec<TrackObject>>>,
    app_config: Rc<RefCell<preferences::AppConfig>>,
) -> browser::FilterCallback {
    Box::new(
        move |genre: Option<String>,
              artist: Option<String>,
              album: Option<String>,
              folder_prefix: Option<String>,
              search_text: String| {
            let master = master_tracks.borrow();
            let search_lower = search_text.to_lowercase();
            let use_album_artist = app_config.borrow().group_by_album_artist;
            // Folder browsing filters by filesystem prefix. The prefix is a
            // plain directory path; convert it to its canonical file:// URI
            // form once, with a trailing separator so `/a/b` cannot match
            // `/a/bc` (a track directly in `/a/b` also ends with `/file`).
            let folder_uri_prefix: Option<String> = folder_prefix
                .as_ref()
                .and_then(|p| url::Url::from_file_path(p).ok())
                .map(|u| {
                    let mut text = u.to_string();
                    if !text.ends_with('/') {
                        text.push('/');
                    }
                    text
                });
            let filtered: Vec<TrackObject> = master
                .iter()
                .filter(|t| {
                    if let Some(ref prefix) = folder_uri_prefix {
                        if !t.uri().starts_with(prefix.as_str()) {
                            return false;
                        }
                    }
                    if let Some(ref g) = genre {
                        if &t.genre() != g {
                            return false;
                        }
                    }
                    if let Some(ref a) = artist {
                        // When album-artist grouping is on, match against
                        // the album-artist tag (falling back to track artist
                        // for tracks that lack one), so selecting an album
                        // artist returns every track on that artist's albums
                        // even on compilation discs.
                        let track_aa = t.album_artist();
                        let key = if use_album_artist && !track_aa.is_empty() {
                            track_aa
                        } else {
                            t.artist()
                        };
                        if &key != a {
                            return false;
                        }
                    }
                    if let Some(ref al) = album {
                        if &t.album() != al {
                            return false;
                        }
                    }
                    // Text search filter — match across title, artist, album, genre.
                    if !search_lower.is_empty() {
                        let matches = t.title().to_lowercase().contains(&search_lower)
                            || t.artist().to_lowercase().contains(&search_lower)
                            || t.album().to_lowercase().contains(&search_lower)
                            || t.genre().to_lowercase().contains(&search_lower);
                        if !matches {
                            return false;
                        }
                    }
                    true
                })
                // Clone bumps the GObject refcount, so the same instance may
                // live in both `master_tracks` and the store.
                .cloned()
                .collect();

            // Replace the whole store in a single splice. This emits one
            // `items-changed` signal instead of N appends and keeps the rows'
            // identity. Playback navigation uses its own immutable queue and
            // is deliberately unaffected by this view mutation.
            track_store.splice(0, track_store.n_items(), &filtered);
            tracklist::update_status(&status_label, &filtered);
        },
    )
}

/// Replace the visible tracklist, browser, and master track list with a
/// new set of tracks (e.g., when switching sidebar sources).
pub fn display_tracks(
    objects: &[TrackObject],
    track_store: &gtk::gio::ListStore,
    master_tracks: &RefCell<Vec<TrackObject>>,
    browser_widget: &gtk::Box,
    browser_state: &browser::BrowserState,
    status_label: &gtk::Label,
    column_view: &gtk::ColumnView,
) {
    // Use splice() to replace all items in a single operation.
    // This emits one `items-changed` signal instead of N individual
    // signals, which is dramatically faster for large libraries
    // (thousands of tracks) and prevents multi-second UI freezes.
    track_store.splice(0, track_store.n_items(), objects);

    tracklist::update_status(status_label, objects);
    // Source replacement: reset every browser filter axis so the panes
    // and the evaluated filter agree on "All" (issue #250). No emit —
    // the splice above already installed the full unfiltered set.
    browser::reset_browser_data(browser_widget, browser_state, objects);
    // A source switch resets the folder pane: only the local library
    // carries browsable filesystem roots (the explicit omission policy).
    // The local-display paths re-attach the model right after this call.
    browser::clear_folder_model(browser_state);
    *master_tracks.borrow_mut() = objects.to_vec();
    // GTK rejects scrolling to a row that does not exist.
    if track_store.n_items() > 0 {
        column_view.scroll_to(0, None, gtk::ListScrollFlags::NONE, None);
    }
}

/// Replace the rows of the source that is already on screen (a same-source
/// refresh), unlike [`display_tracks`], which starts a new view.
///
/// Browser selections that still exist and the search text survive, and the
/// browser's filter emit replaces the visible rows in one splice, which keeps
/// the list's scroll position.
pub(super) fn refresh_displayed_tracks(
    objects: &[TrackObject],
    master_tracks: &RefCell<Vec<TrackObject>>,
    browser_widget: &gtk::Box,
    browser_state: &browser::BrowserState,
) {
    *master_tracks.borrow_mut() = objects.to_vec();
    browser::refresh_browser_data(browser_widget, browser_state, objects);
}

/// Publish a committed full-library snapshot exactly as the
/// `LibraryEvent::FullSync` arm does: convert the authoritative rows,
/// refresh playlist and playback-queue state, store the per-source
/// projection, and — when local is the active source — synchronously
/// refresh the library on screen, keeping the user's browser filters,
/// search, folder location and scroll position.
///
/// Extracted verbatim from the event loop so the responsiveness benchmark
/// times the same unit production runs — conversion through folder-model
/// rebuild, everything the main loop blocks on during a FullSync — instead
/// of a display-only slice of it.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_full_sync_publication(
    tracks: &[crate::architecture::models::Track],
    active_source_key: &Rc<RefCell<String>>,
    playback_session: &Rc<RefCell<PlaybackSession>>,
    source_tracks: &Rc<RefCell<HashMap<String, Vec<TrackObject>>>>,
    master_tracks: &Rc<RefCell<Vec<TrackObject>>>,
    browser_widget: &gtk::Box,
    browser_state: &browser::BrowserState,
    app_config: &Rc<RefCell<preferences::AppConfig>>,
) {
    let objects: Vec<TrackObject> = tracks.iter().map(arch_track_to_object).collect();

    refresh_active_playlist_uris(active_source_key, master_tracks, &objects);

    // A bulk change — a renamed album, a reconciliation — can
    // move the files behind tracks the queue is holding. The
    // queue owns identities, not rows, so it re-resolves them
    // from the snapshot rather than being rebuilt from the view.
    refresh_playback_queue(playback_session, &objects);

    // Store per-source.
    source_tracks
        .borrow_mut()
        .insert("local".to_string(), objects.clone());

    // Local on screen is republished in place: a same-source refresh, not a
    // source switch, so nothing the user set up in the view is reset.
    if *active_source_key.borrow() == "local" {
        let (folder_model, _) = build_folder_model(app_config, browser_state, &objects);
        *master_tracks.borrow_mut() = objects.clone();
        browser::resync_browser_data(browser_widget, browser_state, &objects, folder_model);
    }
}

/// Display the built-in local-library projection and restore its filesystem
/// folder model after [`display_tracks`] clears source-specific browsing state.
/// Every full local display goes through this helper so returning from a
/// playlist, radio, or remote source cannot leave the folder pane detached.
#[allow(clippy::too_many_arguments)]
pub(super) fn display_local_tracks(
    objects: &[TrackObject],
    track_store: &gtk::gio::ListStore,
    master_tracks: &RefCell<Vec<TrackObject>>,
    browser_widget: &gtk::Box,
    browser_state: &browser::BrowserState,
    status_label: &gtk::Label,
    column_view: &gtk::ColumnView,
    app_config: &Rc<RefCell<preferences::AppConfig>>,
) {
    display_tracks(
        objects,
        track_store,
        master_tracks,
        browser_widget,
        browser_state,
        status_label,
        column_view,
    );
    let (folder_model, _) = build_folder_model(app_config, browser_state, objects);
    browser::attach_folder_model(browser_state, folder_model);
}

/// Re-resolve queued library items from committed library state.
///
/// The playback queue is an immutable snapshot of identities, so it survives
/// sorting, filtering, and navigation — but a filesystem rename changes where a
/// track lives without changing which track it is. Only the library can say
/// where it moved to, and only the queue knows it is still holding it.
fn refresh_playback_queue(session: &Rc<RefCell<PlaybackSession>>, objects: &[TrackObject]) {
    let updates = {
        let session = session.borrow();
        let queue_ids = session.library_track_ids();
        if queue_ids.is_empty() {
            return;
        }

        // FullSync can contain tens of thousands of tracks. Scan the snapshot,
        // but clone refresh metadata only for the usually small set the queue
        // owns.
        let mut updates = HashMap::with_capacity(queue_ids.len());
        for track in objects {
            let Ok(track_id) = crate::architecture::TrackId::new(track.track_id()) else {
                continue;
            };
            if queue_ids.contains(&track_id) {
                updates.insert(track_id, QueueTrackRefresh::from_track(track));
            }
        }
        updates
    };
    if updates.is_empty() {
        return;
    }

    let refreshed = session.borrow_mut().refresh_library_tracks(&updates);
    if refreshed > 0 {
        info!(
            refreshed,
            "Re-resolved playback queue items after library change"
        );
    }
}

/// Retarget the rows of an already-open playlist after committed local changes.
/// The visible store and `master_tracks` share these GObject instances, so an
/// in-place URI overlay is immediately used by the next click without changing
/// playlist order, duplicates, or selection identity.
fn refresh_active_playlist_uris(
    active_source_key: &Rc<RefCell<String>>,
    master_tracks: &Rc<RefCell<Vec<TrackObject>>>,
    committed_local_rows: &[TrackObject],
) {
    if !active_source_key
        .borrow()
        .starts_with(PLAYLIST_SOURCE_PREFIX)
    {
        return;
    }

    let rows = master_tracks.borrow();
    let refreshed = refresh_projected_library_uris(&rows, committed_local_rows);
    if refreshed > 0 {
        info!(refreshed, "Refreshed active playlist paths");
    }
}

/// Replace one already-known local row by exact stable identity.
///
/// Committed metadata events are updates, never discovery. Refusing to append
/// a missing row prevents a delayed event from resurrecting a track that a
/// newer library event already removed. URI equality is deliberately
/// irrelevant: paths can move, and a remote source can expose the same URI.
fn replace_existing_local_track(rows: &mut [TrackObject], replacement: &TrackObject) -> bool {
    let track_id = replacement.track_id();
    if track_id.is_empty() {
        return false;
    }
    let Some(index) = rows.iter().position(|row| row.track_id() == track_id) else {
        return false;
    };
    rows[index] = replacement.clone();
    true
}

/// Pure GTK-side acceptance state for the authoritative sidebar stream.
///
/// A full snapshot replaces the prior projection only when its durable
/// revision is strictly newer. This makes delayed delivery harmless without
/// inventing optimistic rollback patches in GTK.
#[derive(Debug, Default)]
struct PlaylistSidebarUiReducer {
    last_revision: Option<PlaylistSidebarRevision>,
    entries: Vec<PlaylistSidebarEntry>,
    available: bool,
}

impl PlaylistSidebarUiReducer {
    fn apply(&mut self, snapshot: PlaylistSidebarSnapshot) -> bool {
        let revision = snapshot.revision();
        if self
            .last_revision
            .is_some_and(|last_revision| revision <= last_revision)
        {
            return false;
        }

        self.last_revision = Some(revision);
        match snapshot.into_state() {
            PlaylistSidebarState::Ready(entries) => {
                self.entries = entries;
                self.available = true;
            }
            PlaylistSidebarState::Unavailable => {
                self.entries.clear();
                self.available = false;
            }
        }
        true
    }

    fn entries(&self) -> &[PlaylistSidebarEntry] {
        &self.entries
    }

    #[cfg(test)]
    fn revision(&self) -> Option<PlaylistSidebarRevision> {
        self.last_revision
    }

    fn is_available(&self) -> bool {
        self.available
    }

    fn contains(&self, playlist_id: &str) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.playlist_id() == playlist_id)
    }

    fn requires_active_fallback(&self, active_playlist_id: Option<&str>) -> bool {
        active_playlist_id.is_some_and(|playlist_id| !self.contains(playlist_id))
    }
}

/// Retire the playlist projections `change` can make stale and reload the
/// active playlist in place when it is one of them.
///
/// The reload is a same-source refresh: the rows on screen stay until the
/// replacement arrives, so the browser filters, search text and scroll
/// position survive. Keeping them actionable meanwhile is safe because
/// playlist edits re-validate exact occurrence IDs and remote rows carry a
/// catalogue guard, so a stale row fails closed.
#[allow(clippy::too_many_arguments)]
fn invalidate_playlist_projections(
    change: PlaylistChange,
    rt_handle: &tokio::runtime::Handle,
    source_registry: &crate::source_registry::SourceRegistry,
    sidebar_store: &gtk::gio::ListStore,
    source_navigation: &Rc<RefCell<SourceNavigation>>,
    source_tracks: &Rc<RefCell<HashMap<String, Vec<TrackObject>>>>,
    active_source_key: &Rc<RefCell<String>>,
    track_store: &gtk::gio::ListStore,
    master_tracks: &Rc<RefCell<Vec<TrackObject>>>,
    browser_widget: &gtk::Box,
    browser_state: &browser::BrowserState,
    status_label: &gtk::Label,
    column_view: &gtk::ColumnView,
) {
    let active_key = active_source_key.borrow().clone();
    let Some(playlist_id) = retire_stale_playlist_projections(
        change,
        sidebar_store,
        source_navigation,
        source_tracks,
        &active_key,
    ) else {
        return;
    };

    // During remote authentication, visible source and latest navigation
    // intent intentionally differ. Background playlist maintenance must not
    // supersede that newer intent.
    if source_navigation.borrow().is_key(&active_key) {
        let request = source_navigation.borrow_mut().select(active_key);
        super::source_connect::load_playlist_source(
            rt_handle.clone(),
            source_registry.clone(),
            sidebar_store.clone(),
            playlist_id,
            request,
            PlaylistPublication::Refresh,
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
    }
}

/// Retire every sidebar playlist projection `change` can make stale — its
/// navigation generation first, so a query that read pre-commit rows cannot
/// publish them afterwards, then its cached rows — and return the active
/// playlist's ID when it is one of them. Other projections keep their cache
/// and any load in flight.
pub(super) fn retire_stale_playlist_projections(
    change: PlaylistChange,
    sidebar_store: &gtk::gio::ListStore,
    source_navigation: &RefCell<SourceNavigation>,
    source_tracks: &RefCell<HashMap<String, Vec<TrackObject>>>,
    active_key: &str,
) -> Option<String> {
    let mut stale_active = None;
    for position in 0..sidebar_store.n_items() {
        let Some(source) = sidebar_store.item(position).and_downcast::<SourceObject>() else {
            continue;
        };
        if !change.affects(&source) {
            continue;
        }
        let playlist_id = source.playlist_id();
        let key = format!("{PLAYLIST_SOURCE_PREFIX}{playlist_id}");
        source_navigation.borrow_mut().invalidate_key(&key);
        source_tracks.borrow_mut().remove(&key);
        if key == active_key {
            stale_active = Some(playlist_id);
        }
    }
    stale_active
}

/// Show a committed play count and rating on every playlist row of this
/// local track — cached projections and the view on screen — keeping each
/// row's identity, position and occurrence binding.
pub(super) fn refresh_playlist_play_statistics(
    updated: &TrackObject,
    source_tracks: &RefCell<HashMap<String, Vec<TrackObject>>>,
    active_source_key: &RefCell<String>,
    master_tracks: &RefCell<Vec<TrackObject>>,
    track_store: &gtk::gio::ListStore,
) {
    let track_id = updated.track_id();
    let shows_track =
        |row: &TrackObject| shows_local_library_track(row) && row.track_id() == track_id;
    let apply = |row: &TrackObject| {
        row.set_play_count(updated.play_count());
        row.set_rating(updated.rating());
    };
    // Cached projections are not on screen: update their rows in place.
    for (_, rows) in source_tracks
        .borrow()
        .iter()
        .filter(|(key, _)| key.starts_with(PLAYLIST_SOURCE_PREFIX))
    {
        rows.iter().filter(|row| shows_track(row)).for_each(apply);
    }

    if !active_source_key
        .borrow()
        .starts_with(PLAYLIST_SOURCE_PREFIX)
    {
        return;
    }
    // On screen, the store and `master_tracks` share row objects. Each
    // matching row is replaced by an updated duplicate in both, in a single
    // splice: a different object rebinds the row's cells (and re-sorts a
    // Plays- or Rating-sorted view) without moving the list's scroll anchor.
    let mut replaced = Vec::new();
    for row in master_tracks
        .borrow_mut()
        .iter_mut()
        .filter(|row| shows_track(row))
    {
        let copy = row.duplicate();
        apply(&copy);
        replaced.push((std::mem::replace(row, copy.clone()), copy));
    }
    for (row, copy) in replaced {
        let shown_at = (0..track_store.n_items()).find(|&position| {
            track_store
                .item(position)
                .is_some_and(|item| item == *row.upcast_ref::<glib::Object>())
        });
        if let Some(position) = shown_at {
            track_store.splice(position, 1, std::slice::from_ref(&copy));
        }
    }
}

/// Build the folder-browsing model for the local library: configured roots
/// with the availability the library engine last reported for them, plus the
/// placed local catalog. The report is dropped by callers that surface
/// omissions through the pane's policy rows instead.
fn build_folder_model(
    app_config: &Rc<RefCell<preferences::AppConfig>>,
    browser_state: &browser::BrowserState,
    objects: &[TrackObject],
) -> (
    folder_browser::FolderBrowser,
    folder_browser::BrowsingReport,
) {
    let roots: Vec<folder_browser::BrowsableRoot> = app_config
        .borrow()
        .library_paths
        .iter()
        .map(|path| {
            folder_browser::BrowsableRoot::new(
                path,
                browser_state.root_availability(std::path::Path::new(path)),
            )
        })
        .collect();
    let inputs: Vec<folder_browser::TrackPathInput> = objects
        .iter()
        .map(|t| folder_browser::TrackPathInput {
            source_label: "local".to_string(),
            path: uri_to_path(&t.uri()),
        })
        .collect();
    let (placed, report) = folder_browser::place_tracks(&roots, &inputs);
    (folder_browser::FolderBrowser::new(roots, placed), report)
}

/// Convert a `file://` URI back to a filesystem path. Remote and stream
/// URIs have no filesystem path and return `None` — those tracks are the
/// pathless inputs the folder browser's omission policy reports.
fn uri_to_path(uri: &str) -> Option<std::path::PathBuf> {
    url::Url::parse(uri)
        .ok()
        .and_then(|u| u.to_file_path().ok())
}

/// Most per-row events folded into one batch, so a steady stream still
/// yields to the main loop between batches.
const MAX_LOCAL_ROW_BATCH: usize = 4096;

/// Fold `first` and the per-row events already queued behind it into one
/// batch. Returns the first other event read, which the caller must handle
/// next.
fn coalesce_local_row_events(
    first: LibraryEvent,
    engine_rx: &async_channel::Receiver<LibraryEvent>,
) -> (LocalRowBatch, Option<LibraryEvent>) {
    let mut batch = LocalRowBatch::default();
    let mut next = Some(first);
    while let Some(event) = next.take() {
        match event {
            LibraryEvent::TrackUpserted(track) => batch.upsert(arch_track_to_object(&track)),
            LibraryEvent::TrackRemoved(path) => batch.remove(
                url::Url::from_file_path(&path)
                    .map(|uri| uri.to_string())
                    .unwrap_or_default(),
            ),
            other => return (batch, Some(other)),
        }
        if batch.len() >= MAX_LOCAL_ROW_BATCH {
            break;
        }
        next = engine_rx.try_recv().ok();
    }
    (batch, None)
}

/// Spawn the library event receiver loop on the GTK main thread.
#[allow(clippy::too_many_arguments)]
fn setup_library_events(
    window: &adw::ApplicationWindow,
    engine_rx: async_channel::Receiver<LibraryEvent>,
    rt_handle: tokio::runtime::Handle,
    source_registry: crate::source_registry::SourceRegistry,
    track_store: gtk::gio::ListStore,
    status_label: gtk::Label,
    master_tracks: Rc<RefCell<Vec<TrackObject>>>,
    source_tracks: Rc<RefCell<HashMap<String, Vec<TrackObject>>>>,
    active_source_key: Rc<RefCell<String>>,
    source_navigation: Rc<RefCell<SourceNavigation>>,
    browser_widget: &gtk::Box,
    browser_state: browser::BrowserState,
    column_view: &gtk::ColumnView,
    sidebar_store: gtk::gio::ListStore,
    sidebar_selection: gtk::SingleSelection,
    playlist_sidebar_replacing: Rc<Cell<bool>>,
    scan_spinner: gtk::Spinner,
    pending_connection: Rc<RefCell<Option<PendingConnection>>>,
    playback_session: Rc<RefCell<PlaybackSession>>,
    root_trust_prompts: root_trust::RootTrustPromptController,
    app_config: Rc<RefCell<preferences::AppConfig>>,
    server_playlist_recovery: super::server_playlist_recovery::ServerPlaylistRecoveryController,
    server_playlist_browser: super::server_playlists::ServerPlaylistBrowserController,
    window_closing: Rc<Cell<bool>>,
    toasts: adw::ToastOverlay,
) {
    let window = window.clone();
    let browser_widget = browser_widget.clone();
    let column_view = column_view.clone();
    // ── Debounce browser rebuilds for TrackUpserted / TrackRemoved ──
    // During initial scan, dozens of upsert events fire in quick
    // succession.  Instead of rebuilding the 3-pane browser on every
    // single event, we defer the rebuild by 500 ms.  If another event
    // arrives within that window the previous timer is invalidated.
    let browser_rebuild_gen: Rc<Cell<u32>> = Rc::new(Cell::new(0));

    glib::MainContext::default().spawn_local(async move {
        let mut playlist_sidebar_reducer = PlaylistSidebarUiReducer::default();
        // The event that ended a coalesced row burst, handled next.
        let mut deferred = None;
        loop {
            let event = match deferred.take() {
                Some(event) => event,
                None => match engine_rx.recv().await {
                    Ok(event) => event,
                    Err(_) => break,
                },
            };
            // `Receiver::close` wakes this loop but still exposes buffered
            // values. Once close starts, discard those values rather than
            // mutating or reopening UI on an inert window.
            if window_closing.get() {
                break;
            }
            match event {
                LibraryEvent::FullSync(tracks) => {
                    info!(count = tracks.len(), "Received full library sync");
                    apply_full_sync_publication(
                        &tracks,
                        &active_source_key,
                        &playback_session,
                        &source_tracks,
                        &master_tracks,
                        &browser_widget,
                        &browser_state,
                        &app_config,
                    );
                }

                event @ (LibraryEvent::TrackUpserted(_) | LibraryEvent::TrackRemoved(_)) => {
                    let (batch, next) = coalesce_local_row_events(event, &engine_rx);
                    deferred = next;

                    // A rename keeps a track's identity and moves its path,
                    // so an open playlist and a queue holding it must follow
                    // the track, not the path they captured.
                    let upserted = batch.upserted();
                    if !upserted.is_empty() {
                        refresh_active_playlist_uris(&active_source_key, &master_tracks, upserted);
                        refresh_playback_queue(&playback_session, upserted);
                    }

                    {
                        let mut sources = source_tracks.borrow_mut();
                        let local = if upserted.is_empty() {
                            sources.get_mut("local")
                        } else {
                            Some(sources.entry("local".to_string()).or_default())
                        };
                        if let Some(local) = local {
                            batch.apply_to_rows(local);
                        }
                    }

                    if *active_source_key.borrow() == "local" {
                        // Update master tracks FIRST: a browser filter emit
                        // recomposes the visible list from master, so master
                        // must already carry the batch.
                        let local_tracks = source_tracks
                            .borrow()
                            .get("local")
                            .cloned()
                            .unwrap_or_default();
                        *master_tracks.borrow_mut() = local_tracks;

                        if browser_state.is_filter_active() && !upserted.is_empty() {
                            // An active browser filter must gate what enters
                            // the visible list: recompose it from the updated
                            // master instead of appending unfiltered rows
                            // (issue #250).
                            browser_state.emit();
                        } else {
                            // Without a filter the batch IS the composed
                            // change; a removal is safe under a filter too (a
                            // removed row either leaves or was filtered out).
                            // Edit the store in place instead of splicing the
                            // whole list.
                            batch.apply_to_store(&track_store);
                        }

                        // Debounce browser refresh + status update (500 ms).
                        // The tracklist store is already up-to-date above;
                        // only the 3-pane browser and status bar are deferred.
                        // Same-source refresh: preserves still-valid browser
                        // selections instead of resetting them to "All"
                        // (issue #250); its emit also recomposes the filtered
                        // status count.
                        let gen = browser_rebuild_gen.get().wrapping_add(1);
                        browser_rebuild_gen.set(gen);

                        let gen_rc = browser_rebuild_gen.clone();
                        let source_tracks = source_tracks.clone();
                        let browser_widget = browser_widget.clone();
                        let browser_state = browser_state.clone();
                        let app_config = app_config.clone();
                        let active_source_key = active_source_key.clone();
                        let source_navigation = source_navigation.clone();
                        let navigation_request = source_navigation.borrow().latest_request("local");
                        let pending_connection = pending_connection.clone();

                        glib::timeout_add_local_once(Duration::from_millis(500), move || {
                            let Some(navigation_request) = navigation_request else {
                                return;
                            };
                            let pending_request = pending_connection
                                .borrow()
                                .as_ref()
                                .map(|pending| pending.request().clone());
                            let may_refresh = source_navigation.borrow().may_refresh_visible(
                                "local",
                                &navigation_request,
                                pending_request.as_ref(),
                            );
                            if gen_rc.get() != gen
                                || *active_source_key.borrow() != "local"
                                || !may_refresh
                            {
                                return; // Superseded by a newer event.
                            }
                            let st = source_tracks.borrow();
                            let local_tracks = st.get("local").cloned().unwrap_or_default();
                            drop(st);
                            let (folder_model, _) =
                                build_folder_model(&app_config, &browser_state, &local_tracks);
                            browser::refresh_local_browser_data(
                                &browser_widget,
                                &browser_state,
                                &local_tracks,
                                folder_model,
                            );
                        });
                    }
                }

                LibraryEvent::ScanProgress(done, total) => {
                    if done % 500 == 0 || done == total {
                        info!(done, total, "Scan progress");
                    }
                }

                LibraryEvent::ScanComplete => {
                    info!("Library scan complete");
                    scan_spinner.set_spinning(false);
                    scan_spinner.set_visible(false);
                }

                LibraryEvent::UnmatchedLegacyTracksKept(count) => {
                    toasts.add_toast(adw::Toast::new(&unmatched_tracks_kept_message(
                        &rust_i18n::locale(),
                        count,
                    )));
                }

                LibraryEvent::PlaybackHistoryUpdated(track)
                | LibraryEvent::TrackRatingUpdated(track) => {
                    let replacement = arch_track_to_object(&track);
                    let track_id = replacement.track_id();
                    let local_updated = {
                        let mut sources = source_tracks.borrow_mut();
                        sources
                            .get_mut("local")
                            .is_some_and(|rows| replace_existing_local_track(rows, &replacement))
                    };

                    if local_updated && *active_source_key.borrow() == "local" {
                        // Replace at the same base-model position in one
                        // splice. Gtk's sort model sees an item change and can
                        // immediately reorder a Plays- or Rating-sorted view
                        // without rebuilding unrelated rows, and the list keeps
                        // its scroll anchor.
                        for index in 0..track_store.n_items() {
                            let Some(existing) =
                                track_store.item(index).and_downcast::<TrackObject>()
                            else {
                                continue;
                            };
                            if existing.track_id() == track_id {
                                track_store.splice(index, 1, std::slice::from_ref(&replacement));
                                break;
                            }
                        }
                        let _ = replace_existing_local_track(
                            &mut master_tracks.borrow_mut(),
                            &replacement,
                        );
                    }

                    refresh_playlist_play_statistics(
                        &replacement,
                        &source_tracks,
                        &active_source_key,
                        &master_tracks,
                        &track_store,
                    );
                    invalidate_playlist_projections(
                        PlaylistChange::PlayStatistics,
                        &rt_handle,
                        &source_registry,
                        &sidebar_store,
                        &source_navigation,
                        &source_tracks,
                        &active_source_key,
                        &track_store,
                        &master_tracks,
                        &browser_widget,
                        &browser_state,
                        &status_label,
                        &column_view,
                    );
                }

                LibraryEvent::TrackRatingUpdateFailed { track_id } => {
                    warn!(?track_id, "Local track rating update failed");
                    status_label.set_text(rust_i18n::t!("ratings.update_failed").as_ref());
                }

                LibraryEvent::RhythmboxMigrationFinished {
                    request_id,
                    outcome,
                    summary,
                } => super::rhythmbox_migration::handle_finished(
                    &window,
                    request_id,
                    outcome,
                    &summary,
                ),

                LibraryEvent::PlaylistProjectionsInvalidated => {
                    invalidate_playlist_projections(
                        PlaylistChange::Library,
                        &rt_handle,
                        &source_registry,
                        &sidebar_store,
                        &source_navigation,
                        &source_tracks,
                        &active_source_key,
                        &track_store,
                        &master_tracks,
                        &browser_widget,
                        &browser_state,
                        &status_label,
                        &column_view,
                    );
                }

                LibraryEvent::ServerPlaylistRuntimeReady(runtime) => {
                    server_playlist_recovery.set_operations(runtime.operations());
                    server_playlist_browser.set_runtime(runtime);
                }

                LibraryEvent::PlaylistsLoaded(snapshot) => {
                    let revision = snapshot.revision();
                    if !playlist_sidebar_reducer.apply(snapshot) {
                        tracing::debug!(
                            revision = revision.value(),
                            "Ignoring stale playlist sidebar snapshot"
                        );
                        continue;
                    }
                    info!(
                        count = playlist_sidebar_reducer.entries().len(),
                        revision = revision.value(),
                        available = playlist_sidebar_reducer.is_available(),
                        "Applying playlist sidebar snapshot"
                    );
                    let active_key = active_source_key.borrow().clone();
                    let active_playlist_id = source_navigation
                        .borrow()
                        .is_key(&active_key)
                        .then(|| {
                            active_key
                                .strip_prefix(PLAYLIST_SOURCE_PREFIX)
                                .map(str::to_string)
                        })
                        .flatten();

                    if playlist_sidebar_reducer
                        .requires_active_fallback(active_playlist_id.as_deref())
                    {
                        info!("Active playlist disappeared from authoritative sidebar snapshot");
                    }

                    replace_playlist_sidebar_snapshot(
                        &sidebar_store,
                        &sidebar_selection,
                        &playlist_sidebar_replacing,
                        playlist_sidebar_reducer.entries(),
                        active_playlist_id.as_deref(),
                    );
                    server_playlist_recovery.playlist_snapshot_changed();
                }

                LibraryEvent::RootTrustRequired(requests) => {
                    root_trust_prompts.enqueue(requests);
                }

                LibraryEvent::RootTrustFinished {
                    request_id,
                    path,
                    reason,
                    outcome,
                } => {
                    root_trust_prompts.handle_finished(request_id, path, reason, outcome);
                }

                LibraryEvent::RootReauthorizationFinished {
                    request_id,
                    old_path,
                    new_path,
                    outcome,
                    message,
                } => {
                    if outcome.committed() {
                        let old_path = old_path.to_string_lossy();
                        let new_path = new_path.to_string_lossy();
                        let mut config = app_config.borrow_mut();
                        let mut candidate = config.clone();
                        if preferences::complete_root_reauthorization(
                            &mut candidate,
                            &request_id,
                            old_path.as_ref(),
                            new_path.as_ref(),
                        ) && preferences::save_config(&candidate)
                        {
                            *config = candidate;
                            info!(
                                %request_id,
                                old_path = %old_path,
                                new_path = %new_path,
                                ?outcome,
                                "Committed library root reauthorization to config"
                            );
                        } else {
                            warn!(
                                %request_id,
                                old_path = %old_path,
                                new_path = %new_path,
                                ?outcome,
                                "Database relocation committed but config cleanup did not; durable receipt will retry"
                            );
                        }
                    } else {
                        if outcome == RootReauthorizationOutcome::Rejected {
                            let old_key = old_path.to_string_lossy();
                            let new_key = new_path.to_string_lossy();
                            let mut config = app_config.borrow_mut();
                            let mut candidate = config.clone();
                            if preferences::reject_root_reauthorization(
                                &mut candidate,
                                &request_id,
                                old_key.as_ref(),
                                new_key.as_ref(),
                            ) && preferences::save_config(&candidate)
                            {
                                *config = candidate;
                            }
                        }
                        warn!(
                            %request_id,
                            old_path = %old_path.display(),
                            new_path = %new_path.display(),
                            ?outcome,
                            detail = message.as_deref().unwrap_or("validation failed"),
                            "Library root reauthorization did not commit"
                        );
                        let status = match outcome {
                            RootReauthorizationOutcome::Inconsistent => rust_i18n::t!(
                                "preferences.reauthorization_inconsistent_status"
                            ),
                            _ => rust_i18n::t!("preferences.reauthorization_failed_status"),
                        };
                        status_label.set_text(status.as_ref());
                    }
                }

                LibraryEvent::RootStatusChanged(statuses) => {
                    // A root that went away or came back changes what the
                    // folder pane may browse; FullSync covers scans, so
                    // only a change seen on screen needs a refresh here.
                    if browser_state.set_root_status(statuses)
                        && *active_source_key.borrow() == "local"
                    {
                        let local_tracks = master_tracks.borrow().clone();
                        let (folder_model, _) =
                            build_folder_model(&app_config, &browser_state, &local_tracks);
                        browser::refresh_local_browser_data(
                            &browser_widget,
                            &browser_state,
                            &local_tracks,
                            folder_model,
                        );
                    }
                }

                LibraryEvent::DatabaseUnavailable(failure) => {
                    scan_spinner.set_spinning(false);
                    scan_spinner.set_visible(false);
                    show_database_unavailable(&window, failure);
                }

                LibraryEvent::Error(msg) => {
                    tracing::error!(error = %msg, "Library engine error");
                    scan_spinner.set_spinning(false);
                    scan_spinner.set_visible(false);
                }

            }
        }
    });
}

/// The notice for tracks kept from an earlier version whose files could not
/// be identified exactly (#258).
fn unmatched_tracks_kept_message(locale: &str, count: usize) -> String {
    let key = super::l10n::plural_key("app.unmatched_tracks_kept", locale, &count.to_string());
    rust_i18n::t!(key.as_str(), locale = locale, count = count).into_owned()
}

fn show_closing_notice(toasts: &adw::ToastOverlay) {
    toasts.add_toast(adw::Toast::new(&rust_i18n::t!("errors.open_files.closing")));
}

/// Tell the user the library database is unavailable, naming the failed
/// stage. The underlying error was already logged where it occurred.
fn show_database_unavailable(
    window: &adw::ApplicationWindow,
    failure: crate::db::connection::DatabaseInitFailure,
) {
    use crate::db::connection::DatabaseInitFailure;

    let body = match failure {
        DatabaseInitFailure::Open => rust_i18n::t!("errors.database.open_failed").into_owned(),
        DatabaseInitFailure::Upgrade { backup: None } => {
            rust_i18n::t!("errors.database.upgrade_failed").into_owned()
        }
        DatabaseInitFailure::Upgrade {
            backup: Some(backup),
        } => format!(
            "{}\n\n{}",
            rust_i18n::t!("errors.database.upgrade_failed"),
            rust_i18n::t!("errors.database.backup_saved", path = backup.display())
        ),
        DatabaseInitFailure::NewerVersion { backups } => {
            rust_i18n::t!("errors.database.newer_version", path = backups.display()).into_owned()
        }
    };
    let dialog = adw::AlertDialog::builder()
        .heading(rust_i18n::t!("errors.database.heading").as_ref())
        .body(&body)
        .close_response("ok")
        .default_response("ok")
        .build();
    dialog.add_response("ok", rust_i18n::t!("dialogs.ok").as_ref());
    dialog.present(Some(window));
}

#[allow(clippy::too_many_arguments)]
fn plan_remote_publication_selection(
    pending: Option<&PendingConnection>,
    navigation: &SourceNavigation,
    source_id: crate::architecture::SourceId,
    generation: u64,
    source_key: &str,
    accepted: AcceptedRemotePublication,
    selected_before_accept: u32,
    projection_active_after_accept: bool,
) -> RemotePublicationSelection {
    let Some(pending) = pending.filter(|pending| {
        pending.matches_lifecycle(source_id, generation) && pending.source_key() == source_key
    }) else {
        return RemotePublicationSelection::Inactive;
    };

    // A row rebind performed by acceptance can synchronously activate and
    // render the source after the pending guard is cleared. Do not activate it
    // a second time merely because the original request is no longer current.
    if accepted.rebound
        && selected_before_accept == accepted.index
        && projection_active_after_accept
    {
        return RemotePublicationSelection::AlreadyActivated;
    }
    if !pending.may_auto_select(source_key, navigation) {
        return RemotePublicationSelection::Inactive;
    }
    if selected_before_accept == accepted.index {
        // The reducer may already have rebound connected/spinner state while
        // the pending guard intentionally suppressed that selection signal.
        // Force one post-publication signal now that catalogue and guard state
        // are authoritative.
        RemotePublicationSelection::Reactivate(accepted.index)
    } else {
        RemotePublicationSelection::Select(accepted.index)
    }
}

#[allow(clippy::too_many_arguments)]
fn publish_remote_library(
    source_id: crate::architecture::SourceId,
    generation: u64,
    objects: Vec<TrackObject>,
    source_tracks: &Rc<RefCell<HashMap<String, Vec<TrackObject>>>>,
    sidebar_store: &gtk::gio::ListStore,
    pending_connection: &Rc<RefCell<Option<PendingConnection>>>,
    sidebar_selection: &gtk::SingleSelection,
    active_source_key: &Rc<RefCell<String>>,
    source_navigation: &Rc<RefCell<SourceNavigation>>,
    track_store: &gtk::gio::ListStore,
    master_tracks: &Rc<RefCell<Vec<TrackObject>>>,
    browser_widget: &gtk::Box,
    browser_state: &browser::BrowserState,
    status_label: &gtk::Label,
    column_view: &gtk::ColumnView,
) {
    let source_key = source_id.to_string();
    source_tracks
        .borrow_mut()
        .insert(source_key.clone(), objects.clone());

    let pending_intent = pending_connection.borrow().clone();
    let should_clear_pending = pending_intent
        .as_ref()
        .is_some_and(|pending| pending.matches_lifecycle(source_id, generation));
    if should_clear_pending {
        // Clear before any programmatic selection: the selection handler
        // otherwise treats this completed connection as still pending.
        *pending_connection.borrow_mut() = None;
    }

    let selected_before_accept = sidebar_selection.selected();
    let accepted = accept_remote_publication(
        sidebar_store,
        Some(sidebar_selection),
        source_id,
        generation,
    );
    let projection_active_after_accept =
        *active_source_key.borrow() == source_key && source_navigation.borrow().is_key(&source_key);
    let selection_action = accepted.map_or(RemotePublicationSelection::Inactive, |accepted| {
        plan_remote_publication_selection(
            pending_intent.as_ref(),
            &source_navigation.borrow(),
            source_id,
            generation,
            &source_key,
            accepted,
            selected_before_accept,
            projection_active_after_accept,
        )
    });
    selection_action.apply(|index| sidebar_selection.set_selected(index));
    let auto_selected = selection_action.activates();

    if !auto_selected
        && *active_source_key.borrow() == source_key
        && source_navigation.borrow().is_key(&source_key)
    {
        display_tracks(
            &objects,
            track_store,
            master_tracks,
            browser_widget,
            browser_state,
            status_label,
            column_view,
        );
    }
}

/// Apply the sidebar state transition for an accepted remote publication.
///
/// A repeated Add, environment reconnect, or discovered-to-saved promotion
/// can submit another connection for a row whose previous session is still
/// marked connected. The accepted replacement publication still completes
/// that operation, so it must always clear the transient spinner even though
/// the durable connected state does not need to change.
fn accept_remote_publication(
    sidebar_store: &gtk::gio::ListStore,
    sidebar_selection: Option<&gtk::SingleSelection>,
    source_id: crate::architecture::SourceId,
    generation: u64,
) -> Option<AcceptedRemotePublication> {
    for index in 0..sidebar_store.n_items() {
        let Some(source) = sidebar_store.item(index).and_downcast::<SourceObject>() else {
            continue;
        };
        if source.source_id() != Some(source_id) {
            continue;
        }

        let mut changed = if !source.connected() {
            source.set_connected(true);
            true
        } else {
            false
        };
        // A predecessor catalogue can remain authoritative while replacement
        // generation G2 is pending. Publishing G1 must not clear G2's spinner.
        changed |= source.clear_connecting_generation(generation);

        if changed {
            if let Some(selection) = sidebar_selection {
                rebind_sidebar_source(sidebar_store, selection, index, &source, true);
            } else {
                // Headless model tests do not initialize a GTK selection model.
                sidebar_store.remove(index);
                sidebar_store.insert(index, &source);
            }
        }
        return Some(AcceptedRemotePublication {
            index,
            rebound: changed,
        });
    }
    None
}

/// Retire the transient spinner for the exact environment-configured owner
/// whose newest connection attempt failed.
///
/// The background task emits this transition only after its registry attempt
/// proves it is still latest. Keeping the lookup source-scoped prevents one
/// failed endpoint from disturbing another row or its retained session.
#[cfg(test)]
fn clear_failed_remote_connection(
    sidebar_store: &gtk::gio::ListStore,
    source_id: crate::architecture::SourceId,
    generation: u64,
) -> Option<u32> {
    for index in 0..sidebar_store.n_items() {
        let Some(source) = sidebar_store.item(index).and_downcast::<SourceObject>() else {
            continue;
        };
        if source.source_id() != Some(source_id)
            || !source.connecting()
            || !source.clear_connecting_generation(generation)
        {
            continue;
        }

        // SourceObject fields are plain GTK-side state. Reinsert the same
        // object so a bound sidebar row immediately drops its spinner.
        sidebar_store.remove(index);
        sidebar_store.insert(index, &source);
        return Some(index);
    }
    None
}

/// Convert an architecture `Track` to a UI `TrackObject`.
pub fn arch_track_to_object(t: &crate::architecture::models::Track) -> TrackObject {
    // Build playable URI: prefer stream_url, fall back to file:// from file_path.
    let uri = t
        .stream_url
        .as_ref()
        .map(|u| u.to_string())
        .or_else(|| {
            t.file_path
                .as_ref()
                .and_then(|p| url::Url::from_file_path(p).ok().map(|u| u.to_string()))
        })
        .unwrap_or_default();

    let object = track_to_object(t, &uri, t.cover_art_url.as_ref().map(url::Url::as_str));
    let source_bound = object.set_source_id(crate::architecture::SourceId::local());
    debug_assert!(source_bound, "a fresh local row accepts its exact owner");
    object
}

/// Convert a remote track into a pathless row bound to one adopted session.
pub fn arch_remote_track_to_object(
    track: &crate::architecture::models::Track,
    source_id: crate::architecture::SourceId,
    session_epoch: u64,
    catalogue_generation: u64,
) -> TrackObject {
    let object = track_to_object(track, "", None);
    let source_bound = object.set_source_id(source_id);
    debug_assert!(source_bound, "a fresh remote row accepts its exact owner");
    object.set_source_session_epoch(session_epoch);
    object.set_source_catalogue_generation(catalogue_generation);
    object
}

fn track_to_object(
    t: &crate::architecture::models::Track,
    uri: &str,
    artwork_reference: Option<&str>,
) -> TrackObject {
    let genre = t.genre.as_deref().map_or_else(
        || rust_i18n::t!("browser.unknown_genre"),
        std::borrow::Cow::Borrowed,
    );
    let obj = TrackObject::new(
        t.track_number.unwrap_or(0),
        &t.title,
        t.duration_secs.unwrap_or(0),
        &t.artist_name,
        &t.album_title,
        &genre,
        t.composer.as_deref().unwrap_or(""),
        t.year.unwrap_or(0),
        &t.date_modified
            .map(|dt| dt.format("%Y-%m-%d").to_string())
            .unwrap_or_default(),
        t.bitrate_kbps.unwrap_or(0),
        t.sample_rate_hz.unwrap_or(0),
        t.play_count.unwrap_or(0),
        t.format.as_deref().unwrap_or(""),
        uri,
    );

    if let Some(native_track_id) = &t.native_track_id {
        obj.set_track_id(native_track_id.as_str());
    } else {
        // A missing/invalid native identity is deliberately unplayable. Do
        // not substitute the compatibility UUID: doing so silently routes a
        // different identity through remote and playlist queues.
        obj.set_track_id("");
    }

    if let Some(artwork_reference) = artwork_reference {
        obj.set_cover_art_url(artwork_reference);
    }

    obj.set_rating(t.rating);

    // Propagate album artist for browser grouping.
    if let Some(ref aa) = t.album_artist_name {
        obj.set_album_artist(aa);
    }

    // Propagate disc number (shown in the Properties dialog).
    obj.set_disc_number(t.disc_number.unwrap_or(0));

    obj
}

/// Replace the contiguous playlist section from one authoritative snapshot.
///
/// If the currently displayed playlist no longer exists, selection moves to
/// the structural Local source. This drives the ordinary selection handler so
/// stale playlist contents and navigation authority are retired together with
/// the row, without relying on localized labels or backend strings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PlaylistSidebarSelectionTarget {
    Unchanged,
    Position(u32),
    Unselect,
}

struct PlaylistSidebarReplacementGuard<'a> {
    replacing: &'a Cell<bool>,
    previous: bool,
}

impl<'a> PlaylistSidebarReplacementGuard<'a> {
    fn enter(replacing: &'a Cell<bool>) -> Self {
        let previous = replacing.replace(true);
        Self {
            replacing,
            previous,
        }
    }
}

impl Drop for PlaylistSidebarReplacementGuard<'_> {
    fn drop(&mut self) {
        self.replacing.set(self.previous);
    }
}

fn replace_playlist_sidebar_snapshot(
    sidebar_store: &gtk::gio::ListStore,
    sidebar_selection: &gtk::SingleSelection,
    playlist_sidebar_replacing: &Cell<bool>,
    playlists: &[crate::local::playlist_sidebar::PlaylistSidebarEntry],
    active_playlist_id: Option<&str>,
) {
    let target = {
        let _replacement = PlaylistSidebarReplacementGuard::enter(playlist_sidebar_replacing);
        replace_playlist_sidebar_rows(sidebar_store, playlists, active_playlist_id)
    };
    match target {
        PlaylistSidebarSelectionTarget::Unchanged => {}
        PlaylistSidebarSelectionTarget::Position(position) => {
            sidebar_selection.set_selected(position);
        }
        PlaylistSidebarSelectionTarget::Unselect => {
            warn!(
                playlist_id_byte_len = active_playlist_id.map_or(0, str::len),
                "Active playlist disappeared and structural Local source was unavailable"
            );
            sidebar_selection.set_selected(gtk::INVALID_LIST_POSITION);
        }
    }
}

/// Replace playlist rows and return the structurally derived selection target.
///
/// Keeping the model mutation separate from `GtkSingleSelection` makes the
/// fail-closed navigation decision deterministic and testable without a GTK
/// display connection.
fn replace_playlist_sidebar_rows(
    sidebar_store: &gtk::gio::ListStore,
    playlists: &[crate::local::playlist_sidebar::PlaylistSidebarEntry],
    active_playlist_id: Option<&str>,
) -> PlaylistSidebarSelectionTarget {
    let playlist_header_pos = (0..sidebar_store.n_items()).find(|position| {
        sidebar_store
            .item(*position)
            .and_downcast::<SourceObject>()
            .is_some_and(|source| source.is_playlist_header())
    });

    let mut active_position = None;
    if let Some(header_pos) = playlist_header_pos {
        let insert_pos = header_pos + 1;
        while insert_pos < sidebar_store.n_items() {
            let Some(source) = sidebar_store
                .item(insert_pos)
                .and_downcast::<SourceObject>()
            else {
                break;
            };
            if source.is_header() || !source.is_playlist() {
                break;
            }
            sidebar_store.remove(insert_pos);
        }

        for (offset, entry) in playlists.iter().enumerate() {
            #[allow(clippy::cast_possible_truncation)]
            let position = insert_pos + offset as u32;
            sidebar_store.insert(position, &SourceObject::playlist_entry(entry));
            if active_playlist_id == Some(entry.playlist_id()) {
                active_position = Some(position);
            }
        }
    }

    if active_playlist_id.is_none() {
        return PlaylistSidebarSelectionTarget::Unchanged;
    }
    let target = active_position.or_else(|| {
        (0..sidebar_store.n_items()).find(|position| {
            sidebar_store
                .item(*position)
                .and_downcast::<SourceObject>()
                .is_some_and(|source| {
                    !source.is_header()
                        && source.source_id() == Some(crate::architecture::SourceId::local())
                })
        })
    });
    target.map_or(
        PlaylistSidebarSelectionTarget::Unselect,
        PlaylistSidebarSelectionTarget::Position,
    )
}

// ── Sidebar category management ─────────────────────────────────────

/// The fixed ordering of sidebar category headers.
const CATEGORY_ORDER: &[HeaderKind] = &[
    HeaderKind::Local,
    HeaderKind::Daap,
    HeaderKind::Subsonic,
    HeaderKind::Jellyfin,
    HeaderKind::Plex,
    HeaderKind::InternetRadio,
];

fn header_kind_for_backend(backend_type: &str) -> HeaderKind {
    match backend_type {
        "subsonic" => HeaderKind::Subsonic,
        "jellyfin" => HeaderKind::Jellyfin,
        "plex" => HeaderKind::Plex,
        "daap" => HeaderKind::Daap,
        _ => HeaderKind::Subsonic,
    }
}

/// Map a backend type string to its sidebar category header name.
pub fn category_for_backend(backend_type: &str) -> &'static str {
    match backend_type {
        "subsonic" => "Subsonic",
        "jellyfin" => "Jellyfin",
        "plex" => "Plex",
        "daap" => "DAAP",
        _ => "Subsonic", // fallback
    }
}

/// Ensure the category header for `backend_type` exists in a `Vec<SourceObject>`
/// (used during initial source list construction before the ListStore is built).
fn ensure_category_header_vec(sources: &mut Vec<SourceObject>, backend_type: &str) {
    let category = category_for_backend(backend_type);
    let header_kind = header_kind_for_backend(backend_type);
    let already_exists = sources
        .iter()
        .any(|source| source.header_kind() == Some(header_kind));
    if !already_exists {
        sources.push(SourceObject::header(category, header_kind));
    }
}

/// Ensure the category header for `backend_type` exists in the sidebar
/// `ListStore`. Returns the index at which a new source should be inserted
/// (right after the last item in that category, or right after the header
/// if the category is empty).
pub fn ensure_category_header_store(store: &gtk::gio::ListStore, backend_type: &str) -> u32 {
    let category = category_for_backend(backend_type);
    let header_kind = header_kind_for_backend(backend_type);
    let cat_order = CATEGORY_ORDER
        .iter()
        .position(|kind| *kind == header_kind)
        .unwrap_or(CATEGORY_ORDER.len());

    // Check if the header already exists.
    for i in 0..store.n_items() {
        if let Some(src) = store.item(i).and_downcast_ref::<SourceObject>() {
            if src.header_kind() == Some(header_kind) {
                // Header exists — find the end of this category
                // (next header or end of list).
                let mut insert_pos = i + 1;
                while insert_pos < store.n_items() {
                    if let Some(next) = store.item(insert_pos).and_downcast_ref::<SourceObject>() {
                        if next.is_header() {
                            break;
                        }
                    }
                    insert_pos += 1;
                }
                return insert_pos;
            }
        }
    }

    // Header doesn't exist — find the correct insertion point based on
    // CATEGORY_ORDER. Insert before the first header that comes after
    // this category in the ordering.
    let mut insert_at = store.n_items(); // default: end of list
    for i in 0..store.n_items() {
        if let Some(src) = store.item(i).and_downcast_ref::<SourceObject>() {
            if src.is_header() {
                let other_order = src
                    .header_kind()
                    .and_then(|kind| {
                        CATEGORY_ORDER
                            .iter()
                            .position(|candidate| *candidate == kind)
                    })
                    .unwrap_or(CATEGORY_ORDER.len());
                if other_order > cat_order {
                    insert_at = i;
                    break;
                }
            }
        }
    }

    // Insert the header.
    let header = SourceObject::header(category, header_kind);
    store.insert(insert_at, &header);
    insert_at + 1 // return position right after the new header
}

/// Remove a category header from the store if it has no remaining
/// non-header children (i.e., the category is now empty).
pub fn remove_empty_category_header(store: &gtk::gio::ListStore, header_kind: HeaderKind) {
    for i in 0..store.n_items() {
        if let Some(src) = store.item(i).and_downcast_ref::<SourceObject>() {
            if src.header_kind() == Some(header_kind) {
                // Check if the next item is another header or end of list.
                let next_is_header_or_end = if i + 1 >= store.n_items() {
                    true
                } else {
                    store
                        .item(i + 1)
                        .and_downcast_ref::<SourceObject>()
                        .is_some_and(|s| s.is_header())
                };
                if next_is_header_or_end {
                    store.remove(i);
                }
                return;
            }
        }
    }
}

// ── Popover scrollbar fix ───────────────────────────────────────────

#[cfg(test)]
mod identity_tests {
    use super::*;
    use crate::architecture::{
        models::{Rating, Track, TrackRating},
        SourceId,
    };
    use crate::lastfm::production::{
        LastFmApplicationAdmissionError, LastFmApplicationCommandError, LastFmApplicationPhase,
    };
    use crate::local::playlist_sidebar::{PlaylistSidebarEntry, PlaylistSidebarKind};

    #[test]
    fn unmatched_tracks_notice_selects_the_plural_form_in_every_catalog() {
        assert_eq!(
            unmatched_tracks_kept_message("en", 1),
            "1 track can’t be played: an earlier version stored its file name inexactly. \
             Its history and rating are kept."
        );
        assert_eq!(
            unmatched_tracks_kept_message("en", 3),
            "3 tracks can’t be played: an earlier version stored their file names inexactly. \
             Their history and ratings are kept."
        );
        for locale in rust_i18n::available_locales!() {
            for count in [1, 2, 5, 22] {
                let message = unmatched_tracks_kept_message(&locale, count);
                assert!(
                    message.contains(&count.to_string()) && !message.contains("%{"),
                    "{locale} {count}: {message}"
                );
                if locale != "en" {
                    assert_ne!(message, unmatched_tracks_kept_message("en", count));
                }
            }
        }
    }

    #[test]
    fn incomplete_catalogue_notice_names_the_server_only_for_incomplete_loads() {
        const SERVER: &str = "Home <Server> & Co";
        let english = incomplete_catalogue_notice("en", true, SERVER);
        assert_eq!(
            english.as_deref(),
            Some("Some music from Home <Server> & Co couldn’t be loaded. Reconnect to try again.")
        );
        for locale in rust_i18n::available_locales!() {
            assert_eq!(incomplete_catalogue_notice(&locale, false, SERVER), None);
            let notice = incomplete_catalogue_notice(&locale, true, SERVER).expect("notice");
            assert!(
                notice.contains(SERVER) && !notice.contains("%{"),
                "{locale}: {notice}"
            );
            if locale != "en" {
                assert_ne!(
                    Some(&notice),
                    english.as_ref(),
                    "{locale}: English fallback"
                );
            }
        }
    }

    #[test]
    fn library_interaction_wiring_precedes_window_realization_and_audio_setup() {
        let source = include_str!("window.rs");
        let setup_marker = ["super::context_menu::setup_", "context_menu("].concat();
        let present_marker = ["window.", "present();"].concat();
        let player_marker = ["crate::audio::Player::", "new(rt_handle.clone())"].concat();
        let setup_positions = source
            .match_indices(&setup_marker)
            .map(|(position, _)| position)
            .collect::<Vec<_>>();

        assert_eq!(
            setup_positions.len(),
            1,
            "context-menu and playlist-transfer controllers must be installed exactly once"
        );
        let present = source.find(&present_marker).expect("window presentation");
        let player = source.find(&player_marker).expect("fallible player setup");
        assert!(
            setup_positions[0] < present,
            "playlist drop context must exist before sidebar rows can realize"
        );
        assert!(
            setup_positions[0] < player,
            "library interactions must survive player construction failure"
        );
    }

    /// Retire playlist projections for `change` with `active` on screen,
    /// over a sidebar of one playlist of each kind that is cached and has a
    /// load in flight. Returns the playlists retired and the reload
    /// requested.
    fn retired_by(change: PlaylistChange, active: &str) -> (Vec<&'static str>, Option<String>) {
        use crate::db::entities::server_playlist_link::{
            ServerPlaylistLocalState, ServerPlaylistRemoteState,
        };

        let sidebar = gtk::gio::ListStore::new::<SourceObject>();
        for entry in [
            PlaylistSidebarEntry::new("regular", "Mix", PlaylistSidebarKind::EditableRegular),
            PlaylistSidebarEntry::new("genre", "Jazz", PlaylistSidebarKind::EditableSmart),
            PlaylistSidebarEntry::new("history", "Recent", PlaylistSidebarKind::EditableSmart)
                .with_play_statistics_rules(true),
            PlaylistSidebarEntry::new(
                "mirror",
                "Server copy",
                PlaylistSidebarKind::PullMirror {
                    local_state: ServerPlaylistLocalState::Clean,
                    remote_state: ServerPlaylistRemoteState::Present,
                },
            ),
        ] {
            sidebar.append(&SourceObject::playlist_entry(&entry));
        }
        let ids = ["regular", "genre", "history", "mirror"];
        let key = |id: &str| format!("{PLAYLIST_SOURCE_PREFIX}{id}");
        let navigation = RefCell::new(SourceNavigation::new("local"));
        let cache = RefCell::new(HashMap::new());
        for id in ids.into_iter().filter(|id| *id != active).chain([active]) {
            navigation.borrow_mut().select(key(id));
            cache.borrow_mut().insert(key(id), Vec::new());
        }

        let reload =
            retire_stale_playlist_projections(change, &sidebar, &navigation, &cache, &key(active));
        let retired = ids
            .into_iter()
            .filter(|id| {
                let retired = !cache.borrow().contains_key(&key(id));
                assert_eq!(
                    navigation.borrow().latest_request(&key(id)).is_none(),
                    retired,
                    "{id}: a retired projection must also refuse its in-flight load"
                );
                retired
            })
            .collect();
        (retired, reload)
    }

    #[test]
    fn a_play_or_rating_reloads_only_playlists_whose_rules_read_it() {
        assert_eq!(
            retired_by(PlaylistChange::PlayStatistics, "regular"),
            (vec!["history"], None),
            "a regular playlist keeps its rows and is never reloaded"
        );
        assert_eq!(
            retired_by(PlaylistChange::PlayStatistics, "genre"),
            (vec!["history"], None)
        );
        assert_eq!(
            retired_by(PlaylistChange::PlayStatistics, "history"),
            (vec!["history"], Some("history".to_string()))
        );
    }

    #[test]
    fn a_remote_catalogue_change_reloads_only_stored_entry_playlists() {
        assert_eq!(
            retired_by(PlaylistChange::RemoteCatalogue, "history"),
            (vec!["regular", "mirror"], None)
        );
        assert_eq!(
            retired_by(PlaylistChange::RemoteCatalogue, "mirror"),
            (vec!["regular", "mirror"], Some("mirror".to_string()))
        );
    }

    #[test]
    fn a_library_change_reloads_every_playlist() {
        assert_eq!(
            retired_by(PlaylistChange::Library, "genre"),
            (
                vec!["regular", "genre", "history", "mirror"],
                Some("genre".to_string())
            )
        );
    }

    #[test]
    fn a_play_updates_every_playlist_row_of_that_track_in_place() {
        let key = format!("{PLAYLIST_SOURCE_PREFIX}mix");
        let row = |entry: &str| {
            let row = local_history_row("played", "file:///played.flac", 3);
            row.set_playlist_occurrence_binding(
                crate::ui::objects::PlaylistOccurrenceBinding::available_local(
                    entry,
                    crate::architecture::TrackId::new("played").expect("track ID"),
                )
                .expect("local occurrence"),
            );
            row
        };
        // The same track twice, plus an unrelated row.
        let rows = vec![
            row("first"),
            local_history_row("other", "file:///other.flac", 1),
            row("second"),
        ];
        let store = gtk::gio::ListStore::new::<TrackObject>();
        store.splice(0, 0, &rows);
        let master = RefCell::new(rows.clone());
        let cache = RefCell::new(HashMap::from([(key.clone(), rows.clone())]));
        let updated = local_history_row("played", "file:///played.flac", 4);

        refresh_playlist_play_statistics(
            &updated,
            &cache,
            &RefCell::new(key.clone()),
            &master,
            &store,
        );

        let shown: Vec<TrackObject> = (0..store.n_items())
            .filter_map(|position| store.item(position).and_downcast())
            .collect();
        assert_eq!(shown, *master.borrow(), "the view keeps sharing its rows");
        assert_eq!(
            shown
                .iter()
                .map(TrackObject::play_count)
                .collect::<Vec<_>>(),
            [4, 1, 4]
        );
        assert_eq!(
            shown
                .iter()
                .map(TrackObject::row_instance_id)
                .collect::<Vec<_>>(),
            rows.iter()
                .map(TrackObject::row_instance_id)
                .collect::<Vec<_>>(),
            "each row keeps its identity and position"
        );
        assert_eq!(
            shown[2].playlist_occurrence_binding(),
            rows[2].playlist_occurrence_binding()
        );
        assert_ne!(shown[0], rows[0], "a changed row is re-published to rebind");
        assert_eq!(shown[1], rows[1], "an unrelated row is left alone");
    }

    #[test]
    fn every_full_local_display_restores_the_folder_model_through_one_helper() {
        let window_source = include_str!("window.rs");
        let source_connect = include_str!("source_connect.rs");
        let radio_source = include_str!("radio.rs");
        let helper_marker = ["display_local_", "tracks("].concat();
        let publication_marker = ["apply_full_sync_", "publication("].concat();
        // A FullSync of the library on screen is a same-source refresh: it
        // installs the rebuilt folder model without resetting the view.
        let resync_marker = ["browser::resync_", "browser_data("].concat();

        let fallback = window_source
            .split_once("fn display_local_fallback(")
            .and_then(|(_, rest)| rest.split_once("\nfn clear_remote_projection("))
            .map(|(body, _)| body)
            .expect("local fallback body");
        let full_sync = window_source
            .split_once("LibraryEvent::FullSync(tracks) => {")
            .and_then(|(_, rest)| rest.split_once("event @ (LibraryEvent::TrackUpserted(_)"))
            .map(|(body, _)| body)
            .expect("full-sync body");
        // The FullSync publication unit lives directly before the local
        // display helper; bounding the slice there keeps the assertion
        // pinned to the unit's own body.
        let full_sync_unit = window_source
            .split_once(&["fn apply_full_sync_", "publication("].concat())
            .and_then(|(_, rest)| {
                rest.split_once(&["pub(super) fn display_local_", "tracks("].concat())
            })
            .map(|(body, _)| body)
            .expect("full-sync publication unit body");
        let local_selection = source_connect
            .split_once("if playlist_id.is_none() && key == \"local\" {")
            .and_then(|(_, rest)| rest.split_once("// ── Playlist source:"))
            .map(|(body, _)| body)
            .expect("local-selection body");
        let radio_fallback = radio_source
            .split_once("fn fall_back_to_local(")
            .and_then(|(_, rest)| rest.split_once("/// Enforce the Near Me consent prerequisite"))
            .map(|(body, _)| body)
            .expect("radio local-fallback body");

        for (path, body, marker) in [
            ("lifecycle fallback", fallback, &helper_marker),
            ("full sync", full_sync, &publication_marker),
            ("full sync publication unit", full_sync_unit, &resync_marker),
            ("sidebar selection", local_selection, &helper_marker),
            ("radio consent fallback", radio_fallback, &helper_marker),
        ] {
            assert!(
                body.contains(marker),
                "{path} must restore local folder browsing"
            );
        }

        assert_eq!(
            window_source.match_indices(&helper_marker).count(),
            2,
            "window.rs must contain the helper plus its fallback call"
        );
        assert_eq!(
            source_connect.match_indices(&helper_marker).count(),
            1,
            "the local sidebar branch must use the shared helper exactly once"
        );
        assert_eq!(
            radio_source.match_indices(&helper_marker).count(),
            1,
            "the radio consent fallback must use the shared helper exactly once"
        );
        assert_eq!(
            window_source.match_indices(&publication_marker).count(),
            2,
            "window.rs must contain the publication unit plus its FullSync-arm call"
        );
    }

    #[test]
    fn coordinator_observes_current_event_before_history_and_ui_mutation() {
        let order = RefCell::new(Vec::new());
        observe_player_event_before_history(
            || order.borrow_mut().push("coordinator"),
            || order.borrow_mut().push("history"),
        );
        order.borrow_mut().push("ui");
        assert_eq!(*order.borrow(), ["coordinator", "history", "ui"]);
    }

    #[test]
    fn current_seek_records_history_then_discontinuity_before_output() {
        let order = RefCell::new(Vec::new());
        assert!(apply_current_seek_intent(
            PlayerEventGeneration::from_raw(7),
            42_000,
            |generation| {
                order.borrow_mut().push("generation");
                generation == PlayerEventGeneration::from_raw(7)
            },
            || {
                order.borrow_mut().push("position");
                9_000
            },
            |generation, actual, target| {
                assert_eq!(generation, PlayerEventGeneration::from_raw(7));
                assert_eq!((actual, target), (9_000, 42_000));
                order.borrow_mut().push("history");
            },
            |generation| {
                assert_eq!(generation, PlayerEventGeneration::from_raw(7));
                order.borrow_mut().push("coordinator");
            },
            |target| {
                assert_eq!(target, 42_000);
                order.borrow_mut().push("output");
            },
        ));
        assert_eq!(
            *order.borrow(),
            ["generation", "position", "history", "coordinator", "output"]
        );
    }

    #[test]
    fn stale_seek_never_reads_or_mutates_playback_owners() {
        let callbacks = Cell::new(0);
        assert!(!apply_current_seek_intent(
            PlayerEventGeneration::from_raw(8),
            42_000,
            |_| false,
            || {
                callbacks.set(callbacks.get() + 1);
                0
            },
            |_, _, _| callbacks.set(callbacks.get() + 1),
            |_| callbacks.set(callbacks.get() + 1),
            |_| callbacks.set(callbacks.get() + 1),
        ));
        assert_eq!(callbacks.get(), 0);
    }

    #[tokio::test]
    async fn source_changes_revalidate_and_application_drain_precedes_teardown() {
        let order = Rc::new(RefCell::new(Vec::new()));
        revalidate_before_source_reconciliation(
            || order.borrow_mut().push("revalidate"),
            || order.borrow_mut().push("source-specific invalidation"),
        );
        let application_order = order.clone();
        let coordinator_order = order.clone();
        let source_order = order.clone();
        let (application_result, coordinator_result, barrier) =
            drain_lastfm_application_before_sources(
                async move {
                    application_order.borrow_mut().push("application drain");
                    Ok::<_, ()>("application")
                },
                || {
                    coordinator_order.borrow_mut().push("coordinator shutdown");
                    "coordinator"
                },
                || {
                    source_order.borrow_mut().push("local playback retirement");
                    source_order.borrow_mut().push("registry shutdown");
                    "barrier"
                },
            )
            .await;
        assert_eq!(application_result, Ok("application"));
        assert_eq!(coordinator_result, "coordinator");
        assert_eq!(barrier, "barrier");
        assert_eq!(
            *order.borrow(),
            [
                "revalidate",
                "source-specific invalidation",
                "application drain",
                "coordinator shutdown",
                "local playback retirement",
                "registry shutdown"
            ]
        );
    }

    #[tokio::test]
    async fn failed_application_drain_remains_visible_and_teardown_continues() {
        let order = Rc::new(RefCell::new(Vec::new()));
        let application_order = order.clone();
        let coordinator_order = order.clone();
        let source_order = order.clone();
        let (application_result, coordinator_result, source_result) =
            drain_lastfm_application_before_sources(
                async move {
                    application_order.borrow_mut().push("application failed");
                    Err::<(), _>("drain failed")
                },
                || {
                    coordinator_order.borrow_mut().push("coordinator shutdown");
                    "coordinator"
                },
                || {
                    source_order.borrow_mut().push("registry shutdown");
                    "sources"
                },
            )
            .await;
        assert_eq!(application_result, Err("drain failed"));
        assert_eq!(coordinator_result, "coordinator");
        assert_eq!(source_result, "sources");
        assert_eq!(
            *order.borrow(),
            [
                "application failed",
                "coordinator shutdown",
                "registry shutdown"
            ]
        );
    }

    #[tokio::test]
    async fn pending_application_drain_blocks_downstream_teardown() {
        let order = Rc::new(RefCell::new(Vec::new()));
        let (release, wait) = async_channel::bounded::<()>(1);
        let application_order = order.clone();
        let coordinator_order = order.clone();
        let source_order = order.clone();
        let drain = drain_lastfm_application_before_sources(
            async move {
                wait.recv().await.unwrap();
                application_order.borrow_mut().push("application drain");
            },
            || coordinator_order.borrow_mut().push("coordinator shutdown"),
            || {
                source_order.borrow_mut().push("registry shutdown");
            },
        );
        tokio::pin!(drain);
        tokio::select! {
            biased;
            _ = &mut drain => panic!("drain completed before release"),
            () = tokio::task::yield_now() => {}
        }
        assert!(order.borrow().is_empty());
        release.send(()).await.unwrap();
        drain.await;
        assert_eq!(
            *order.borrow(),
            [
                "application drain",
                "coordinator shutdown",
                "registry shutdown"
            ]
        );
    }

    #[tokio::test]
    async fn available_lastfm_database_is_attached_exactly_once() {
        let calls = Cell::new(0);
        let outcome = compose_lastfm_database(LastFmApplicationPhase::AwaitingDatabase, || {
            calls.set(calls.get() + 1);
            Ok::<_, LastFmApplicationAdmissionError>(std::future::ready(Ok::<
                (),
                LastFmApplicationCommandError,
            >(())))
        })
        .await;

        assert_eq!(outcome, LastFmDatabaseCompositionOutcome::Attached);
        assert_eq!(calls.get(), 1);
    }

    #[tokio::test]
    async fn unavailable_lastfm_build_never_receives_database_handle() {
        let calls = Cell::new(0);
        let outcome = compose_lastfm_database(LastFmApplicationPhase::UnavailableBuild, || {
            calls.set(calls.get() + 1);
            Ok::<_, LastFmApplicationAdmissionError>(std::future::ready(Ok::<
                (),
                LastFmApplicationCommandError,
            >(())))
        })
        .await;

        assert_eq!(outcome, LastFmDatabaseCompositionOutcome::UnavailableBuild);
        assert_eq!(calls.get(), 0);
    }

    #[tokio::test]
    async fn retired_lastfm_owner_never_receives_database_handle() {
        let calls = Cell::new(0);
        let outcome = compose_lastfm_database(LastFmApplicationPhase::ShuttingDown, || {
            calls.set(calls.get() + 1);
            Ok::<_, LastFmApplicationAdmissionError>(std::future::ready(Ok::<
                (),
                LastFmApplicationCommandError,
            >(())))
        })
        .await;

        assert_eq!(outcome, LastFmDatabaseCompositionOutcome::Retired);
        assert_eq!(calls.get(), 0);
    }

    #[tokio::test]
    async fn closed_lastfm_database_admission_is_benign_retirement() {
        let outcome = compose_lastfm_database(LastFmApplicationPhase::AwaitingDatabase, || {
            Err::<std::future::Ready<Result<(), LastFmApplicationCommandError>>, _>(
                LastFmApplicationAdmissionError::Closed,
            )
        })
        .await;

        assert_eq!(outcome, LastFmDatabaseCompositionOutcome::Retired);
    }

    #[tokio::test]
    async fn stopped_lastfm_database_completion_is_benign_retirement() {
        let outcome = compose_lastfm_database(LastFmApplicationPhase::AwaitingDatabase, || {
            Ok::<_, LastFmApplicationAdmissionError>(std::future::ready(Err(
                LastFmApplicationCommandError::OwnerStopped,
            )))
        })
        .await;

        assert_eq!(outcome, LastFmDatabaseCompositionOutcome::Retired);
    }

    #[test]
    fn direct_source_invalidation_revalidates_then_retires_before_output() {
        let order = RefCell::new(Vec::new());
        assert!(invalidate_owned_playback_after_registry_change(
            || order.borrow_mut().push("revalidate"),
            || {
                order.borrow_mut().push("clear queue proof");
                true
            },
            || order.borrow_mut().push("typed retirement"),
            || order.borrow_mut().push("output stop"),
            || order.borrow_mut().push("ui reset"),
        ));
        assert_eq!(
            *order.borrow(),
            [
                "revalidate",
                "clear queue proof",
                "typed retirement",
                "output stop",
                "ui reset"
            ]
        );
    }

    #[test]
    fn unrelated_source_invalidation_only_revalidates_exact_authority() {
        let order = RefCell::new(Vec::new());
        assert!(!invalidate_owned_playback_after_registry_change(
            || order.borrow_mut().push("revalidate"),
            || {
                order.borrow_mut().push("source-specific clear check");
                false
            },
            || order.borrow_mut().push("unexpected retirement"),
            || order.borrow_mut().push("unexpected output stop"),
            || order.borrow_mut().push("unexpected ui reset"),
        ));
        assert_eq!(
            *order.borrow(),
            ["revalidate", "source-specific clear check"]
        );
    }

    #[test]
    fn only_receiver_facing_external_errors_force_terminal_retirement() {
        assert_eq!(
            playback_error_disposition(None),
            PlaybackErrorDisposition::Retry
        );
        let source_id = crate::architecture::SourceId::external();
        assert_eq!(
            playback_error_disposition(Some(source_id)),
            PlaybackErrorDisposition::RetireExternal {
                source_id,
                retirement: crate::lastfm::playback_coordinator::LastFmPlaybackRetirement::Terminal,
            }
        );
    }

    #[test]
    fn terminal_events_clear_session_before_coordinator_output_and_source() {
        let order = RefCell::new(Vec::new());
        retire_terminal_playback_in_order(
            || order.borrow_mut().push("session proof"),
            || order.borrow_mut().push("coordinator"),
            || order.borrow_mut().push("output"),
            || order.borrow_mut().push("source"),
        );
        assert_eq!(
            *order.borrow(),
            ["session proof", "coordinator", "output", "source"]
        );
    }

    fn local_history_row(track_id: &str, uri: &str, play_count: u32) -> TrackObject {
        let row = TrackObject::new(
            1,
            "Title",
            180,
            "Artist",
            "Album",
            "Genre",
            "",
            2026,
            "2026-07-18",
            320,
            48_000,
            play_count,
            "flac",
            uri,
        );
        row.set_track_id(track_id);
        row
    }

    fn sidebar_entry(id: &str, name: &str, kind: PlaylistSidebarKind) -> PlaylistSidebarEntry {
        PlaylistSidebarEntry::new(id, name, kind)
    }

    fn sidebar_snapshot(
        revision: i64,
        entries: Vec<PlaylistSidebarEntry>,
    ) -> PlaylistSidebarSnapshot {
        PlaylistSidebarSnapshot::new(
            PlaylistSidebarRevision::new(revision).expect("valid test revision"),
            PlaylistSidebarState::Ready(entries),
        )
    }

    #[test]
    fn reversed_create_and_import_snapshots_cannot_erase_rows() {
        let mut reducer = PlaylistSidebarUiReducer::default();
        let created = sidebar_entry(
            "created-id",
            "Created",
            PlaylistSidebarKind::EditableRegular,
        );
        let imported = sidebar_entry(
            "imported-id",
            "Imported",
            PlaylistSidebarKind::EditableRegular,
        );

        assert!(reducer.apply(sidebar_snapshot(2, vec![created.clone(), imported.clone()],)));
        assert!(!reducer.apply(sidebar_snapshot(1, Vec::new())));
        assert_eq!(reducer.entries(), &[created, imported]);
    }

    #[test]
    fn reversed_rename_and_delete_snapshots_cannot_revert_or_resurrect() {
        let mut renamed = PlaylistSidebarUiReducer::default();
        let after = sidebar_entry("playlist-id", "After", PlaylistSidebarKind::EditableRegular);
        assert!(renamed.apply(sidebar_snapshot(9, vec![after.clone()])));
        assert!(!renamed.apply(sidebar_snapshot(
            8,
            vec![sidebar_entry(
                "playlist-id",
                "Before",
                PlaylistSidebarKind::EditableRegular,
            )],
        )));
        assert_eq!(renamed.entries(), &[after]);

        let mut deleted = PlaylistSidebarUiReducer::default();
        assert!(deleted.apply(sidebar_snapshot(11, Vec::new())));
        assert!(!deleted.apply(sidebar_snapshot(
            10,
            vec![sidebar_entry(
                "deleted-id",
                "Deleted",
                PlaylistSidebarKind::EditableRegular,
            )],
        )));
        assert!(deleted.entries().is_empty());
    }

    #[test]
    fn reversed_linked_kind_and_equal_revision_snapshots_are_ignored() {
        use crate::db::entities::server_playlist_link::{
            ServerPlaylistLocalState, ServerPlaylistRemoteState,
        };

        let mut reducer = PlaylistSidebarUiReducer::default();
        let linked = sidebar_entry(
            "mirror-id",
            "Mirror",
            PlaylistSidebarKind::PullMirror {
                local_state: ServerPlaylistLocalState::Clean,
                remote_state: ServerPlaylistRemoteState::Present,
            },
        );
        assert!(reducer.apply(sidebar_snapshot(4, vec![linked.clone()])));
        assert!(!reducer.apply(sidebar_snapshot(
            3,
            vec![sidebar_entry(
                "mirror-id",
                "Mirror",
                PlaylistSidebarKind::EditableRegular,
            )],
        )));
        assert!(!reducer.apply(sidebar_snapshot(4, Vec::new())));
        assert_eq!(reducer.entries(), &[linked]);
    }

    #[test]
    fn first_revision_zero_and_fresh_reducer_restart_are_accepted() {
        let entry = sidebar_entry("zero-id", "Zero", PlaylistSidebarKind::EditableRegular);
        for mut reducer in [
            PlaylistSidebarUiReducer::default(),
            PlaylistSidebarUiReducer::default(),
        ] {
            assert!(reducer.apply(sidebar_snapshot(0, vec![entry.clone()])));
            assert_eq!(
                reducer.revision(),
                Some(PlaylistSidebarRevision::new(0).unwrap())
            );
            assert!(reducer.contains("zero-id"));
        }
    }

    #[test]
    fn unavailable_snapshot_clears_rows_and_requires_active_fallback() {
        let mut reducer = PlaylistSidebarUiReducer::default();
        assert!(reducer.apply(sidebar_snapshot(
            0,
            vec![sidebar_entry(
                "active-id",
                "Active",
                PlaylistSidebarKind::EditableRegular,
            )],
        )));
        assert!(reducer.contains("active-id"));
        assert!(reducer.apply(PlaylistSidebarSnapshot::new(
            PlaylistSidebarRevision::new(1).unwrap(),
            PlaylistSidebarState::Unavailable,
        )));
        assert!(!reducer.is_available());
        assert!(!reducer.contains("active-id"));
        assert!(reducer.requires_active_fallback(Some("active-id")));
        assert!(reducer.entries().is_empty());
    }

    #[test]
    fn missing_active_playlist_snapshot_selects_the_structural_local_source() {
        let store = gtk::gio::ListStore::new::<SourceObject>();
        store.append(&SourceObject::header("Lokal", HeaderKind::Local));
        // A display-name decoy must not become the fallback authority.
        store.append(&SourceObject::source(
            "Local",
            "radio-search",
            "network-workgroup-symbolic",
        ));
        store.append(&SourceObject::source(
            "Bibliothek",
            "local",
            "folder-music-symbolic",
        ));
        store.append(&SourceObject::header(
            "Wiedergabelisten",
            HeaderKind::Playlists,
        ));
        store.append(&SourceObject::playlist_entry(
            &crate::local::playlist_sidebar::PlaylistSidebarEntry::new(
                "removed-playlist-id",
                "Removed",
                crate::local::playlist_sidebar::PlaylistSidebarKind::EditableRegular,
            ),
        ));
        store.append(&SourceObject::header(
            "Internetradio",
            HeaderKind::InternetRadio,
        ));
        let target = replace_playlist_sidebar_rows(&store, &[], Some("removed-playlist-id"));

        assert_eq!(target, PlaylistSidebarSelectionTarget::Position(2));
        assert!(store
            .item(2)
            .and_downcast::<SourceObject>()
            .is_some_and(|source| {
                source.source_id() == Some(crate::architecture::SourceId::local())
            }));
        assert!((0..store.n_items()).all(|position| {
            store
                .item(position)
                .and_downcast::<SourceObject>()
                .is_some_and(|source| !source.is_playlist())
        }));
    }

    #[test]
    fn replacement_guard_spans_model_mutation_and_restores_prior_state() {
        let replacing = Cell::new(false);
        {
            let _replacement = PlaylistSidebarReplacementGuard::enter(&replacing);
            assert!(
                replacing.get(),
                "intermediate selection signals must be suppressed"
            );
        }
        assert!(!replacing.get());

        replacing.set(true);
        {
            let _nested = PlaylistSidebarReplacementGuard::enter(&replacing);
            assert!(replacing.get());
        }
        assert!(
            replacing.get(),
            "a nested guard must preserve its caller's suppression"
        );
    }

    #[test]
    fn architecture_track_projection_preserves_the_exact_rating_state() {
        let rating = TrackRating::read_only(Some(Rating::new(73).unwrap()));
        let track = Track {
            id: uuid::Uuid::nil(),
            native_track_id: Some(crate::architecture::TrackId::new("rating-track").unwrap()),
            title: "Title".to_string(),
            artist_name: "Artist".to_string(),
            album_artist_name: None,
            artist_id: None,
            album_title: "Album".to_string(),
            album_id: None,
            track_number: Some(1),
            disc_number: Some(1),
            duration_secs: Some(180),
            composer: None,
            genre: None,
            year: None,
            file_path: None,
            stream_url: None,
            cover_art_url: None,
            date_added: None,
            date_modified: None,
            bitrate_kbps: None,
            sample_rate_hz: None,
            format: None,
            play_count: None,
            rating,
            last_played: None,
        };

        let source_id = crate::architecture::SourceId::random();
        let row = arch_remote_track_to_object(&track, source_id, 9, 17);
        assert_eq!(row.track_id(), "rating-track");
        assert_eq!(row.rating(), rating);
        assert_eq!(row.source_id(), Some(source_id));
        assert_eq!(row.source_session_epoch(), Some(9));
        assert_eq!(row.source_catalogue_generation(), Some(17));
    }

    #[test]
    fn committed_metadata_replaces_only_the_exact_existing_local_identity() {
        let original = local_history_row("track-a", "file:///old/a.flac", 2);
        let unrelated = local_history_row("track-b", "file:///music/b.flac", 7);
        original.set_rating(TrackRating::writable(None));
        unrelated.set_rating(TrackRating::writable(Some(Rating::new(90).unwrap())));
        let mut rows = vec![original, unrelated.clone()];
        let replacement = local_history_row("track-a", "file:///new/a.flac", 3);
        replacement.set_rating(TrackRating::writable(Some(Rating::new(73).unwrap())));

        assert!(replace_existing_local_track(&mut rows, &replacement));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].track_id(), "track-a");
        assert_eq!(rows[0].uri(), "file:///new/a.flac");
        assert_eq!(rows[0].play_count(), 3);
        assert_eq!(
            rows[0].rating(),
            TrackRating::writable(Some(Rating::new(73).unwrap()))
        );
        assert_eq!(rows[1].track_id(), unrelated.track_id());
        assert_eq!(rows[1].play_count(), 7);
        assert_eq!(
            rows[1].rating(),
            TrackRating::writable(Some(Rating::new(90).unwrap()))
        );
    }

    #[test]
    fn committed_metadata_never_uri_matches_or_appends_a_missing_row() {
        let retained = local_history_row("track-a", "file:///music/shared.flac", 2);
        let mut rows = vec![retained.clone()];

        let same_uri_wrong_id =
            local_history_row("remote-collision", "file:///music/shared.flac", 99);
        assert!(!replace_existing_local_track(&mut rows, &same_uri_wrong_id));
        let missing = local_history_row("track-missing", "file:///music/missing.flac", 1);
        assert!(!replace_existing_local_track(&mut rows, &missing));

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].track_id(), retained.track_id());
        assert_eq!(rows[0].play_count(), 2);
    }

    fn library_track(path: &str) -> Track {
        Track {
            id: uuid::Uuid::nil(),
            native_track_id: Some(crate::architecture::TrackId::new(path).unwrap()),
            title: "Title".to_string(),
            artist_name: "Artist".to_string(),
            album_artist_name: None,
            artist_id: None,
            album_title: "Album".to_string(),
            album_id: None,
            track_number: Some(1),
            disc_number: Some(1),
            duration_secs: Some(180),
            composer: None,
            genre: None,
            year: None,
            file_path: Some(path.into()),
            stream_url: None,
            cover_art_url: None,
            date_added: None,
            date_modified: None,
            bitrate_kbps: None,
            sample_rate_hz: None,
            format: None,
            play_count: None,
            rating: TrackRating::writable(None),
            last_played: None,
        }
    }

    /// A burst of per-row events already queued is folded into one batch;
    /// the first other event ends it and is handed back, and events behind
    /// that stay queued for later.
    #[test]
    fn queued_row_events_coalesce_until_another_event() {
        // Row identity is the file URI, so the fixture paths must be absolute
        // on the host platform (`/music/…` has no drive and no URI on Windows).
        let path = |name: &str| {
            if cfg!(windows) {
                format!(r"C:\music\{name}")
            } else {
                format!("/music/{name}")
            }
        };
        let uri = |name: &str| {
            url::Url::from_file_path(path(name))
                .expect("absolute fixture path")
                .to_string()
        };
        let (tx, rx) = async_channel::unbounded();
        for event in [
            LibraryEvent::TrackRemoved(path("b.flac").into()),
            LibraryEvent::TrackUpserted(Box::new(library_track(&path("c.flac")))),
            LibraryEvent::ScanComplete,
            LibraryEvent::TrackRemoved(path("d.flac").into()),
        ] {
            tx.try_send(event).unwrap();
        }
        let first = LibraryEvent::TrackUpserted(Box::new(library_track(&path("a.flac"))));

        let (batch, next) = coalesce_local_row_events(first, &rx);

        assert_eq!(batch.len(), 3);
        assert!(matches!(next, Some(LibraryEvent::ScanComplete)));
        assert!(
            matches!(rx.try_recv(), Ok(LibraryEvent::TrackRemoved(removed)) if removed == std::path::Path::new(&path("d.flac")))
        );

        let mut rows = vec![arch_track_to_object(&library_track(&path("b.flac")))];
        batch.apply_to_rows(&mut rows);
        let uris: Vec<_> = rows.iter().map(TrackObject::uri).collect();
        assert_eq!(uris, [uri("a.flac"), uri("c.flac")]);
    }

    fn disconnected_visible_snapshot(
        revision: u64,
    ) -> crate::source_lifecycle::LifecycleSnapshot<crate::source_registry::AcceptedView> {
        crate::source_lifecycle::LifecycleSnapshot {
            revision,
            state: crate::source_lifecycle::SourceState::Dormant,
            session_epoch: None,
            provenance: crate::source_lifecycle::ProvenanceSet::default(),
            visibility: crate::source_lifecycle::SourceVisibility::Visible,
            retention: crate::source_lifecycle::Retention::Retained,
            catalogue: None,
            views: HashMap::new(),
            failure: None,
            refresh_failures: HashMap::new(),
            pending_connect: None,
            pending_refreshes: HashMap::new(),
            pending_retirements: 0,
        }
    }

    #[test]
    fn saved_and_environment_startup_share_the_persisted_source_owner() {
        let persisted = SourceId::random();
        let mut sources = vec![
            SourceObject::header("Subsonic", HeaderKind::Subsonic),
            SourceObject::manual(
                "Saved",
                "subsonic",
                "HTTPS://MUSIC.EXAMPLE.TEST:443/base/",
                persisted,
            ),
        ];

        let connection_attempt = upsert_environment_source(
            &mut sources,
            "Subsonic (env)",
            "subsonic",
            "https://music.example.test/base",
        );

        let owners: Vec<_> = sources
            .iter()
            .filter(|source| {
                super::super::server_dialogs::same_remote_endpoint(
                    &source.backend_type(),
                    &source.server_url(),
                    "subsonic",
                    "https://music.example.test/base",
                )
            })
            .collect();
        assert_eq!(owners.len(), 1);
        assert_eq!(connection_attempt.source_id, persisted);
        assert_eq!(owners[0].source_id(), Some(persisted));
        assert!(owners[0].manually_added());
        assert!(owners[0].connecting());
    }

    #[test]
    fn accepted_reconnect_clears_connecting_on_an_already_connected_owner() {
        let persisted = SourceId::random();
        let saved = SourceObject::manual(
            "Saved",
            "subsonic",
            "HTTPS://MUSIC.EXAMPLE.TEST:443/base/",
            persisted,
        );
        saved.set_connected(true);
        let mut sources = vec![
            SourceObject::header("Subsonic", HeaderKind::Subsonic),
            saved.clone(),
        ];

        let connection_attempt = upsert_environment_source(
            &mut sources,
            "Subsonic (env)",
            "subsonic",
            "https://music.example.test/base",
        );

        assert_eq!(connection_attempt.source_id, persisted);
        assert!(saved.connected());
        assert!(saved.connecting());
        saved.set_connecting_generation(42);

        let store = gtk::gio::ListStore::new::<SourceObject>();
        for source in sources {
            store.append(&source);
        }
        let accepted_index = accept_remote_publication(&store, None, persisted, 42);

        assert_eq!(
            accepted_index,
            Some(AcceptedRemotePublication {
                index: 1,
                rebound: true,
            })
        );
        assert!(saved.connected());
        assert!(!saved.connecting());
    }

    #[test]
    fn failed_environment_reconnect_clears_only_the_exact_owner_spinner() {
        let persisted = SourceId::random();
        let other_id = SourceId::random();
        let saved = SourceObject::manual(
            "Saved",
            "subsonic",
            "https://music.example.test/base",
            persisted,
        );
        saved.set_connected(true);
        saved.set_connecting_generation(41);
        let other =
            SourceObject::manual("Other", "subsonic", "https://other.example.test", other_id);
        other.set_connecting_generation(81);

        let store = gtk::gio::ListStore::new::<SourceObject>();
        store.append(&SourceObject::header("Subsonic", HeaderKind::Subsonic));
        store.append(&saved);
        store.append(&other);

        // Retry B takes over the same row after failure A was queued but
        // before GTK receives it. Failure A must not clear retry B's spinner.
        saved.set_connecting_generation(42);
        assert_eq!(clear_failed_remote_connection(&store, persisted, 41), None);
        assert!(saved.connecting());
        assert_eq!(
            clear_failed_remote_connection(&store, persisted, 42),
            Some(1)
        );
        assert!(
            saved.connected(),
            "a failed reconnect keeps the prior session"
        );
        assert!(!saved.connecting());
        assert!(other.connecting());
        assert_eq!(clear_failed_remote_connection(&store, persisted, 42), None);
        saved.set_connecting(true);
        assert_eq!(
            clear_failed_remote_connection(&store, persisted, 42),
            None,
            "a generic/manual retry invalidates the environment token"
        );
        assert!(saved.connecting());
        saved.set_connecting(false);
        assert_eq!(clear_failed_remote_connection(&store, other_id, 82), None);
        assert!(other.connecting());
        assert_eq!(
            clear_failed_remote_connection(&store, other_id, 81),
            Some(2)
        );
    }

    #[test]
    fn predecessor_publication_does_not_clear_replacement_spinner() {
        let source_id = SourceId::random();
        let source =
            SourceObject::manual("Saved", "subsonic", "https://music.example.test", source_id);
        source.set_connected(true);
        source.set_connecting_generation(2);
        let store = gtk::gio::ListStore::new::<SourceObject>();
        store.append(&source);

        assert_eq!(
            accept_remote_publication(&store, None, source_id, 1),
            Some(AcceptedRemotePublication {
                index: 0,
                rebound: false,
            })
        );
        assert!(source.connected());
        assert!(source.connecting());
        assert_eq!(source.connecting_generation(), Some(2));

        assert_eq!(
            accept_remote_publication(&store, None, source_id, 2),
            Some(AcceptedRemotePublication {
                index: 0,
                rebound: true,
            })
        );
        assert!(!source.connecting());
    }

    #[test]
    fn fallback_matching_uses_stable_source_key_not_row_position() {
        let local = SourceObject::source("Local", "local", "folder-music-symbolic");
        let remote = SourceObject::manual(
            "Remote",
            "subsonic",
            "https://music.example.test",
            SourceId::random(),
        );

        assert!(source_matches_navigation_key(&local, "local"));
        assert!(source_matches_navigation_key(
            &remote,
            &remote.source_id().expect("remote identity").to_string()
        ));
        assert!(!source_matches_navigation_key(&remote, "local"));
    }

    #[test]
    fn playlist_navigation_matching_uses_typed_identity_not_compatibility_backend() {
        let playlist = SourceObject::playlist_entry(&PlaylistSidebarEntry::new(
            "typed-id",
            "Typed",
            PlaylistSidebarKind::EditableRegular,
        ));
        // Even malformed compatibility fields cannot override the closed
        // playlist navigation namespace once typed identity is present.
        playlist.set_source_id(SourceId::local());
        for compatibility_backend in ["unexpected-legacy-value", "local", "radio-topvote"] {
            playlist.set_compatibility_backend_type_for_test(compatibility_backend);
            assert!(source_matches_navigation_key(
                &playlist,
                "playlist:typed-id"
            ));
            assert!(!source_matches_navigation_key(&playlist, "local"));
            assert!(!source_matches_navigation_key(&playlist, "radio-topvote"));
        }

        let impostor = SourceObject::source("Impostor", "playlist", "view-list-symbolic");
        assert!(!source_matches_navigation_key(&impostor, "playlist:"));
    }

    #[test]
    fn retained_passwordless_disconnect_falls_back_before_row_rebind_can_reconnect() {
        let source_id = SourceId::random();
        let source_key = source_id.to_string();
        let mut reducer = SourceReducerState::default();
        reducer.published_catalogues.insert(source_id, (41, 7));
        let baseline = crate::source_lifecycle::LifecycleBaseline {
            revision: 9,
            shutting_down: false,
            sources: vec![(source_id, disconnected_visible_snapshot(9))],
        };

        let plan =
            SourceBaselinePlan::new(&reducer, &baseline, &source_key, false, &HashSet::new());
        assert_eq!(plan.clear_projections, vec![source_id]);

        let mut navigation = SourceNavigation::new(source_key.clone());
        let mut active_source_key = source_key.clone();
        assert!(apply_local_navigation_fallback(
            &mut navigation,
            &mut active_source_key,
            &source_key,
        ));
        assert_eq!(active_source_key, "local");
        assert!(navigation.is_key("local"));

        // Model the stable-key restoration that follows connected=false row
        // rebind. Because fallback was part of the authoritative baseline
        // phase, it chooses Local and never re-enters passwordless DAAP.
        let local = SourceObject::source("Local", "local", "folder-music-symbolic");
        let remote = SourceObject::discovered("mini", "daap", "http://mini.local:3689");
        remote.set_requires_password(false);
        remote.set_connected(false);
        let restored = [&local, &remote]
            .into_iter()
            .find(|source| source_matches_navigation_key(source, &active_source_key))
            .expect("visible fallback row");
        let passwordless_reconnects = usize::from(
            restored.backend_type() == "daap"
                && !restored.connected()
                && !restored.requires_password(),
        );
        assert_eq!(restored.backend_type(), "local");
        assert_eq!(passwordless_reconnects, 0);
    }

    #[test]
    fn hidden_external_registration_is_not_a_published_projection_to_clear() {
        let external_id = SourceId::external();
        let mut external = disconnected_visible_snapshot(11);
        external.visibility = crate::source_lifecycle::SourceVisibility::Hidden;
        external.retention = crate::source_lifecycle::Retention::Ephemeral;
        external.session_epoch = Some(29);
        let baseline = crate::source_lifecycle::LifecycleBaseline {
            revision: 11,
            shutting_down: false,
            sources: vec![(external_id, external)],
        };

        let plan = SourceBaselinePlan::new(
            &SourceReducerState::default(),
            &baseline,
            "local",
            false,
            &HashSet::new(),
        );

        assert!(plan.hidden_sources.contains(&external_id));
        assert!(plan.clear_projections.is_empty());
        assert!(!plan.clear_radio_projection);
    }

    #[test]
    fn hidden_pre_catalogue_source_clears_its_owned_sidebar_projection() {
        let source_id = SourceId::random();
        let mut hidden = disconnected_visible_snapshot(12);
        hidden.visibility = crate::source_lifecycle::SourceVisibility::Hidden;
        hidden.retention = crate::source_lifecycle::Retention::Ephemeral;
        let baseline = crate::source_lifecycle::LifecycleBaseline {
            revision: 12,
            shutting_down: false,
            sources: vec![(source_id, hidden)],
        };
        let ui_owned_sources = HashSet::from([source_id]);

        let plan = SourceBaselinePlan::new(
            &SourceReducerState::default(),
            &baseline,
            &source_id.to_string(),
            false,
            &ui_owned_sources,
        );

        assert_eq!(plan.clear_projections, vec![source_id]);
    }

    #[test]
    fn selected_radio_view_without_a_publication_is_invalidated_when_its_source_is_lost() {
        let radio_id = SourceId::radio_browser();
        let reducer = SourceReducerState::default();
        let baseline = crate::source_lifecycle::LifecycleBaseline {
            revision: 3,
            shutting_down: false,
            sources: vec![(radio_id, disconnected_visible_snapshot(3))],
        };

        let plan = SourceBaselinePlan::new(
            &reducer,
            &baseline,
            super::super::radio::TOP_VOTE_SOURCE_KEY,
            false,
            &HashSet::new(),
        );

        assert!(plan.clear_radio_projection);
        assert!(reducer.published_views.is_empty());
        assert_eq!(plan.radio_session_epoch, None);
    }

    #[test]
    fn exact_current_near_me_consent_prerequisite_is_not_misclassified_as_source_loss() {
        let radio_id = SourceId::radio_browser();
        let reducer = SourceReducerState::default();
        let baseline = crate::source_lifecycle::LifecycleBaseline {
            revision: 3,
            shutting_down: false,
            sources: vec![(radio_id, disconnected_visible_snapshot(3))],
        };
        let mut navigation = SourceNavigation::new("local");
        let stale = navigation.select(super::super::radio::NEARME_SOURCE_KEY);
        let current = navigation.select(super::super::radio::NEARME_SOURCE_KEY);

        assert!(!current_near_me_prerequisite(
            super::super::radio::NEARME_SOURCE_KEY,
            &navigation,
            Some(&stale),
        ));
        assert!(current_near_me_prerequisite(
            super::super::radio::NEARME_SOURCE_KEY,
            &navigation,
            Some(&current),
        ));
        let plan = SourceBaselinePlan::new(
            &reducer,
            &baseline,
            super::super::radio::NEARME_SOURCE_KEY,
            true,
            &HashSet::new(),
        );
        assert!(!plan.clear_radio_projection);

        navigation.select("local");
        assert!(!current_near_me_prerequisite(
            super::super::radio::NEARME_SOURCE_KEY,
            &navigation,
            Some(&current),
        ));
    }

    #[test]
    fn only_the_selected_exact_radio_intent_may_surface_a_setup_failure() {
        let selected = SourceNavigation::new(super::super::radio::TOP_CLICK_SOURCE_KEY);
        assert!(selected_radio_projection_owns_status(
            super::super::radio::TOP_CLICK_SOURCE_KEY,
            &selected,
        ));
        assert!(!selected_radio_projection_owns_status("local", &selected));

        let superseded = SourceNavigation::new("local");
        assert!(!selected_radio_projection_owns_status(
            super::super::radio::TOP_CLICK_SOURCE_KEY,
            &superseded,
        ));
    }

    #[test]
    fn only_the_selected_exact_removable_source_may_surface_a_scan_failure() {
        let source_id = crate::architecture::SourceId::removable("test:failure-owner")
            .expect("removable identity");
        let source_key = source_id.to_string();

        let local = SourceNavigation::new("local");
        assert!(!source_connect_failure_owns_status(
            source_id, true, "local", &local, false,
        ));

        let selected = SourceNavigation::new(source_key.clone());
        assert!(source_connect_failure_owns_status(
            source_id,
            true,
            &source_key,
            &selected,
            false,
        ));

        let superseded = SourceNavigation::new("local");
        assert!(!source_connect_failure_owns_status(
            source_id,
            true,
            &source_key,
            &superseded,
            false,
        ));
    }

    #[test]
    fn accepted_selected_passwordless_generation_reactivates_once_without_reconnect() {
        let remote = SourceObject::discovered("mini", "daap", "http://mini.local:3689");
        let source_id = remote.source_id().expect("stable source");
        let source_key = source_id.to_string();
        remote.set_requires_password(false);
        remote.set_connecting_generation(41);

        let store = gtk::gio::ListStore::new::<SourceObject>();
        store.append(&SourceObject::source(
            "Local",
            "local",
            "folder-music-symbolic",
        ));
        store.append(&remote);

        let mut navigation = SourceNavigation::new("local");
        let request = navigation.select(source_key.clone());
        let mut pending = PendingConnection::new(source_key.clone(), request);
        assert!(pending.bind_lifecycle(source_id, 41, ConnectionIntentKind::PasswordlessDaap,));

        // The baseline reducer updates the row before catalogue publication;
        // its keep-selected rebind is suppressed by the still-live pending
        // guard. Acceptance therefore observes no remaining row mutation.
        remote.set_connected(true);
        assert!(remote.clear_connecting_generation(41));
        let accepted =
            accept_remote_publication(&store, None, source_id, 41).expect("accepted source row");
        assert_eq!(
            accepted,
            AcceptedRemotePublication {
                index: 1,
                rebound: false,
            }
        );
        assert!(remote.connected());
        assert!(!remote.connecting());

        let action = plan_remote_publication_selection(
            Some(&pending),
            &navigation,
            source_id,
            41,
            &source_key,
            accepted,
            1,
            false,
        );
        assert_eq!(action, RemotePublicationSelection::Reactivate(1));

        let mut active_source_key = "local".to_string();
        let mut selected = 1;
        let mut activations = 0;
        let mut passwordless_connects = 1; // the admitted generation G41
        action.apply(|position| {
            selected = position;
            if position == gtk::INVALID_LIST_POSITION {
                return;
            }
            let selected_source = store
                .item(position)
                .and_downcast::<SourceObject>()
                .expect("selected source");
            if selected_source.connected() {
                active_source_key = source_key.clone();
                navigation.select(source_key.clone());
                activations += 1;
            } else if selected_source.backend_type() == "daap"
                && !selected_source.requires_password()
            {
                passwordless_connects += 1;
            }
        });

        assert_eq!(selected, 1);
        assert_eq!(activations, 1);
        assert_eq!(passwordless_connects, 1);
        assert_eq!(active_source_key, source_key);

        assert_eq!(
            plan_remote_publication_selection(
                Some(&pending),
                &navigation,
                source_id,
                42,
                &source_key,
                accepted,
                1,
                false,
            ),
            RemotePublicationSelection::Inactive,
            "a stale lifecycle generation cannot reactivate"
        );
        assert_eq!(
            plan_remote_publication_selection(
                Some(&pending),
                &navigation,
                source_id,
                41,
                &source_key,
                accepted,
                1,
                false,
            ),
            RemotePublicationSelection::Inactive,
            "the reactivation superseded the deferred request exactly once"
        );
    }
}
