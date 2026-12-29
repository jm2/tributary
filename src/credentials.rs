//! Native protected credential storage shared by every secret Tributary keeps.
//!
//! Only the operating system's own vault is used: Secret Service (through an
//! encrypted `crypto-rust` session) on Linux, Keychain Services on macOS and
//! Windows Credential Manager. There is deliberately no fallback. A missing,
//! locked, denied or unavailable vault is a closed failure that the caller
//! must surface to the user; nothing is ever written to a settings file, the
//! database, an environment variable or a weaker keyring backend instead.
//!
//! The vault operations are synchronous and may block on a desktop unlock
//! prompt, so callers run them on a dedicated blocking thread.

use std::fmt;
use std::sync::Arc;

use zeroize::{Zeroize, Zeroizing};

/// An in-memory secret that is redacted from formatting and wiped on drop.
#[derive(Clone, Eq, PartialEq)]
pub struct ProtectedString(String);

impl ProtectedString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ProtectedString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ProtectedString([REDACTED])")
    }
}

impl Drop for ProtectedString {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// The native vault could not complete an operation.
///
/// It carries no platform detail: vault errors can echo service names,
/// attribute values or other context that must not reach logs or the UI.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("protected credential store is unavailable")]
pub struct NativeStoreUnavailable;

/// Whether this build has a native protected store at all. Platforms without
/// one (Android) never offer to remember a secret.
pub const NATIVE_STORE_SUPPORTED: bool = cfg!(any(
    target_os = "linux",
    target_os = "windows",
    target_os = "macos"
));

// Android reports its own `target_os`, so the Linux store never applies there.
#[cfg(target_os = "android")]
const _: () = assert!(!NATIVE_STORE_SUPPORTED);

/// Read one vault entry. `Ok(None)` means the vault answered and holds no
/// entry for this service and account.
pub fn read_native_secret(
    service: &str,
    account: &str,
) -> Result<Option<Zeroizing<Vec<u8>>>, NativeStoreUnavailable> {
    let entry = native_entry(service, account)?;
    match entry.get_secret() {
        Ok(bytes) => Ok(Some(Zeroizing::new(bytes))),
        Err(keyring_core::Error::NoEntry) => Ok(None),
        Err(_) => Err(NativeStoreUnavailable),
    }
}

/// Create or replace one vault entry.
pub fn write_native_secret(
    service: &str,
    account: &str,
    secret: &[u8],
) -> Result<(), NativeStoreUnavailable> {
    native_entry(service, account)?
        .set_secret(secret)
        .map_err(|_| NativeStoreUnavailable)
}

/// Delete one vault entry. An entry that is already absent is not an error.
pub fn delete_native_secret(service: &str, account: &str) -> Result<(), NativeStoreUnavailable> {
    let entry = native_entry(service, account)?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
        Err(_) => Err(NativeStoreUnavailable),
    }
}

/// Check that the native vault can be opened right now, without reading or
/// writing any entry.
pub fn probe_native_store() -> Result<(), NativeStoreUnavailable> {
    native_store().map(drop)
}

fn native_entry(
    service: &str,
    account: &str,
) -> Result<keyring_core::Entry, NativeStoreUnavailable> {
    // Construct the selected native store explicitly for every operation.
    // Failed Secret Service/Keychain/Credential Manager initialization is
    // therefore retryable instead of poisoning a process-global initializer.
    native_store()?
        .build(service, account, None)
        .map_err(|_| NativeStoreUnavailable)
}

#[cfg(target_os = "linux")]
fn native_store() -> Result<Arc<keyring_core::CredentialStore>, NativeStoreUnavailable> {
    let store: Arc<keyring_core::CredentialStore> =
        zbus_secret_service_keyring_store::Store::new().map_err(|_| NativeStoreUnavailable)?;
    Ok(store)
}

#[cfg(target_os = "windows")]
fn native_store() -> Result<Arc<keyring_core::CredentialStore>, NativeStoreUnavailable> {
    let store: Arc<keyring_core::CredentialStore> =
        windows_native_keyring_store::Store::new().map_err(|_| NativeStoreUnavailable)?;
    Ok(store)
}

#[cfg(target_os = "macos")]
fn native_store() -> Result<Arc<keyring_core::CredentialStore>, NativeStoreUnavailable> {
    let store: Arc<keyring_core::CredentialStore> =
        apple_native_keyring_store::keychain::Store::new().map_err(|_| NativeStoreUnavailable)?;
    Ok(store)
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn native_store() -> Result<Arc<keyring_core::CredentialStore>, NativeStoreUnavailable> {
    Err(NativeStoreUnavailable)
}

#[cfg(test)]
mod tests {
    use super::{NativeStoreUnavailable, ProtectedString};

    #[test]
    fn protected_strings_are_redacted_and_compare_by_value() {
        let secret = ProtectedString::new("do-not-print-this");
        assert_eq!(format!("{secret:?}"), "ProtectedString([REDACTED])");
        assert_eq!(secret.expose(), "do-not-print-this");
        assert_eq!(secret.clone(), secret);
    }

    #[test]
    fn store_failures_carry_no_platform_detail() {
        let rendered = format!("{NativeStoreUnavailable:?} {NativeStoreUnavailable}");
        assert_eq!(
            rendered,
            "NativeStoreUnavailable protected credential store is unavailable"
        );
    }
}
