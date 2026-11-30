use crate::error::PlatformError;

/// A missing entry is a different condition from an unusable credential store.
fn map_keyring_error(error: keyring::Error) -> PlatformError {
    match error {
        keyring::Error::NoEntry => PlatformError::CredentialNotFound {
            message: error.to_string(),
        },
        other => PlatformError::CredentialStoreUnavailable {
            message: other.to_string(),
        },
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
    fn missing_entry_and_unavailable_store_map_to_distinct_errors() {
        let missing = map_keyring_error(keyring::Error::NoEntry);
        let unavailable = map_keyring_error(keyring::Error::NoDefaultStore);

        assert!(matches!(missing, PlatformError::CredentialNotFound { .. }));
        assert!(matches!(
            unavailable,
            PlatformError::CredentialStoreUnavailable { .. }
        ));
        assert!(!matches!(
            missing,
            PlatformError::CredentialStoreUnavailable { .. }
        ));
        assert!(!matches!(
            unavailable,
            PlatformError::CredentialNotFound { .. }
        ));
    }
}
