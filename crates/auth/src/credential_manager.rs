use crate::token::TokenSet;
use iris_platform_integration::credential_store::OsCredentialStore;
use iris_platform_integration::error::PlatformError;
use thiserror::Error;

const SERVICE_PREFIX: &str = "iris-fm";

#[derive(Debug, Error)]
pub enum CredentialError {
    #[error("platform credential store error: {0}")]
    Platform(#[source] PlatformError),

    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("credential not found: {key}")]
    NotFound { key: String },

    #[error("OS credential store could not be initialized")]
    StoreInitializationFailed,

    #[error("credential store unavailable: {message}")]
    StoreUnavailable { message: String },

    #[error("invalid saved credential: {message}")]
    InvalidSavedCredential { message: String },
}

impl From<PlatformError> for CredentialError {
    fn from(error: PlatformError) -> Self {
        match error {
            PlatformError::CredentialStoreInitializationFailed => Self::StoreInitializationFailed,
            PlatformError::CredentialStoreUnavailable { message } => {
                Self::StoreUnavailable { message }
            }
            error => Self::Platform(error),
        }
    }
}

fn map_load_error(error: PlatformError, key: String) -> CredentialError {
    match error {
        PlatformError::CredentialNotFound { .. } => CredentialError::NotFound { key },
        PlatformError::CredentialDataUnreadable { message } => {
            CredentialError::InvalidSavedCredential { message }
        }
        error => error.into(),
    }
}

fn parse_token(value: &str) -> Result<TokenSet, CredentialError> {
    serde_json::from_str(value).map_err(|error| CredentialError::InvalidSavedCredential {
        // Serde's error text can include values from the saved credential.
        message: format!(
            "invalid token data at line {} column {}",
            error.line(),
            error.column()
        ),
    })
}

/// Stores and loads a `TokenSet` per backend id in the OS credential store.
pub struct CredentialManager {
    store: OsCredentialStore,
}

impl Default for CredentialManager {
    fn default() -> Self {
        Self::new()
    }
}

impl CredentialManager {
    pub fn new() -> Self {
        Self {
            store: OsCredentialStore,
        }
    }

    pub fn save_token(
        &self,
        backend_id: &str,
        account_id: &str,
        token: &TokenSet,
    ) -> Result<(), CredentialError> {
        let service = format!("{}-{}", SERVICE_PREFIX, backend_id);
        let value = serde_json::to_string(token)?;
        self.store.store(&service, account_id, &value)?;
        Ok(())
    }

    pub fn load_token(
        &self,
        backend_id: &str,
        account_id: &str,
    ) -> Result<TokenSet, CredentialError> {
        let service = format!("{}-{}", SERVICE_PREFIX, backend_id);
        let value = self
            .store
            .load(&service, account_id)
            .map_err(|error| map_load_error(error, format!("{}:{}", backend_id, account_id)))?;
        parse_token(&value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_entry_maps_to_not_found() {
        let error = PlatformError::CredentialNotFound {
            message: "No matching credential found".into(),
        };
        let mapped = map_load_error(error, "pcloud:account".into());

        assert!(matches!(
            mapped,
            CredentialError::NotFound { ref key } if key == "pcloud:account"
        ));
        assert!(!matches!(mapped, CredentialError::StoreUnavailable { .. }));
    }

    #[test]
    fn store_initialization_failure_is_preserved_on_load_and_save() {
        let error = PlatformError::CredentialStoreInitializationFailed;
        assert!(matches!(
            map_load_error(error, "pcloud:account".into()),
            CredentialError::StoreInitializationFailed
        ));
        assert!(matches!(
            CredentialError::from(PlatformError::CredentialStoreInitializationFailed),
            CredentialError::StoreInitializationFailed
        ));
    }

    #[test]
    fn unavailable_store_maps_to_store_unavailable() {
        let error = PlatformError::CredentialStoreUnavailable {
            message: "credential store locked".into(),
        };
        let mapped = map_load_error(error, "pcloud:account".into());

        assert!(matches!(
            mapped,
            CredentialError::StoreUnavailable { ref message } if message == "credential store locked"
        ));
        assert!(!matches!(mapped, CredentialError::NotFound { .. }));
    }

    #[test]
    fn unreadable_data_maps_to_invalid_saved_credential() {
        let error = PlatformError::CredentialDataUnreadable {
            message: "invalid encoding".into(),
        };
        assert!(matches!(
            map_load_error(error, "pcloud:account".into()),
            CredentialError::InvalidSavedCredential { message } if message == "invalid encoding"
        ));
    }

    #[test]
    fn malformed_token_maps_to_invalid_saved_credential() {
        for value in ["not json", "{}"] {
            assert!(matches!(
                parse_token(value),
                Err(CredentialError::InvalidSavedCredential { .. })
            ));
        }
    }

    #[test]
    fn other_platform_errors_are_preserved() {
        let error = PlatformError::CredentialStoreOperation {
            message: "invalid account name".into(),
        };
        assert!(matches!(
            map_load_error(error, "pcloud:account".into()),
            CredentialError::Platform(PlatformError::CredentialStoreOperation { .. })
        ));
    }
}
