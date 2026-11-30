use crate::error::PlatformError;

fn map_keyring_error(error: keyring::Error) -> PlatformError {
    let message = error.to_string();
    match error {
        keyring::Error::NoEntry => PlatformError::CredentialNotFound { message },
        // keyring caches default store initialization for the lifetime of the process.
        keyring::Error::NoDefaultStore => PlatformError::CredentialStoreInitializationFailed,
        keyring::Error::NoStorageAccess(_)
        | keyring::Error::PlatformFailure(_)
        | keyring::Error::BadStoreFormat(_) => {
            PlatformError::CredentialStoreUnavailable { message }
        }
        keyring::Error::BadEncoding(_) | keyring::Error::BadDataFormat(..) => {
            PlatformError::CredentialDataUnreadable { message }
        }
        _ => PlatformError::CredentialStoreOperation { message },
    }
}

/// OS credential store (macOS Keychain / Windows Credential Manager / Linux Secret Service) via `keyring`.
pub struct OsCredentialStore;

impl OsCredentialStore {
    pub fn store(&self, service: &str, key: &str, value: &str) -> Result<(), PlatformError> {
        let entry = keyring::Entry::new(service, key).map_err(map_keyring_error)?;
        entry.set_password(value).map_err(map_keyring_error)
    }

    pub fn load(&self, service: &str, key: &str) -> Result<String, PlatformError> {
        let entry = keyring::Entry::new(service, key).map_err(map_keyring_error)?;
        entry.get_password().map_err(map_keyring_error)
    }

    pub fn delete(&self, service: &str, key: &str) -> Result<(), PlatformError> {
        let entry = keyring::Entry::new(service, key).map_err(map_keyring_error)?;
        entry.delete_credential().map_err(map_keyring_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_entry_maps_to_not_found() {
        assert!(matches!(
            map_keyring_error(keyring::Error::NoEntry),
            PlatformError::CredentialNotFound { .. }
        ));
    }

    #[test]
    fn no_default_store_maps_to_initialization_failure() {
        assert!(matches!(
            map_keyring_error(keyring::Error::NoDefaultStore),
            PlatformError::CredentialStoreInitializationFailed
        ));
    }

    #[test]
    fn no_storage_access_maps_to_unavailable() {
        let error =
            keyring::Error::NoStorageAccess(Box::new(std::io::Error::other("store locked")));
        assert!(matches!(
            map_keyring_error(error),
            PlatformError::CredentialStoreUnavailable { .. }
        ));
    }

    #[test]
    fn invalid_encoding_maps_to_unreadable_data() {
        assert!(matches!(
            map_keyring_error(keyring::Error::BadEncoding(vec![0xff])),
            PlatformError::CredentialDataUnreadable { .. }
        ));
    }

    #[test]
    fn too_long_maps_to_operation_error_not_unavailable() {
        let error = keyring::Error::TooLong("account".into(), 32);
        let original_message = error.to_string();
        assert!(matches!(
            map_keyring_error(error),
            PlatformError::CredentialStoreOperation { message } if message == original_message
        ));
    }
}
