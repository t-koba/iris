use crate::error::PlatformError;
use keyring_core::{Entry, Error};
use std::sync::{Arc, OnceLock};

fn map_keyring_error(error: Error) -> PlatformError {
    let message = error.to_string();
    match error {
        Error::NoEntry => PlatformError::CredentialNotFound { message },
        // A missing default store indicates initialization did not complete.
        Error::NoDefaultStore => PlatformError::CredentialStoreInitializationFailed,
        Error::NoStorageAccess(_) | Error::PlatformFailure(_) | Error::BadStoreFormat(_) => {
            PlatformError::CredentialStoreUnavailable { message }
        }
        Error::BadEncoding(_) | Error::BadDataFormat(..) => {
            PlatformError::CredentialDataUnreadable { message }
        }
        _ => PlatformError::CredentialStoreOperation { message },
    }
}

static DEFAULT_STORE: OnceLock<Result<(), String>> = OnceLock::new();

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn create_default_store() -> Result<Arc<keyring_core::CredentialStore>, String> {
    #[cfg(target_os = "linux")]
    let store = dbus_secret_service_keyring_store::Store::new();
    #[cfg(target_os = "macos")]
    let store = apple_native_keyring_store::keychain::Store::new();
    #[cfg(target_os = "windows")]
    let store = windows_native_keyring_store::Store::new();
    let store = store.map_err(|error| error.to_string())?;
    Ok(store)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn create_default_store() -> Result<Arc<keyring_core::CredentialStore>, String> {
    Err("No native credential store is configured for this platform.".into())
}

fn ensure_default_store() -> Result<(), PlatformError> {
    DEFAULT_STORE
        .get_or_init(|| {
            let store = create_default_store()?;
            keyring_core::set_default_store(store);
            Ok(())
        })
        .as_ref()
        .map_err(|message| PlatformError::CredentialStoreUnavailable {
            message: message.clone(),
        })
        .map(|_| ())
}

/// OS credential store (macOS Keychain / Windows Credential Manager / Linux Secret Service).
pub struct OsCredentialStore;

impl OsCredentialStore {
    pub fn store(&self, service: &str, key: &str, value: &str) -> Result<(), PlatformError> {
        ensure_default_store()?;
        let entry = Entry::new(service, key).map_err(map_keyring_error)?;
        entry.set_password(value).map_err(map_keyring_error)
    }

    pub fn load(&self, service: &str, key: &str) -> Result<String, PlatformError> {
        ensure_default_store()?;
        let entry = Entry::new(service, key).map_err(map_keyring_error)?;
        entry.get_password().map_err(map_keyring_error)
    }

    pub fn delete(&self, service: &str, key: &str) -> Result<(), PlatformError> {
        ensure_default_store()?;
        let entry = Entry::new(service, key).map_err(map_keyring_error)?;
        entry.delete_credential().map_err(map_keyring_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_entry_maps_to_not_found() {
        assert!(matches!(
            map_keyring_error(Error::NoEntry),
            PlatformError::CredentialNotFound { .. }
        ));
    }

    #[test]
    fn no_default_store_maps_to_initialization_failure() {
        assert!(matches!(
            map_keyring_error(Error::NoDefaultStore),
            PlatformError::CredentialStoreInitializationFailed
        ));
    }

    #[test]
    fn no_storage_access_maps_to_unavailable() {
        let error = Error::NoStorageAccess(Box::new(std::io::Error::other("store locked")));
        assert!(matches!(
            map_keyring_error(error),
            PlatformError::CredentialStoreUnavailable { .. }
        ));
    }

    #[test]
    fn invalid_encoding_maps_to_unreadable_data() {
        assert!(matches!(
            map_keyring_error(Error::BadEncoding(vec![0xff])),
            PlatformError::CredentialDataUnreadable { .. }
        ));
    }

    #[test]
    fn too_long_maps_to_operation_error_not_unavailable() {
        let error = Error::TooLong("account".into(), 32);
        let original_message = error.to_string();
        assert!(matches!(
            map_keyring_error(error),
            PlatformError::CredentialStoreOperation { message } if message == original_message
        ));
    }
}
