//! GTK side of remembered server credentials (#529).
//!
//! A connection task that the user asked to remember hands the secret its
//! server accepted to [`RememberSink`]. The GTK thread then saves it, but only
//! while the row is still the saved server, at the same endpoint, that
//! accepted it. All keyring work goes through one ordered queue
//! ([`ServerCredentials`]), so a removal that follows a save always deletes
//! what the save wrote.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use tracing::{info, warn};

use crate::architecture::backend::BackendResult;
use crate::architecture::error::BackendError;
use crate::architecture::SourceId;
use crate::credentials::ProtectedString;
use crate::jellyfin::client::SessionRetention;
use crate::server_credentials::{
    RememberedCredential, ServerCredentialError, ServerCredentials, ServerEndpoint, ServerKind,
    ServerSecret,
};
use crate::source_registry::SourceRegistry;

use super::objects::SourceObject;

/// What a sign-in dialog offers for remembering the password.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RememberOffer {
    /// Not a saved server, or no native keyring on this platform.
    Hidden,
    /// The box is shown unticked.
    Available,
    /// The keyring did not answer: the box is disabled, with the reason.
    Unavailable,
}

/// A secret a server accepted, on its way from a connection task to the
/// keyring.
pub struct RememberRequest {
    source_id: SourceId,
    server_name: String,
    forgets: u64,
    credential: Result<RememberedCredential, ServerCredentialError>,
    retention: Option<SessionRetention>,
}

/// Carried by a connection task whose user ticked "Remember password".
#[derive(Clone)]
pub struct RememberSink {
    requests: async_channel::Sender<RememberRequest>,
    source_id: SourceId,
    server_name: String,
    /// How many times this server's credentials had been forgotten when the
    /// user asked to remember them. A later forget wins over this request.
    forgets: u64,
    endpoint: ServerEndpoint,
}

impl RememberSink {
    /// Subsonic needs the password itself; see `crate::server_credentials`.
    pub fn subsonic(&self, username: &str, password: &str) {
        self.send(
            ServerSecret::SubsonicPassword {
                username: username.to_owned(),
                password: ProtectedString::new(password),
            },
            None,
        );
    }

    pub fn daap(&self, password: &str) {
        self.send(
            ServerSecret::DaapPassword {
                password: ProtectedString::new(password),
            },
            None,
        );
    }

    /// Remember the session token `AuthenticateByName` minted, never the
    /// password. Saving it also stops the client from revoking it at close.
    pub fn jellyfin(&self, client: &crate::jellyfin::client::JellyfinClient) {
        self.send(
            ServerSecret::JellyfinSession {
                user_id: client.user_id().to_owned(),
                access_token: client.access_token(),
            },
            client.session_retention(),
        );
    }

    /// Remember the Plex token, never the plex.tv password. Take it from the
    /// client before the backend consumes it, and send it once the server
    /// accepted it.
    pub fn plex(&self, token: ProtectedString) {
        self.send(ServerSecret::PlexToken { token }, None);
    }

    fn send(&self, secret: ServerSecret, retention: Option<SessionRetention>) {
        let request = RememberRequest {
            source_id: self.source_id,
            server_name: self.server_name.clone(),
            forgets: self.forgets,
            credential: RememberedCredential::new(self.endpoint.clone(), secret),
            retention,
        };
        if self.requests.try_send(request).is_err() {
            warn!("Remembered server credentials were dropped during shutdown");
        }
    }
}

/// The window's handle to remembered server credentials. GTK thread only.
#[derive(Clone)]
pub struct ServerCredentialsUi {
    service: ServerCredentials,
    requests: async_channel::Sender<RememberRequest>,
    forgets: Rc<RefCell<HashMap<SourceId, u64>>>,
}

impl ServerCredentialsUi {
    pub fn new(service: ServerCredentials) -> (Self, async_channel::Receiver<RememberRequest>) {
        let (requests, received) = async_channel::unbounded();
        (
            Self {
                service,
                requests,
                forgets: Rc::default(),
            },
            received,
        )
    }

    fn forgets(&self, source_id: SourceId) -> u64 {
        self.forgets.borrow().get(&source_id).copied().unwrap_or(0)
    }

    /// Record a forget, so a secret accepted by a sign-in that started before
    /// it is not remembered after it.
    fn note_forget(&self, source_id: SourceId) {
        let mut forgets = self.forgets.borrow_mut();
        let count = forgets.entry(source_id).or_insert(0);
        *count = count.wrapping_add(1);
    }

    /// Whether this server was forgotten after `request`'s sign-in started.
    fn forgotten_since(&self, source_id: SourceId, forgets: u64) -> bool {
        self.forgets(source_id) != forgets
    }

    pub const fn service(&self) -> &ServerCredentials {
        &self.service
    }

    pub const fn supported(&self) -> bool {
        self.service.supported()
    }

    /// The offer for a dialog that is about to add a saved server.
    pub const fn add_server_offer(&self) -> RememberOffer {
        if self.supported() {
            RememberOffer::Available
        } else {
            RememberOffer::Hidden
        }
    }

    /// A sink for a connection the user asked to remember, or `None`.
    pub fn sink(
        &self,
        remember: bool,
        source_id: SourceId,
        server_name: &str,
        backend_type: &str,
        server_url: &str,
    ) -> Option<RememberSink> {
        if !remember || !self.supported() {
            return None;
        }
        Some(RememberSink {
            requests: self.requests.clone(),
            source_id,
            server_name: server_name.to_owned(),
            forgets: self.forgets(source_id),
            endpoint: ServerEndpoint::new(backend_type, server_url)?,
        })
    }
}

/// The endpoint of a sidebar row that may remember its credentials: only a
/// saved server, never a discovered one, whose announcement is unauthenticated
/// and which has no removal to delete the entry with.
pub fn remembered_endpoint(
    source: &SourceObject,
    ui: &ServerCredentialsUi,
) -> Option<ServerEndpoint> {
    if !ui.supported() || !source.manually_added() || source.is_header() {
        return None;
    }
    ServerEndpoint::new(&source.backend_type(), &source.server_url())
}

/// Whether a save may still write `endpoint` for this row: it must be the
/// same saved server, at the same endpoint, that accepted the secret, and
/// still hold its saved-server claim. A removal releases that claim at once,
/// before its row leaves the sidebar, so a secret accepted while the server
/// was being removed is never written after the removal's delete.
fn admits_save(
    source: Option<&SourceObject>,
    endpoint: &ServerEndpoint,
    still_saved: bool,
) -> bool {
    still_saved
        && source.is_some_and(|source| {
            source.manually_added()
                && ServerEndpoint::new(&source.backend_type(), &source.server_url()).as_ref()
                    == Some(endpoint)
        })
}

fn sidebar_source(store: &gtk::gio::ListStore, source_id: SourceId) -> Option<SourceObject> {
    (0..store.n_items()).find_map(|index| {
        store
            .item(index)
            .and_downcast::<SourceObject>()
            .filter(|source| source.source_id() == Some(source_id))
    })
}

fn toast(toast_overlay: &adw::ToastOverlay, message: &str) {
    toast_overlay.add_toast(
        adw::Toast::builder()
            .title(message)
            .use_markup(false)
            .build(),
    );
}

/// Save every accepted secret that is still admitted, in arrival order.
pub fn spawn_remember_loop(
    ui: ServerCredentialsUi,
    requests: async_channel::Receiver<RememberRequest>,
    sidebar_store: gtk::gio::ListStore,
    remote_provenance: crate::source_registry::ProvenanceClaims,
    toast_overlay: adw::ToastOverlay,
) {
    glib::MainContext::ref_thread_default().spawn_local(async move {
        while let Ok(request) = requests.recv().await {
            let RememberRequest {
                source_id,
                server_name,
                forgets,
                credential,
                retention,
            } = request;
            let source = sidebar_source(&sidebar_store, source_id);
            let Ok(credential) = credential else {
                warn!("Server credentials cannot be remembered");
                toast(&toast_overlay, &save_failed_message(&server_name));
                continue;
            };
            let still_saved = remote_provenance.contains(
                source_id,
                crate::source_lifecycle::SourceProvenance::Saved,
                "saved-config",
            );
            if !admits_save(source.as_ref(), credential.endpoint(), still_saved)
                || ui.forgotten_since(source_id, forgets)
            {
                // Removed, changed or forgotten while connecting. Nothing is
                // written, and a minted Jellyfin session stays owned, so
                // close revokes it.
                info!("Not remembering credentials the user no longer wants remembered");
                continue;
            }
            let saved = ui.service.save(source_id, credential);
            match saved.await {
                Ok(()) => {
                    if let Some(retention) = retention {
                        retention.keep_after_close();
                    }
                    if let Some(source) = source {
                        source.set_remembered_credentials_rejected(false);
                    }
                    info!("Server credentials remembered in the system keyring");
                }
                Err(_) => {
                    warn!("Could not remember server credentials in the system keyring");
                    toast(&toast_overlay, &save_failed_message(&server_name));
                }
            }
        }
    });
}

fn save_failed_message(server_name: &str) -> String {
    rust_i18n::t!("dialogs.remembered_password_not_saved", name = server_name).into_owned()
}

/// Why a forget was requested.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForgetReason {
    /// The user chose "Forget Saved Password": report the outcome.
    Requested,
    /// The server was removed: report only a failure to delete an entry.
    ServerRemoved,
}

/// Delete one saved server's remembered credentials, signing a remembered
/// Jellyfin session out first.
pub fn forget(
    ui: &ServerCredentialsUi,
    source_id: SourceId,
    server_name: String,
    reason: ForgetReason,
    toast_overlay: adw::ToastOverlay,
) {
    if !ui.supported() {
        return;
    }
    ui.note_forget(source_id);
    // Queued now, so it runs after every earlier save of this server.
    let forgotten = ui.service.forget(source_id);
    glib::MainContext::ref_thread_default().spawn_local(async move {
        let result = forgotten.await;
        if result.is_err() {
            warn!("Could not delete remembered server credentials");
        }
        if let Some(message) = forget_message(result, reason, &server_name) {
            toast(&toast_overlay, &message);
        }
    });
}

/// The toast for a forget, if any. `Ok(true)` means an entry was deleted.
fn forget_message(
    result: Result<bool, ServerCredentialError>,
    reason: ForgetReason,
    server_name: &str,
) -> Option<String> {
    match (result, reason) {
        (Ok(true), ForgetReason::Requested) => Some(
            rust_i18n::t!("dialogs.remembered_password_forgotten", name = server_name).into_owned(),
        ),
        (Ok(false), ForgetReason::Requested) => {
            Some(rust_i18n::t!("dialogs.remembered_password_none", name = server_name).into_owned())
        }
        (Ok(_), ForgetReason::ServerRemoved) => None,
        (Err(_), _) => Some(
            rust_i18n::t!(
                "dialogs.remembered_password_not_removed",
                name = server_name
            )
            .into_owned(),
        ),
    }
}

/// Delete whatever an earlier session remembered for `source_id`, because the
/// user just signed in to it without asking to remember. Queued now, so it
/// runs before anything this sign-in may save.
///
/// This counts as a forget: a sign-in still running from before, whose
/// request may reach the keyring queue after this deletion, must not save
/// what the user has just declined. A sink taken afterwards is unaffected.
pub fn discard(ui: &ServerCredentialsUi, source_id: SourceId) {
    if !ui.supported() {
        return;
    }
    ui.note_forget(source_id);
    let deleted = ui.service.delete(source_id);
    glib::MainContext::ref_thread_default().spawn_local(async move {
        if deleted.await.is_err() {
            warn!("Could not delete earlier remembered server credentials");
        }
    });
}

/// Whether a connection failure retires remembered credentials: only a
/// rejection of exactly those credentials does. A timeout or an unreachable
/// server keeps them for the next attempt.
pub const fn rejects_remembered_credentials(
    kind: Option<super::source_navigation::ConnectionIntentKind>,
    category: crate::source_lifecycle::FailureCategory,
) -> bool {
    matches!(
        kind,
        Some(super::source_navigation::ConnectionIntentKind::RememberedCredentials)
    ) && matches!(
        category,
        crate::source_lifecycle::FailureCategory::AuthenticationRejected
    )
}

/// Retire credentials the server rejected: the row signs in through the
/// dialog from now on, and the stale entry is deleted. The delete is queued
/// at once; the returned future only reports its outcome.
pub fn retire_rejected(
    ui: &ServerCredentialsUi,
    source: &SourceObject,
    source_id: SourceId,
) -> impl std::future::Future<Output = ()> + 'static {
    source.set_remembered_credentials_rejected(true);
    let deleted = ui.service.delete(source_id);
    async move {
        if deleted.await.is_err() {
            warn!("Could not delete rejected remembered server credentials");
        }
    }
}

/// How a click on an unconnected remote row signs in.
#[derive(Debug, Eq, PartialEq)]
pub enum SignInPlan {
    /// Look for remembered credentials first.
    LookUp(SourceId, ServerEndpoint),
    /// Show the sign-in dialog straight away.
    Dialog(RememberOffer),
}

/// A saved server may sign in with credentials remembered in the system
/// keyring. Discovered servers never do, and a server that rejected its
/// remembered credentials in this session uses the dialog until new ones are
/// remembered.
pub fn sign_in_plan(source: &SourceObject, ui: &ServerCredentialsUi) -> SignInPlan {
    match (remembered_endpoint(source, ui), source.source_id()) {
        (Some(endpoint), Some(source_id)) if !source.remembered_credentials_rejected() => {
            SignInPlan::LookUp(source_id, endpoint)
        }
        (Some(_), _) => SignInPlan::Dialog(RememberOffer::Available),
        (None, _) => SignInPlan::Dialog(RememberOffer::Hidden),
    }
}

/// Connect a saved server with remembered credentials, through the configured
/// URL only (never a discovery route).
pub fn connect_remembered(
    registry: &SourceRegistry,
    source_id: SourceId,
    server_name: String,
    server_url: String,
    secret: ServerSecret,
    on_generation: impl FnOnce(u64),
) -> Option<u64> {
    match secret.kind() {
        ServerKind::Subsonic => {
            registry.connect_standard(source_id, on_generation, move || async move {
                info!("Signing in to Subsonic with remembered credentials...");
                let ServerSecret::SubsonicPassword { username, password } = &secret else {
                    return Err(mismatched_secret());
                };
                crate::subsonic::SubsonicBackend::connect_with_route(
                    &server_url,
                    username,
                    password.expose(),
                    None,
                )
                .await
            })
        }
        ServerKind::Jellyfin => {
            registry.connect_jellyfin_api_key(source_id, on_generation, move || async move {
                info!("Signing in to Jellyfin with a remembered session...");
                let ServerSecret::JellyfinSession {
                    user_id,
                    access_token,
                } = &secret
                else {
                    return Err(mismatched_secret());
                };
                crate::jellyfin::JellyfinBackend::connect(
                    &server_name,
                    &server_url,
                    access_token.expose(),
                    user_id,
                )
                .await
            })
        }
        ServerKind::Plex => {
            registry.connect_standard(source_id, on_generation, move || async move {
                info!("Signing in to Plex with a remembered token...");
                let ServerSecret::PlexToken { token } = &secret else {
                    return Err(mismatched_secret());
                };
                crate::plex::PlexBackend::connect(&server_name, &server_url, token.expose()).await
            })
        }
        ServerKind::Daap => registry.connect_daap(source_id, on_generation, move || async move {
            info!("Connecting to DAAP with a remembered password...");
            let ServerSecret::DaapPassword { password } = &secret else {
                return Err(mismatched_secret());
            };
            crate::daap::DaapBackend::login_with_route(&server_url, Some(password.expose()), None)
                .await
        }),
    }
}

fn mismatched_secret() -> BackendError {
    BackendError::Internal(anyhow::anyhow!(
        "remembered secret does not match its backend"
    ))
}

/// The remember checkbox and its explanation, shared by both dialogs.
pub struct RememberWidgets {
    pub check: gtk::CheckButton,
    pub note: gtk::Label,
}

impl RememberWidgets {
    pub fn new(offer: RememberOffer) -> Self {
        let check = gtk::CheckButton::builder()
            .label(rust_i18n::t!("dialogs.remember_password").as_ref())
            .active(false)
            .build();
        let note = gtk::Label::builder()
            .label(rust_i18n::t!("dialogs.remember_password_unavailable").as_ref())
            .css_classes(["dim-label", "caption"])
            .halign(gtk::Align::Start)
            .wrap(true)
            .xalign(0.0)
            .build();
        let widgets = Self { check, note };
        widgets.apply(offer);
        widgets
    }

    /// Show `offer`. An unavailable keyring always leaves the box unticked.
    pub fn apply(&self, offer: RememberOffer) {
        self.check.set_visible(offer != RememberOffer::Hidden);
        self.check.set_sensitive(offer == RememberOffer::Available);
        if offer != RememberOffer::Available {
            self.check.set_active(false);
        }
        self.note.set_visible(offer == RememberOffer::Unavailable);
    }

    /// Whether the user asked to remember the password.
    pub fn remember(&self) -> bool {
        self.check.is_visible() && self.check.is_sensitive() && self.check.is_active()
    }

    /// Check the keyring when the box is ticked, and untick it with the reason
    /// if the keyring cannot be opened.
    pub fn probe_on_tick(&self, service: ServerCredentials) {
        let check = self.check.downgrade();
        let note = self.note.downgrade();
        self.check.connect_toggled(move |toggled| {
            if !toggled.is_active() {
                return;
            }
            let probed = service.probe();
            let check = check.clone();
            let note = note.clone();
            glib::MainContext::ref_thread_default().spawn_local(async move {
                let available = probed.await.is_ok();
                if let (Some(check), Some(note)) = (check.upgrade(), note.upgrade()) {
                    Self { check, note }.apply(if available {
                        RememberOffer::Available
                    } else {
                        RememberOffer::Unavailable
                    });
                }
            });
        });
    }
}

/// Run `remember` only when the server accepted the credentials, and return
/// the connection result unchanged.
pub fn remember_after<T>(result: BackendResult<T>, remember: impl FnOnce()) -> BackendResult<T> {
    if result.is_ok() {
        remember();
    }
    result
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gtk::glib;

    use super::{
        admits_save, discard, forget_message, rejects_remembered_credentials, remembered_endpoint,
        retire_rejected, sign_in_plan, ForgetReason, RememberOffer, ServerCredentialsUi,
        SignInPlan,
    };
    use crate::architecture::SourceId;
    use crate::server_credentials::memory::MemoryStore;
    use crate::server_credentials::{
        ServerCredentialError, ServerCredentialStore, ServerCredentials, ServerEndpoint,
    };
    use crate::source_lifecycle::FailureCategory;
    use crate::ui::objects::SourceObject;
    use crate::ui::source_navigation::ConnectionIntentKind;

    const PASSWORD: &str = "correct horse battery staple";
    const URL: &str = "https://music.example.test";

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime")
    }

    fn ui(runtime: &tokio::runtime::Runtime, supported: bool) -> ServerCredentialsUi {
        let store = Arc::new(MemoryStore::default()) as Arc<dyn ServerCredentialStore>;
        ServerCredentialsUi::new(ServerCredentials::with_store(
            runtime.handle(),
            store,
            supported,
        ))
        .0
    }

    #[test]
    fn only_saved_servers_on_a_platform_with_a_keyring_may_remember() {
        let runtime = runtime();
        let supported = ui(&runtime, true);
        let unsupported = ui(&runtime, false);
        let saved = SourceObject::manual("Saved", "subsonic", URL, SourceId::random());
        let discovered = SourceObject::discovered("Nearby", "daap", "http://nearby.local:3689");

        assert_eq!(
            remembered_endpoint(&saved, &supported),
            ServerEndpoint::new("subsonic", URL)
        );
        assert!(remembered_endpoint(&discovered, &supported).is_none());
        assert!(remembered_endpoint(&saved, &unsupported).is_none());
        assert_eq!(supported.add_server_offer(), RememberOffer::Available);
        assert_eq!(unsupported.add_server_offer(), RememberOffer::Hidden);

        let source_id = SourceId::random();
        assert!(supported
            .sink(false, source_id, "Saved", "subsonic", URL)
            .is_none());
        assert!(unsupported
            .sink(true, source_id, "Saved", "subsonic", URL)
            .is_none());
        assert!(supported
            .sink(
                true,
                source_id,
                "Saved",
                "subsonic",
                "ftp://music.example.test"
            )
            .is_none());
        assert!(supported
            .sink(true, source_id, "Saved", "subsonic", URL)
            .is_some());
    }

    #[test]
    fn a_save_is_admitted_only_for_the_same_saved_server_and_endpoint() {
        let endpoint = ServerEndpoint::new("subsonic", URL).expect("endpoint");
        let source_id = SourceId::random();
        let saved = SourceObject::manual("Saved", "subsonic", URL, source_id);
        let spelled_differently = SourceObject::manual(
            "Saved",
            "subsonic",
            "HTTPS://MUSIC.example.test:443/",
            source_id,
        );
        let moved =
            SourceObject::manual("Saved", "subsonic", "https://moved.example.test", source_id);
        let other_backend = SourceObject::manual("Saved", "jellyfin", URL, source_id);
        let discovered = SourceObject::discovered("Nearby", "subsonic", URL);

        assert!(admits_save(Some(&saved), &endpoint, true));
        assert!(admits_save(Some(&spelled_differently), &endpoint, true));
        assert!(
            !admits_save(Some(&saved), &endpoint, false),
            "removal released the saved claim; the row is still leaving"
        );
        assert!(!admits_save(Some(&moved), &endpoint, true));
        assert!(!admits_save(Some(&other_backend), &endpoint, true));
        assert!(!admits_save(Some(&discovered), &endpoint, true));
        assert!(
            !admits_save(None, &endpoint, true),
            "removed while connecting"
        );
    }

    #[test]
    fn rejected_credentials_are_deleted_and_the_dialog_signs_in_instead() {
        use crate::credentials::ProtectedString;
        use crate::server_credentials::{RememberedCredential, RememberedLookup, ServerSecret};

        let runtime = runtime();
        let store = Arc::new(MemoryStore::default());
        let (ui, _requests) = ServerCredentialsUi::new(ServerCredentials::with_store(
            runtime.handle(),
            Arc::clone(&store) as Arc<dyn ServerCredentialStore>,
            true,
        ));
        let source_id = SourceId::random();
        let saved = SourceObject::manual("Home", "plex", URL, source_id);
        let endpoint = ServerEndpoint::new("plex", URL).expect("endpoint");
        let credential = RememberedCredential::new(
            endpoint.clone(),
            ServerSecret::PlexToken {
                token: ProtectedString::new("plex-token"),
            },
        )
        .expect("credential");
        runtime
            .block_on(ui.service().save(source_id, credential.clone()))
            .expect("remembered");

        assert_eq!(
            sign_in_plan(&saved, &ui),
            SignInPlan::LookUp(source_id, endpoint.clone())
        );
        assert_eq!(
            runtime.block_on(ui.service().lookup(source_id, endpoint.clone())),
            RememberedLookup::Use(credential)
        );

        // The server answered 401 to the remembered token.
        assert!(rejects_remembered_credentials(
            Some(ConnectionIntentKind::RememberedCredentials),
            FailureCategory::AuthenticationRejected
        ));
        runtime.block_on(retire_rejected(&ui, &saved, source_id));
        assert_eq!(store.len(), 0, "the stale entry is gone");
        assert_eq!(
            sign_in_plan(&saved, &ui),
            SignInPlan::Dialog(RememberOffer::Available),
            "the dialog owns the retry and may remember again"
        );

        // A new password remembered from that dialog is used again.
        saved.set_remembered_credentials_rejected(false);
        assert_eq!(
            sign_in_plan(&saved, &ui),
            SignInPlan::LookUp(source_id, endpoint)
        );
    }

    #[test]
    fn discovered_servers_and_platforms_without_a_keyring_go_straight_to_the_dialog() {
        let runtime = runtime();
        let discovered = SourceObject::discovered("Nearby", "daap", "http://nearby.local:3689");
        let saved = SourceObject::manual("Home", "subsonic", URL, SourceId::random());
        assert_eq!(
            sign_in_plan(&discovered, &ui(&runtime, true)),
            SignInPlan::Dialog(RememberOffer::Hidden)
        );
        assert_eq!(
            sign_in_plan(&saved, &ui(&runtime, false)),
            SignInPlan::Dialog(RememberOffer::Hidden)
        );
    }

    #[test]
    fn a_forget_wins_over_a_sign_in_that_started_before_it() {
        let runtime = runtime();
        let ui = ui(&runtime, true);
        let source_id = SourceId::random();
        let other = SourceId::random();
        let before = ui
            .sink(true, source_id, "Home", "subsonic", URL)
            .expect("sink");
        let unrelated = ui
            .sink(true, other, "Other", "subsonic", URL)
            .expect("sink");
        assert!(!ui.forgotten_since(source_id, before.forgets));

        ui.note_forget(source_id);
        assert!(ui.forgotten_since(source_id, before.forgets));
        assert!(!ui.forgotten_since(other, unrelated.forgets));
        let after = ui
            .sink(true, source_id, "Home", "subsonic", URL)
            .expect("sink");
        assert!(!ui.forgotten_since(source_id, after.forgets));
    }

    #[test]
    fn signing_in_again_unticked_outranks_an_earlier_sign_in_still_running() {
        let runtime = runtime();
        let ui = ui(&runtime, true);
        let source_id = SourceId::random();
        let other = SourceId::random();
        let earlier = ui
            .sink(true, source_id, "Home", "subsonic", URL)
            .expect("sink");
        let unrelated = ui
            .sink(true, other, "Other", "subsonic", URL)
            .expect("sink");

        glib::MainContext::new()
            .with_thread_default(|| discard(&ui, source_id))
            .expect("a fresh main context always acquires");

        assert!(
            ui.forgotten_since(source_id, earlier.forgets),
            "a request from before the unticked sign-in is not saved"
        );
        assert!(!ui.forgotten_since(other, unrelated.forgets));
        let current = ui
            .sink(true, source_id, "Home", "subsonic", URL)
            .expect("sink");
        assert!(
            !ui.forgotten_since(source_id, current.forgets),
            "a ticked sign-in after the discard still saves"
        );
    }

    #[test]
    fn only_a_rejection_of_remembered_credentials_retires_them() {
        for kind in [
            None,
            Some(ConnectionIntentKind::Interactive),
            Some(ConnectionIntentKind::PasswordlessDaap),
            Some(ConnectionIntentKind::RememberedCredentials),
        ] {
            for category in [
                FailureCategory::AuthenticationRejected,
                FailureCategory::Connection,
                FailureCategory::Timeout,
                FailureCategory::UnavailableOrPermission,
            ] {
                assert_eq!(
                    rejects_remembered_credentials(kind, category),
                    kind == Some(ConnectionIntentKind::RememberedCredentials)
                        && category == FailureCategory::AuthenticationRejected,
                    "{kind:?} {category:?}"
                );
            }
        }
    }

    #[test]
    fn forgetting_reports_what_happened_and_removal_stays_quiet_on_success() {
        let name = "Home <b>music</b>";
        let forgotten = forget_message(Ok(true), ForgetReason::Requested, name).expect("toast");
        let none = forget_message(Ok(false), ForgetReason::Requested, name).expect("toast");
        let failed = forget_message(
            Err(ServerCredentialError::Unavailable),
            ForgetReason::Requested,
            name,
        )
        .expect("toast");
        assert_eq!(
            forget_message(Ok(true), ForgetReason::ServerRemoved, name),
            None
        );
        assert_eq!(
            forget_message(Ok(false), ForgetReason::ServerRemoved, name),
            None
        );
        assert_eq!(
            forget_message(
                Err(ServerCredentialError::Unavailable),
                ForgetReason::ServerRemoved,
                name
            ),
            Some(failed.clone())
        );
        for message in [&forgotten, &none, &failed] {
            assert!(message.contains(name), "{message}");
        }
        assert_ne!(forgotten, none);
        assert_ne!(forgotten, failed);
    }

    #[test]
    fn handing_a_secret_over_logs_no_secret() {
        let runtime = runtime();
        let (ui, requests) = ServerCredentialsUi::new(ServerCredentials::with_store(
            runtime.handle(),
            Arc::new(MemoryStore::default()) as Arc<dyn ServerCredentialStore>,
            true,
        ));
        let sink = ui
            .sink(true, SourceId::random(), "Home", "subsonic", URL)
            .expect("sink");
        sink.subsonic("listener", PASSWORD);
        let request = requests.try_recv().expect("handed over");
        let credential = request.credential.as_ref().expect("representable");
        assert_eq!(
            credential.endpoint(),
            &ServerEndpoint::new("subsonic", URL).expect("endpoint")
        );
        assert!(!format!("{credential:?}").contains(PASSWORD));

        drop(requests);
        let events = crate::test_log_capture::capture_events(|| {
            sink.subsonic("listener", PASSWORD);
            sink.daap(PASSWORD);
        });
        assert_eq!(events.len(), 2, "each dropped hand-over is reported");
        for event in events {
            for (_, value) in &event.fields {
                assert!(
                    !value.contains(PASSWORD) && !value.contains("listener"),
                    "{value}"
                );
            }
        }
    }
}
