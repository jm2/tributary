//! Opt-in storage of saved-server credentials in the native keyring (#529).
//!
//! `servers.json` never holds a secret. When the user ticks "Remember
//! password" for a saved server, the secret it needs is written to the
//! operating system's own protected store (see [`crate::credentials`]) under
//! an account named only by the server's stable `SourceId`. There is no
//! fallback of any kind: an unavailable, locked or denied store means the
//! user signs in through the dialog, exactly as before.
//!
//! Every record is bound to the exact server it was accepted by. It stores the
//! backend type and canonical base URL next to the secret, and a record whose
//! endpoint no longer matches the saved server is refused and deleted, so a
//! secret is never replayed to another host. Records carry a version byte.
//!
//! What is stored, per backend:
//! * Subsonic: the username and password. Token authentication sends
//!   `md5(password + salt)` with a fresh salt on every request, and the
//!   plaintext fallback some servers need sends the password itself, so no
//!   reusable token exists.
//! * Jellyfin: the user ID and the revocable access token that
//!   `AuthenticateByName` minted, never the password.
//! * Plex: the `X-Plex-Token`, never the plex.tv password.
//! * DAAP: the share password; DAAP has no token.
//!
//! Vault operations block, and a desktop vault may show an unlock prompt, so
//! they run one at a time, in request order, on Tokio's blocking pool.

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use tracing::warn;
use zeroize::{Zeroize, Zeroizing};

use crate::architecture::SourceId;
use crate::credentials::{
    delete_native_secret, probe_native_store, read_native_secret, write_native_secret,
    ProtectedString, NATIVE_STORE_SUPPORTED,
};

/// Keyring service for saved-server credentials. Distinct from Last.fm's, so
/// the two can never address each other's entries.
const SERVICE: &str = "io.github.jm2.tributary.server";
const ENCODING_VERSION: u8 = 1;
const MAX_ENCODED_BYTES: usize = 16 * 1024;
const MAX_ENDPOINT_BYTES: usize = 2048;
const MAX_NAME_BYTES: usize = 512;
const MAX_PASSWORD_BYTES: usize = 4096;
const MAX_TOKEN_BYTES: usize = 1024;

/// The saved-server backends whose credentials can be remembered.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ServerKind {
    Subsonic,
    Jellyfin,
    Plex,
    Daap,
}

impl ServerKind {
    /// The kind for a `servers.json` backend type.
    pub fn from_backend(backend_type: &str) -> Option<Self> {
        match backend_type {
            "subsonic" => Some(Self::Subsonic),
            "jellyfin" => Some(Self::Jellyfin),
            "plex" => Some(Self::Plex),
            "daap" => Some(Self::Daap),
            _ => None,
        }
    }

    /// The `servers.json` backend type.
    pub const fn backend(self) -> &'static str {
        match self {
            Self::Subsonic => "subsonic",
            Self::Jellyfin => "jellyfin",
            Self::Plex => "plex",
            Self::Daap => "daap",
        }
    }

    const fn tag(self) -> u8 {
        match self {
            Self::Subsonic => 1,
            Self::Jellyfin => 2,
            Self::Plex => 3,
            Self::Daap => 4,
        }
    }

    const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(Self::Subsonic),
            2 => Some(Self::Jellyfin),
            3 => Some(Self::Plex),
            4 => Some(Self::Daap),
            _ => None,
        }
    }
}

/// The exact server a remembered secret belongs to: its backend type and its
/// canonical base URL, the same pair that identifies a saved server.
#[derive(Clone, Eq, PartialEq)]
pub struct ServerEndpoint {
    kind: ServerKind,
    canonical_url: String,
}

impl ServerEndpoint {
    /// The endpoint of a saved server, or `None` for an unsupported backend or
    /// a URL the saved-server policy rejects.
    pub fn new(backend_type: &str, server_url: &str) -> Option<Self> {
        let kind = ServerKind::from_backend(backend_type)?;
        let parsed = crate::http_security::parse_base_url(server_url).ok()?;
        let canonical_url =
            crate::architecture::identity::canonical_remote_base_url(&parsed).ok()?;
        (canonical_url.len() <= MAX_ENDPOINT_BYTES).then_some(Self {
            kind,
            canonical_url,
        })
    }

    /// The endpoint a stored record names, accepted only in a spelling
    /// [`Self::new`] can write: a saved-server base URL in its own normalized
    /// serialization. It is checked, not canonicalized again, because the
    /// canonical form is not stable under a second pass: `/base//` is stored
    /// as `/base/`, which would canonicalize to `/base`.
    fn stored(kind: ServerKind, stored: &str) -> Option<Self> {
        let parsed = crate::http_security::parse_base_url(stored).ok()?;
        crate::architecture::identity::canonical_remote_base_url(&parsed).ok()?;
        (parsed.as_str() == stored && stored.len() <= MAX_ENDPOINT_BYTES).then(|| Self {
            kind,
            canonical_url: stored.to_owned(),
        })
    }

    /// The canonical base URL. It never carries user-info, a query or a
    /// fragment.
    pub fn url(&self) -> &str {
        &self.canonical_url
    }
}

impl fmt::Debug for ServerEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ServerEndpoint({:?}, [REDACTED])", self.kind)
    }
}

/// The secret a saved server needs to sign in without the dialog.
#[derive(Clone, Eq, PartialEq)]
pub enum ServerSecret {
    SubsonicPassword {
        username: String,
        password: ProtectedString,
    },
    JellyfinSession {
        user_id: String,
        access_token: ProtectedString,
    },
    PlexToken {
        token: ProtectedString,
    },
    DaapPassword {
        password: ProtectedString,
    },
}

impl ServerSecret {
    pub const fn kind(&self) -> ServerKind {
        match self {
            Self::SubsonicPassword { .. } => ServerKind::Subsonic,
            Self::JellyfinSession { .. } => ServerKind::Jellyfin,
            Self::PlexToken { .. } => ServerKind::Plex,
            Self::DaapPassword { .. } => ServerKind::Daap,
        }
    }

    fn validate(&self) -> Result<(), ServerCredentialError> {
        match self {
            Self::SubsonicPassword { username, password } => {
                validate_username(username)?;
                validate_password(password.expose())
            }
            Self::JellyfinSession {
                user_id,
                access_token,
            } => {
                validate_token(user_id, MAX_NAME_BYTES)?;
                validate_token(access_token.expose(), MAX_TOKEN_BYTES)
            }
            Self::PlexToken { token } => validate_token(token.expose(), MAX_TOKEN_BYTES),
            Self::DaapPassword { password } => validate_password(password.expose()),
        }
    }
}

impl fmt::Debug for ServerSecret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ServerSecret({:?}, [REDACTED])", self.kind())
    }
}

impl Drop for ServerSecret {
    fn drop(&mut self) {
        match self {
            Self::SubsonicPassword { username, .. } => username.zeroize(),
            Self::JellyfinSession { user_id, .. } => user_id.zeroize(),
            Self::PlexToken { .. } | Self::DaapPassword { .. } => {}
        }
    }
}

/// One remembered secret together with the endpoint it is bound to.
#[derive(Clone, Eq, PartialEq)]
pub struct RememberedCredential {
    endpoint: ServerEndpoint,
    secret: ServerSecret,
}

impl RememberedCredential {
    /// Bind `secret` to `endpoint`. The backend types must agree and every
    /// field must be representable in the versioned encoding.
    pub fn new(
        endpoint: ServerEndpoint,
        secret: ServerSecret,
    ) -> Result<Self, ServerCredentialError> {
        if endpoint.kind != secret.kind() {
            return Err(ServerCredentialError::InvalidData);
        }
        secret.validate()?;
        Ok(Self { endpoint, secret })
    }

    pub const fn endpoint(&self) -> &ServerEndpoint {
        &self.endpoint
    }

    /// The secret, only if this record belongs to `expected`. A record whose
    /// server has a different backend or base URL is never used.
    pub fn secret_for(&self, expected: &ServerEndpoint) -> Option<&ServerSecret> {
        (self.endpoint == *expected).then_some(&self.secret)
    }

    fn secret(&self) -> &ServerSecret {
        &self.secret
    }
}

impl fmt::Debug for RememberedCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RememberedCredential([REDACTED])")
    }
}

/// Fixed, secret-free failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ServerCredentialError {
    #[error("the system keyring is unavailable")]
    Unavailable,
    #[error("the system keyring holds unusable server credentials")]
    InvalidData,
}

/// Storage boundary for remembered server credentials.
///
/// Implementations must provide protected storage or fail. They must never
/// substitute a file, the database or an environment variable.
pub trait ServerCredentialStore: Send + Sync {
    /// Whether the store can be opened right now.
    fn probe(&self) -> Result<(), ServerCredentialError>;
    fn load(
        &self,
        source_id: SourceId,
    ) -> Result<Option<RememberedCredential>, ServerCredentialError>;
    fn save(
        &self,
        source_id: SourceId,
        credential: &RememberedCredential,
    ) -> Result<(), ServerCredentialError>;
    /// Delete the entry; an absent entry is not an error.
    fn delete(&self, source_id: SourceId) -> Result<(), ServerCredentialError>;
}

/// The keyring account for one saved server: its `SourceId` and nothing else.
///
/// Secret Service attributes are readable by any application on the session
/// bus, so the account must not name the host, the user or the secret. A
/// saved server's ID is unique among saved servers and a random or
/// endpoint-derived UUID, so two servers can never share an account.
fn account(source_id: SourceId) -> String {
    source_id.to_string()
}

/// The operating system's protected store.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsServerCredentialStore;

impl ServerCredentialStore for OsServerCredentialStore {
    fn probe(&self) -> Result<(), ServerCredentialError> {
        probe_native_store().map_err(|_| ServerCredentialError::Unavailable)
    }

    fn load(
        &self,
        source_id: SourceId,
    ) -> Result<Option<RememberedCredential>, ServerCredentialError> {
        read_native_secret(SERVICE, &account(source_id))
            .map_err(|_| ServerCredentialError::Unavailable)?
            .map(|bytes| decode_for(source_id, &bytes))
            .transpose()
    }

    fn save(
        &self,
        source_id: SourceId,
        credential: &RememberedCredential,
    ) -> Result<(), ServerCredentialError> {
        let encoded = encode_for(source_id, credential)?;
        write_native_secret(SERVICE, &account(source_id), &encoded)
            .map_err(|_| ServerCredentialError::Unavailable)
    }

    fn delete(&self, source_id: SourceId) -> Result<(), ServerCredentialError> {
        delete_native_secret(SERVICE, &account(source_id))
            .map_err(|_| ServerCredentialError::Unavailable)
    }
}

/// Refuse to store a record under an account whose identity could not belong
/// to its endpoint (a reserved built-in ID, or an endpoint-derived ID of a
/// different server).
fn encode_for(
    source_id: SourceId,
    credential: &RememberedCredential,
) -> Result<Zeroizing<Vec<u8>>, ServerCredentialError> {
    ensure_identity(source_id, &credential.endpoint)?;
    encode(credential)
}

fn decode_for(
    source_id: SourceId,
    encoded: &[u8],
) -> Result<RememberedCredential, ServerCredentialError> {
    let credential = decode(encoded)?;
    ensure_identity(source_id, &credential.endpoint)?;
    Ok(credential)
}

/// The endpoint's URL is already canonical, so it is checked in that spelling:
/// canonicalizing it again would turn the `/base/` of a server saved as
/// `/base//` into `/base`, the owner of a different source ID.
fn ensure_identity(
    source_id: SourceId,
    endpoint: &ServerEndpoint,
) -> Result<(), ServerCredentialError> {
    if source_id.is_valid_persisted_remote_for_canonical(endpoint.kind.backend(), endpoint.url()) {
        Ok(())
    } else {
        Err(ServerCredentialError::InvalidData)
    }
}

/// Version 1:
///
/// ```text
/// u8 version = 1 | u8 backend | u16 endpoint length | endpoint
///   Subsonic: u16 username length | username | password
///   Jellyfin: u16 user ID length  | user ID  | access token
///   Plex:     token
///   DAAP:     password
/// ```
///
/// Lengths are big-endian. The final field runs to the end of the record.
fn encode(credential: &RememberedCredential) -> Result<Zeroizing<Vec<u8>>, ServerCredentialError> {
    credential.secret.validate()?;
    let endpoint = credential.endpoint.canonical_url.as_bytes();
    let (name, secret): (Option<&[u8]>, &[u8]) = match &credential.secret {
        ServerSecret::SubsonicPassword { username, password } => {
            (Some(username.as_bytes()), password.expose().as_bytes())
        }
        ServerSecret::JellyfinSession {
            user_id,
            access_token,
        } => (Some(user_id.as_bytes()), access_token.expose().as_bytes()),
        ServerSecret::PlexToken { token } => (None, token.expose().as_bytes()),
        ServerSecret::DaapPassword { password } => (None, password.expose().as_bytes()),
    };
    let endpoint_length =
        u16::try_from(endpoint.len()).map_err(|_| ServerCredentialError::InvalidData)?;
    let name_length = name
        .map(|name| u16::try_from(name.len()).map_err(|_| ServerCredentialError::InvalidData))
        .transpose()?;
    let total = 4 + endpoint.len() + name.map_or(0, |name| 2 + name.len()) + secret.len();
    if total > MAX_ENCODED_BYTES {
        return Err(ServerCredentialError::InvalidData);
    }
    // The buffer holds the plaintext secret from its first allocation, so it
    // is wiped on every return path.
    let mut encoded = Zeroizing::new(Vec::new());
    encoded
        .try_reserve_exact(total)
        .map_err(|_| ServerCredentialError::InvalidData)?;
    encoded.push(ENCODING_VERSION);
    encoded.push(credential.endpoint.kind.tag());
    encoded.extend_from_slice(&endpoint_length.to_be_bytes());
    encoded.extend_from_slice(endpoint);
    if let (Some(name), Some(name_length)) = (name, name_length) {
        encoded.extend_from_slice(&name_length.to_be_bytes());
        encoded.extend_from_slice(name);
    }
    encoded.extend_from_slice(secret);
    Ok(encoded)
}

fn decode(encoded: &[u8]) -> Result<RememberedCredential, ServerCredentialError> {
    if encoded.len() > MAX_ENCODED_BYTES {
        return Err(ServerCredentialError::InvalidData);
    }
    let mut reader = Reader(encoded);
    if reader.byte()? != ENCODING_VERSION {
        return Err(ServerCredentialError::InvalidData);
    }
    let kind = ServerKind::from_tag(reader.byte()?).ok_or(ServerCredentialError::InvalidData)?;
    let endpoint = utf8(reader.field()?)?;
    let endpoint =
        ServerEndpoint::stored(kind, endpoint).ok_or(ServerCredentialError::InvalidData)?;
    let secret = match kind {
        ServerKind::Subsonic => {
            let username = utf8(reader.field()?)?.to_owned();
            let password = ProtectedString::new(utf8(reader.rest())?);
            ServerSecret::SubsonicPassword { username, password }
        }
        ServerKind::Jellyfin => {
            let user_id = utf8(reader.field()?)?.to_owned();
            let access_token = ProtectedString::new(utf8(reader.rest())?);
            ServerSecret::JellyfinSession {
                user_id,
                access_token,
            }
        }
        ServerKind::Plex => ServerSecret::PlexToken {
            token: ProtectedString::new(utf8(reader.rest())?),
        },
        ServerKind::Daap => ServerSecret::DaapPassword {
            password: ProtectedString::new(utf8(reader.rest())?),
        },
    };
    RememberedCredential::new(endpoint, secret)
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn byte(&mut self) -> Result<u8, ServerCredentialError> {
        let (&byte, rest) = self
            .0
            .split_first()
            .ok_or(ServerCredentialError::InvalidData)?;
        self.0 = rest;
        Ok(byte)
    }

    fn field(&mut self) -> Result<&'a [u8], ServerCredentialError> {
        if self.0.len() < 2 {
            return Err(ServerCredentialError::InvalidData);
        }
        let (length, rest) = self.0.split_at(2);
        let length = usize::from(u16::from_be_bytes([length[0], length[1]]));
        if length > rest.len() {
            return Err(ServerCredentialError::InvalidData);
        }
        let (field, rest) = rest.split_at(length);
        self.0 = rest;
        Ok(field)
    }

    fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.0)
    }
}

fn utf8(bytes: &[u8]) -> Result<&str, ServerCredentialError> {
    std::str::from_utf8(bytes).map_err(|_| ServerCredentialError::InvalidData)
}

fn validate_username(value: &str) -> Result<(), ServerCredentialError> {
    if value.is_empty()
        || value.len() > MAX_NAME_BYTES
        || value.trim().is_empty()
        || value.chars().any(char::is_control)
    {
        Err(ServerCredentialError::InvalidData)
    } else {
        Ok(())
    }
}

fn validate_password(value: &str) -> Result<(), ServerCredentialError> {
    if value.is_empty() || value.len() > MAX_PASSWORD_BYTES || value.contains('\0') {
        Err(ServerCredentialError::InvalidData)
    } else {
        Ok(())
    }
}

/// Tokens and IDs travel in HTTP headers, so only a conservative visible-ASCII
/// alphabet is accepted.
fn validate_token(value: &str, maximum: usize) -> Result<(), ServerCredentialError> {
    if !value.is_empty()
        && value.len() <= maximum
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~+/=".contains(&byte))
    {
        Ok(())
    } else {
        Err(ServerCredentialError::InvalidData)
    }
}

/// What a keyring lookup means for connecting a saved server.
#[derive(Debug, Eq, PartialEq)]
pub enum RememberedLookup {
    /// Sign in silently with these credentials.
    Use(RememberedCredential),
    /// Show the sign-in dialog. `can_remember` is false when the keyring did
    /// not answer, so the dialog cannot offer to remember the password.
    Ask { can_remember: bool },
}

/// Classify one load for `expected`, and say whether the stored entry must be
/// deleted because it is unreadable or belongs to a different endpoint.
fn classify(
    loaded: Result<Option<RememberedCredential>, ServerCredentialError>,
    expected: &ServerEndpoint,
) -> (RememberedLookup, bool) {
    match loaded {
        Ok(Some(credential)) if credential.secret_for(expected).is_some() => {
            (RememberedLookup::Use(credential), false)
        }
        Ok(Some(_)) | Err(ServerCredentialError::InvalidData) => {
            (RememberedLookup::Ask { can_remember: true }, true)
        }
        Ok(None) => (RememberedLookup::Ask { can_remember: true }, false),
        Err(ServerCredentialError::Unavailable) => (
            RememberedLookup::Ask {
                can_remember: false,
            },
            false,
        ),
    }
}

type Job = Box<dyn FnOnce(&dyn ServerCredentialStore) + Send>;

/// Serialized access to the remembered-credential store.
///
/// Each operation is one job, run to completion before the next starts, in
/// the order the jobs were requested. A lookup that must discard a stale
/// entry, and a forget that revokes a Jellyfin session before deleting it,
/// are each a single job, so no other request can interleave with them.
#[derive(Clone)]
pub struct ServerCredentials {
    runtime: tokio::runtime::Handle,
    jobs: async_channel::Sender<Job>,
    supported: bool,
}

impl fmt::Debug for ServerCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ServerCredentials")
            .field("supported", &self.supported)
            .finish_non_exhaustive()
    }
}

impl ServerCredentials {
    /// The operating system's store. On a platform without one, nothing is
    /// ever offered or touched.
    pub fn native(runtime: &tokio::runtime::Handle) -> Self {
        Self::with_store(
            runtime,
            Arc::new(OsServerCredentialStore),
            NATIVE_STORE_SUPPORTED,
        )
    }

    pub fn with_store(
        runtime: &tokio::runtime::Handle,
        store: Arc<dyn ServerCredentialStore>,
        supported: bool,
    ) -> Self {
        let (jobs, queue) = async_channel::unbounded::<Job>();
        runtime.spawn(async move {
            while let Ok(job) = queue.recv().await {
                let store = Arc::clone(&store);
                // A panicking store drops the job's reply, which every caller
                // reads as an unavailable store.
                let _ = tokio::task::spawn_blocking(move || job(store.as_ref())).await;
            }
        });
        Self {
            runtime: runtime.clone(),
            jobs,
            supported,
        }
    }

    /// Whether this build can remember credentials at all.
    pub const fn supported(&self) -> bool {
        self.supported
    }

    /// Queue `operation` now, so jobs run in the order they were requested
    /// even when their futures are awaited later or never.
    fn enqueue<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&dyn ServerCredentialStore) -> T + Send + 'static,
    ) -> impl Future<Output = Option<T>> + 'static {
        let answer = self.supported.then(|| {
            let (reply, answer) = tokio::sync::oneshot::channel();
            let job: Job = Box::new(move |store| {
                let _ = reply.send(operation(store));
            });
            self.jobs.try_send(job).ok().map(|()| answer)
        });
        async move {
            match answer.flatten() {
                Some(answer) => answer.await.ok(),
                None => None,
            }
        }
    }

    /// Whether the store can be opened right now.
    pub fn probe(&self) -> impl Future<Output = Result<(), ServerCredentialError>> + 'static {
        let answer = self.enqueue(|store| store.probe());
        async move {
            answer
                .await
                .unwrap_or(Err(ServerCredentialError::Unavailable))
        }
    }

    /// Store `credential` for `source_id`, replacing any earlier entry.
    pub fn save(
        &self,
        source_id: SourceId,
        credential: RememberedCredential,
    ) -> impl Future<Output = Result<(), ServerCredentialError>> + 'static {
        let answer = self.enqueue(move |store| store.save(source_id, &credential));
        async move {
            answer
                .await
                .unwrap_or(Err(ServerCredentialError::Unavailable))
        }
    }

    /// Delete the entry of `source_id`, without signing anything out.
    pub fn delete(
        &self,
        source_id: SourceId,
    ) -> impl Future<Output = Result<(), ServerCredentialError>> + 'static {
        let answer = self.enqueue(move |store| store.delete(source_id));
        async move {
            answer
                .await
                .unwrap_or(Err(ServerCredentialError::Unavailable))
        }
    }

    #[cfg(test)]
    pub fn load(
        &self,
        source_id: SourceId,
    ) -> impl Future<Output = Result<Option<RememberedCredential>, ServerCredentialError>> + 'static
    {
        let answer = self.enqueue(move |store| store.load(source_id));
        async move {
            answer
                .await
                .unwrap_or(Err(ServerCredentialError::Unavailable))
        }
    }

    /// Find credentials for a saved server about to connect. An unreadable
    /// entry, or one bound to another endpoint, is deleted in the same job.
    pub fn lookup(
        &self,
        source_id: SourceId,
        expected: ServerEndpoint,
    ) -> impl Future<Output = RememberedLookup> + 'static {
        let answer = self.enqueue(move |store| {
            let (lookup, discard) = classify(store.load(source_id), &expected);
            if discard && store.delete(source_id).is_err() {
                warn!("Could not delete stale remembered server credentials");
            }
            lookup
        });
        async move {
            answer.await.unwrap_or(RememberedLookup::Ask {
                can_remember: false,
            })
        }
    }

    /// Delete the remembered credentials of one saved server, and say whether
    /// there were any.
    ///
    /// A remembered Jellyfin session is signed out on the server first, best
    /// effort and bounded by the client's own deadlines; the local entry is
    /// deleted whether or not the server could be reached.
    pub fn forget(
        &self,
        source_id: SourceId,
    ) -> impl Future<Output = Result<bool, ServerCredentialError>> + 'static {
        let runtime = self.runtime.clone();
        let answer = self.enqueue(move |store| {
            let existed = match store.load(source_id) {
                Ok(Some(credential)) => {
                    revoke_remembered_session(&runtime, &credential);
                    true
                }
                Ok(None) => false,
                Err(ServerCredentialError::InvalidData) => true,
                Err(ServerCredentialError::Unavailable) => {
                    return Err(ServerCredentialError::Unavailable);
                }
            };
            store.delete(source_id).map(|()| existed)
        });
        async move {
            answer
                .await
                .unwrap_or(Err(ServerCredentialError::Unavailable))
        }
    }
}

/// Sign a remembered Jellyfin session out at the server it was minted by.
/// Runs on a blocking worker thread, which may drive the async client.
fn revoke_remembered_session(runtime: &tokio::runtime::Handle, credential: &RememberedCredential) {
    let ServerSecret::JellyfinSession {
        user_id,
        access_token,
    } = credential.secret()
    else {
        return;
    };
    let revoked = runtime.block_on(
        crate::jellyfin::client::JellyfinClient::logout_remembered_session(
            credential.endpoint().url(),
            access_token.expose(),
            user_id,
        ),
    );
    if revoked.is_err() {
        warn!("Could not sign out the remembered Jellyfin session");
    }
}

/// An in-memory store for tests. It keeps the versioned encoding, exactly as
/// the native store would receive it.
#[cfg(test)]
pub mod memory {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    use zeroize::Zeroizing;

    use super::{
        decode_for, encode_for, RememberedCredential, ServerCredentialError, ServerCredentialStore,
    };
    use crate::architecture::SourceId;

    #[derive(Default)]
    pub struct MemoryStore {
        entries: Mutex<HashMap<SourceId, Zeroizing<Vec<u8>>>>,
        unavailable: AtomicBool,
    }

    impl MemoryStore {
        /// Make every operation fail as a missing, locked or denied keyring.
        pub fn set_unavailable(&self, unavailable: bool) {
            self.unavailable.store(unavailable, Ordering::SeqCst);
        }

        /// The raw stored record, as the keyring would hold it.
        pub fn raw(&self, source_id: SourceId) -> Option<Vec<u8>> {
            self.entries
                .lock()
                .expect("memory store")
                .get(&source_id)
                .map(|bytes| bytes.to_vec())
        }

        pub fn insert_raw(&self, source_id: SourceId, bytes: Vec<u8>) {
            self.entries
                .lock()
                .expect("memory store")
                .insert(source_id, Zeroizing::new(bytes));
        }

        pub fn len(&self) -> usize {
            self.entries.lock().expect("memory store").len()
        }

        fn available(&self) -> Result<(), ServerCredentialError> {
            if self.unavailable.load(Ordering::SeqCst) {
                Err(ServerCredentialError::Unavailable)
            } else {
                Ok(())
            }
        }
    }

    impl ServerCredentialStore for MemoryStore {
        fn probe(&self) -> Result<(), ServerCredentialError> {
            self.available()
        }

        fn load(
            &self,
            source_id: SourceId,
        ) -> Result<Option<RememberedCredential>, ServerCredentialError> {
            self.available()?;
            self.entries
                .lock()
                .map_err(|_| ServerCredentialError::Unavailable)?
                .get(&source_id)
                .map(|bytes| decode_for(source_id, bytes))
                .transpose()
        }

        fn save(
            &self,
            source_id: SourceId,
            credential: &RememberedCredential,
        ) -> Result<(), ServerCredentialError> {
            self.available()?;
            let encoded = encode_for(source_id, credential)?;
            self.entries
                .lock()
                .map_err(|_| ServerCredentialError::Unavailable)?
                .insert(source_id, encoded);
            Ok(())
        }

        fn delete(&self, source_id: SourceId) -> Result<(), ServerCredentialError> {
            self.available()?;
            self.entries
                .lock()
                .map_err(|_| ServerCredentialError::Unavailable)?
                .remove(&source_id);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::http::{Method, StatusCode};

    use super::memory::MemoryStore;
    use super::{
        account, classify, decode, decode_for, encode, encode_for, RememberedCredential,
        RememberedLookup, ServerCredentialError, ServerCredentialStore, ServerCredentials,
        ServerEndpoint, ServerKind, ServerSecret, ENCODING_VERSION, MAX_ENCODED_BYTES, SERVICE,
    };
    use crate::architecture::SourceId;
    use crate::credentials::ProtectedString;
    use crate::http_test_service::{MockHttpService, MockResponse, MockRoute};

    const PASSWORD: &str = "correct horse battery staple";
    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn endpoint(backend: &str) -> ServerEndpoint {
        ServerEndpoint::new(backend, "HTTPS://Music.Example.Test:443/base/").expect("endpoint")
    }

    fn secret(kind: ServerKind) -> ServerSecret {
        match kind {
            ServerKind::Subsonic => ServerSecret::SubsonicPassword {
                username: "listener".to_owned(),
                password: ProtectedString::new(PASSWORD),
            },
            ServerKind::Jellyfin => ServerSecret::JellyfinSession {
                user_id: "4f1c0a5e".to_owned(),
                access_token: ProtectedString::new(TOKEN),
            },
            ServerKind::Plex => ServerSecret::PlexToken {
                token: ProtectedString::new("plex-token_1"),
            },
            ServerKind::Daap => ServerSecret::DaapPassword {
                password: ProtectedString::new(PASSWORD),
            },
        }
    }

    fn credential(kind: ServerKind) -> RememberedCredential {
        RememberedCredential::new(endpoint(kind.backend()), secret(kind)).expect("credential")
    }

    fn service(store: &Arc<MemoryStore>) -> ServerCredentials {
        ServerCredentials::with_store(
            &tokio::runtime::Handle::current(),
            Arc::clone(store) as Arc<dyn ServerCredentialStore>,
            true,
        )
    }

    const KINDS: [ServerKind; 4] = [
        ServerKind::Subsonic,
        ServerKind::Jellyfin,
        ServerKind::Plex,
        ServerKind::Daap,
    ];

    #[test]
    fn versioned_encoding_round_trips_every_backend() {
        for kind in KINDS {
            let original = credential(kind);
            let encoded = encode(&original).expect("encodes");
            assert_eq!(encoded[0], ENCODING_VERSION, "{kind:?}");
            assert_eq!(encoded[1], kind.tag(), "{kind:?}");
            let decoded = decode(&encoded).expect("decodes");
            assert_eq!(decoded, original, "{kind:?}");
            assert_eq!(decoded.endpoint().url(), "https://music.example.test/base");
        }
    }

    #[test]
    fn every_endpoint_the_encoder_writes_decodes() {
        for (url, stored) in [
            (
                "https://music.example.test/base//",
                "https://music.example.test/base/",
            ),
            (
                "https://music.example.test/base///",
                "https://music.example.test/base//",
            ),
            ("https://music.example.test/", "https://music.example.test/"),
            ("http://192.0.2.7:4533", "http://192.0.2.7:4533/"),
        ] {
            let endpoint = ServerEndpoint::new("subsonic", url).expect("endpoint");
            assert_eq!(endpoint.url(), stored, "{url}");
            let original =
                RememberedCredential::new(endpoint.clone(), secret(ServerKind::Subsonic))
                    .expect("credential");
            let decoded = decode(&encode(&original).expect("encodes")).expect("decodes");
            assert_eq!(decoded, original, "{url}");
            assert_eq!(
                decoded.endpoint(),
                &ServerEndpoint::new("subsonic", url).expect("endpoint"),
                "a lookup for the same server matches the record: {url}"
            );
        }
    }

    #[test]
    fn encoded_record_guarantees_drop_zeroization() {
        fn require_drop_zeroization<T: zeroize::ZeroizeOnDrop>(_: &T) {}

        let encoded = encode(&credential(ServerKind::Subsonic)).expect("encodes");
        require_drop_zeroization(&encoded);
        assert!(encoded.ends_with(PASSWORD.as_bytes()));
    }

    #[test]
    fn malformed_records_fail_closed() {
        let valid = encode(&credential(ServerKind::Subsonic))
            .expect("encodes")
            .to_vec();
        let mut wrong_version = valid.clone();
        wrong_version[0] = ENCODING_VERSION + 1;
        let mut wrong_backend = valid.clone();
        wrong_backend[1] = 9;
        let mut overlong_field = valid.clone();
        overlong_field[2..4].copy_from_slice(&u16::MAX.to_be_bytes());
        let mut oversized = valid.clone();
        oversized.resize(MAX_ENCODED_BYTES + 1, b'a');

        // `Url` writes scheme and host in lower case, so the encoder never
        // stores this spelling.
        let non_canonical = {
            let url = b"HTTPS://Music.Example.test/base";
            let mut record = vec![ENCODING_VERSION, ServerKind::Daap.tag()];
            record.extend_from_slice(&u16::try_from(url.len()).unwrap().to_be_bytes());
            record.extend_from_slice(url);
            record.extend_from_slice(PASSWORD.as_bytes());
            record
        };
        let query_endpoint = {
            let url = b"https://music.example.test/base?token=x";
            let mut record = vec![ENCODING_VERSION, ServerKind::Plex.tag()];
            record.extend_from_slice(&u16::try_from(url.len()).unwrap().to_be_bytes());
            record.extend_from_slice(url);
            record.extend_from_slice(b"plex-token");
            record
        };

        for fixture in [
            Vec::new(),
            vec![ENCODING_VERSION],
            vec![ENCODING_VERSION, ServerKind::Plex.tag(), 0],
            wrong_version,
            wrong_backend,
            overlong_field,
            oversized,
            non_canonical,
            query_endpoint,
            valid[..valid.len() - PASSWORD.len()].to_vec(),
        ] {
            assert_eq!(decode(&fixture), Err(ServerCredentialError::InvalidData));
        }
    }

    #[test]
    fn unrepresentable_or_mismatched_secrets_are_refused() {
        let subsonic = endpoint("subsonic");
        let refused = [
            (endpoint("plex"), secret(ServerKind::Subsonic)),
            (
                subsonic.clone(),
                ServerSecret::SubsonicPassword {
                    username: "line\nbreak".to_owned(),
                    password: ProtectedString::new(PASSWORD),
                },
            ),
            (
                subsonic.clone(),
                ServerSecret::SubsonicPassword {
                    username: " \t ".to_owned(),
                    password: ProtectedString::new(PASSWORD),
                },
            ),
            (
                subsonic,
                ServerSecret::SubsonicPassword {
                    username: "listener".to_owned(),
                    password: ProtectedString::new(""),
                },
            ),
            (
                endpoint("daap"),
                ServerSecret::DaapPassword {
                    password: ProtectedString::new("nul\0byte"),
                },
            ),
            (
                endpoint("jellyfin"),
                ServerSecret::JellyfinSession {
                    user_id: "user".to_owned(),
                    access_token: ProtectedString::new("token\r\nX-Injected: yes"),
                },
            ),
            (
                endpoint("plex"),
                ServerSecret::PlexToken {
                    token: ProtectedString::new("x".repeat(super::MAX_TOKEN_BYTES + 1)),
                },
            ),
        ];
        for (endpoint, secret) in refused {
            assert_eq!(
                RememberedCredential::new(endpoint, secret),
                Err(ServerCredentialError::InvalidData)
            );
        }
        assert!(ServerEndpoint::new("radio-browser", "https://music.example.test").is_none());
        assert!(ServerEndpoint::new("subsonic", "https://user:pw@music.example.test").is_none());
    }

    #[test]
    fn debug_errors_and_lookups_never_render_secrets() {
        for kind in KINDS {
            let credential = credential(kind);
            let rendered = format!(
                "{credential:?} {:?} {:?} {:?}",
                secret(kind),
                credential.endpoint(),
                RememberedLookup::Use(credential.clone())
            );
            for private in [
                PASSWORD,
                TOKEN,
                "listener",
                "4f1c0a5e",
                "plex-token_1",
                "music",
            ] {
                assert!(!rendered.contains(private), "{kind:?}: {rendered}");
            }
            assert!(rendered.contains("REDACTED"));
        }
        for error in [
            ServerCredentialError::Unavailable,
            ServerCredentialError::InvalidData,
        ] {
            let rendered = format!("{error:?} {error}");
            assert!(!rendered.contains(PASSWORD) && !rendered.contains("music"));
        }
    }

    /// A saved server whose URL ends in `//` owns the source ID of that
    /// spelling, so its remembered credential saves and loads through the
    /// identity check; the `/base` server, a different source, can't claim it.
    #[test]
    fn a_server_saved_with_a_doubled_trailing_slash_can_remember_its_password() {
        let url = "https://music.example.test/base//";
        let own = SourceId::remote("subsonic", &url::Url::parse(url).expect("URL"))
            .expect("endpoint owner");
        let endpoint = ServerEndpoint::new("subsonic", url).expect("endpoint");
        let credential =
            RememberedCredential::new(endpoint, secret(ServerKind::Subsonic)).expect("credential");

        let encoded = encode_for(own, &credential).expect("its owner saves it");
        assert_eq!(decode_for(own, &encoded), Ok(credential.clone()));

        let single = SourceId::remote(
            "subsonic",
            &url::Url::parse("https://music.example.test/base").expect("URL"),
        )
        .expect("other owner");
        assert_ne!(single, own);
        assert_eq!(
            encode_for(single, &credential).map(|_| ()),
            Err(ServerCredentialError::InvalidData)
        );
        assert_eq!(
            decode_for(single, &encoded),
            Err(ServerCredentialError::InvalidData)
        );
    }

    #[test]
    fn records_are_bound_to_a_source_identity_that_can_own_their_endpoint() {
        let credential = credential(ServerKind::Subsonic);
        let own = SourceId::remote(
            "subsonic",
            &url::Url::parse("https://music.example.test/base").expect("URL"),
        )
        .expect("endpoint owner");
        let other = SourceId::remote(
            "subsonic",
            &url::Url::parse("https://other.example.test").expect("URL"),
        )
        .expect("other owner");

        assert!(encode_for(SourceId::random(), &credential).is_ok());
        let encoded = encode_for(own, &credential).expect("endpoint owner encodes");
        assert_eq!(decode_for(own, &encoded), Ok(credential.clone()));
        for reserved in [SourceId::local(), SourceId::radio_browser(), other] {
            assert_eq!(
                encode_for(reserved, &credential).map(|_| ()),
                Err(ServerCredentialError::InvalidData)
            );
            assert_eq!(
                decode_for(reserved, &encoded),
                Err(ServerCredentialError::InvalidData)
            );
        }
    }

    #[test]
    fn the_keyring_account_is_only_the_source_id_in_a_dedicated_service() {
        let source_id = SourceId::random();
        assert_eq!(account(source_id), source_id.to_string());
        assert_eq!(SERVICE, "io.github.jm2.tributary.server");
        assert_ne!(SERVICE, "io.github.jm2.tributary.lastfm");
        let first = SourceId::random();
        let second = SourceId::random();
        assert_ne!(account(first), account(second));
    }

    #[test]
    fn lookup_uses_only_credentials_bound_to_the_expected_endpoint() {
        let expected = endpoint("subsonic");
        let stored = credential(ServerKind::Subsonic);
        assert_eq!(
            classify(Ok(Some(stored.clone())), &expected),
            (RememberedLookup::Use(stored.clone()), false)
        );

        let moved = ServerEndpoint::new("subsonic", "https://moved.example.test/base")
            .expect("moved endpoint");
        assert!(stored.secret_for(&moved).is_none());
        assert_eq!(
            classify(Ok(Some(stored.clone())), &moved),
            (RememberedLookup::Ask { can_remember: true }, true)
        );
        let other_backend = endpoint("daap");
        assert_eq!(
            classify(Ok(Some(stored)), &other_backend),
            (RememberedLookup::Ask { can_remember: true }, true)
        );
        assert_eq!(
            classify(Ok(None), &expected),
            (RememberedLookup::Ask { can_remember: true }, false)
        );
        assert_eq!(
            classify(Err(ServerCredentialError::InvalidData), &expected),
            (RememberedLookup::Ask { can_remember: true }, true)
        );
        assert_eq!(
            classify(Err(ServerCredentialError::Unavailable), &expected),
            (
                RememberedLookup::Ask {
                    can_remember: false
                },
                false
            )
        );
    }

    #[tokio::test]
    async fn save_load_and_delete_round_trip_through_the_ordered_queue() {
        let store = Arc::new(MemoryStore::default());
        let credentials = service(&store);
        let source_id = SourceId::random();

        assert_eq!(credentials.probe().await, Ok(()));
        assert_eq!(credentials.load(source_id).await, Ok(None));
        credentials
            .save(source_id, credential(ServerKind::Jellyfin))
            .await
            .expect("saved");
        assert_eq!(
            credentials.load(source_id).await,
            Ok(Some(credential(ServerKind::Jellyfin)))
        );
        assert_eq!(
            credentials.lookup(source_id, endpoint("jellyfin")).await,
            RememberedLookup::Use(credential(ServerKind::Jellyfin))
        );
        credentials.delete(source_id).await.expect("deleted");
        assert_eq!(store.len(), 0);
        credentials.delete(source_id).await.expect("absent is fine");
    }

    #[tokio::test]
    async fn jobs_run_in_request_order() {
        let store = Arc::new(MemoryStore::default());
        let credentials = service(&store);
        let source_id = SourceId::random();
        // Request a save and then a removal without waiting in between, the
        // way a server removed right after it connected would.
        let save = credentials.save(source_id, credential(ServerKind::Subsonic));
        let delete = credentials.delete(source_id);
        let (saved, deleted) = tokio::join!(save, delete);
        assert_eq!((saved, deleted), (Ok(()), Ok(())));
        assert_eq!(store.raw(source_id), None, "the later removal wins");
    }

    #[tokio::test]
    async fn a_changed_endpoint_refuses_and_deletes_the_secret() {
        let store = Arc::new(MemoryStore::default());
        let credentials = service(&store);
        let source_id = SourceId::random();
        credentials
            .save(source_id, credential(ServerKind::Subsonic))
            .await
            .expect("saved");

        let moved = ServerEndpoint::new("subsonic", "https://elsewhere.example.test")
            .expect("moved endpoint");
        assert_eq!(
            credentials.lookup(source_id, moved).await,
            RememberedLookup::Ask { can_remember: true }
        );
        assert_eq!(store.raw(source_id), None);
    }

    #[tokio::test]
    async fn an_unreadable_record_is_deleted_and_the_dialog_may_remember_again() {
        let store = Arc::new(MemoryStore::default());
        let credentials = service(&store);
        let source_id = SourceId::random();
        store.insert_raw(source_id, vec![ENCODING_VERSION + 1, 1, 0, 0]);
        assert_eq!(
            credentials.lookup(source_id, endpoint("subsonic")).await,
            RememberedLookup::Ask { can_remember: true }
        );
        assert_eq!(store.len(), 0);
    }

    #[tokio::test]
    async fn an_unavailable_store_falls_back_to_the_dialog_without_remembering() {
        let store = Arc::new(MemoryStore::default());
        let credentials = service(&store);
        let source_id = SourceId::random();
        credentials
            .save(source_id, credential(ServerKind::Daap))
            .await
            .expect("saved");
        store.set_unavailable(true);

        assert_eq!(
            credentials.probe().await,
            Err(ServerCredentialError::Unavailable)
        );
        assert_eq!(
            credentials.lookup(source_id, endpoint("daap")).await,
            RememberedLookup::Ask {
                can_remember: false
            }
        );
        assert_eq!(
            credentials
                .save(source_id, credential(ServerKind::Daap))
                .await,
            Err(ServerCredentialError::Unavailable)
        );
        assert_eq!(
            credentials.forget(source_id).await,
            Err(ServerCredentialError::Unavailable)
        );
        assert!(
            store.raw(source_id).is_some(),
            "nothing pretended to delete"
        );
    }

    #[tokio::test]
    async fn an_unsupported_platform_never_touches_the_store() {
        let store = Arc::new(MemoryStore::default());
        let source_id = SourceId::random();
        store.insert_raw(
            source_id,
            encode(&credential(ServerKind::Plex))
                .expect("encodes")
                .to_vec(),
        );
        let credentials = ServerCredentials::with_store(
            &tokio::runtime::Handle::current(),
            Arc::clone(&store) as Arc<dyn ServerCredentialStore>,
            false,
        );
        assert!(!credentials.supported());
        assert_eq!(
            credentials.lookup(source_id, endpoint("plex")).await,
            RememberedLookup::Ask {
                can_remember: false
            }
        );
        assert_eq!(
            credentials.delete(source_id).await,
            Err(ServerCredentialError::Unavailable)
        );
        assert!(store.raw(source_id).is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forgetting_a_jellyfin_session_signs_it_out_then_deletes_it() {
        let mock =
            MockHttpService::start(vec![MockRoute::new(Method::POST, "/jf/Sessions/Logout")
                .reply(MockResponse::status(StatusCode::NO_CONTENT))])
            .await;
        let store = Arc::new(MemoryStore::default());
        let credentials = service(&store);
        let source_id = SourceId::random();
        let endpoint = ServerEndpoint::new("jellyfin", &format!("{}/jf/", mock.base_url()))
            .expect("mock endpoint");
        let remembered =
            RememberedCredential::new(endpoint, secret(ServerKind::Jellyfin)).expect("credential");
        credentials
            .save(source_id, remembered)
            .await
            .expect("saved");

        assert_eq!(credentials.forget(source_id).await, Ok(true));

        assert_eq!(store.raw(source_id), None);
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, Method::POST);
        assert_eq!(requests[0].uri.path(), "/jf/Sessions/Logout");
        let authorization = requests[0]
            .headers
            .get(reqwest::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .expect("logout authorization");
        assert!(authorization.contains(&format!(r#"Token="{TOKEN}""#)));
        assert!(!requests[0].uri.to_string().contains(TOKEN));
        mock.finish().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forgetting_still_deletes_when_the_server_cannot_be_reached() {
        let store = Arc::new(MemoryStore::default());
        let credentials = service(&store);
        let source_id = SourceId::random();
        // Port 9 (discard) on loopback refuses the connection.
        let endpoint =
            ServerEndpoint::new("jellyfin", "http://127.0.0.1:9").expect("unreachable endpoint");
        let remembered =
            RememberedCredential::new(endpoint, secret(ServerKind::Jellyfin)).expect("credential");
        credentials
            .save(source_id, remembered)
            .await
            .expect("saved");

        assert_eq!(credentials.forget(source_id).await, Ok(true));
        assert_eq!(store.raw(source_id), None);
    }

    #[tokio::test]
    async fn forgetting_a_password_sends_nothing_anywhere() {
        let store = Arc::new(MemoryStore::default());
        let credentials = service(&store);
        let source_id = SourceId::random();
        credentials
            .save(source_id, credential(ServerKind::Subsonic))
            .await
            .expect("saved");
        assert_eq!(credentials.forget(source_id).await, Ok(true));
        assert_eq!(store.len(), 0);
        assert_eq!(credentials.forget(source_id).await, Ok(false));
    }

    #[test]
    fn a_failed_session_sign_out_logs_no_secret() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let endpoint =
            ServerEndpoint::new("jellyfin", "http://127.0.0.1:9").expect("unreachable endpoint");
        let remembered =
            RememberedCredential::new(endpoint, secret(ServerKind::Jellyfin)).expect("credential");
        let events = crate::test_log_capture::capture_events(|| {
            super::revoke_remembered_session(runtime.handle(), &remembered);
        });
        assert!(!events.is_empty(), "the failure is reported");
        for event in events {
            for (_, value) in &event.fields {
                assert!(
                    !value.contains(TOKEN) && !value.contains("4f1c0a5e"),
                    "{value}"
                );
            }
        }
    }
}
