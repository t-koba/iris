use crate::token::TokenSet;
use iris_platform_integration::credential_store::OsCredentialStore;
use iris_platform_integration::error::PlatformError;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use thiserror::Error;

const TOKEN_SERVICE_PREFIX: &str = "iris-fm";
// Outside the `iris-fm-` token namespace, with no Windows keyring separator.
const WEBDAV_SERVICE: &str = "iris-webdav";
const GOOGLE_DRIVE_SERVICE: &str = "iris-google-drive";
const ONE_DRIVE_SERVICE: &str = "iris-onedrive";

/// A WebDAV username and password, with no public serialization or formatting.
pub struct WebDavSecret(WebDavSecretFields);

#[derive(Serialize, Deserialize)]
struct WebDavSecretFields {
    username: String,
    password: String,
}

impl WebDavSecret {
    pub fn new(username: String, password: String) -> Self {
        Self(WebDavSecretFields { username, password })
    }

    /// Consumes the secret to hand its username and password to an authentication caller.
    pub fn into_parts(self) -> (String, String) {
        (self.0.username, self.0.password)
    }
}

/// A Google Drive refresh token and its granted scope URI, with no public serialization or formatting.
pub struct GoogleDriveSecret(GoogleDriveSecretFields);

#[derive(Serialize, Deserialize)]
struct GoogleDriveSecretFields {
    refresh_token: String,
    scope_uri: String,
}

impl GoogleDriveSecret {
    /// Stores the exact granted scope URI without interpreting or normalizing it.
    pub fn new(refresh_token: String, scope_uri: String) -> Self {
        Self(GoogleDriveSecretFields {
            refresh_token,
            scope_uri,
        })
    }

    /// Consumes the secret and returns the refresh token and granted scope URI, in that order.
    pub fn into_parts(self) -> (String, String) {
        (self.0.refresh_token, self.0.scope_uri)
    }
}

/// A OneDrive refresh token, with no public serialization or formatting.
pub struct OneDriveSecret(OneDriveSecretFields);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OneDriveSecretFields {
    refresh_token: String,
}

impl OneDriveSecret {
    pub fn new(refresh_token: String) -> Self {
        Self(OneDriveSecretFields { refresh_token })
    }

    /// Consumes the secret to hand the refresh token to an authentication caller.
    pub fn into_refresh_token(self) -> String {
        self.0.refresh_token
    }
}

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
            PlatformError::CredentialDataUnreadable { .. } => Self::InvalidSavedCredential {
                message: "unreadable credential data".into(),
            },
            error => Self::Platform(error),
        }
    }
}

fn map_load_error(error: PlatformError, key: String) -> CredentialError {
    match error {
        PlatformError::CredentialNotFound { .. } => CredentialError::NotFound { key },
        error => error.into(),
    }
}

fn map_oauth_secret_load_error(error: PlatformError, key: String) -> CredentialError {
    // Do not expose diagnostics from the underlying store when loading OAuth secrets.
    match error {
        PlatformError::CredentialNotFound { .. }
        | PlatformError::CredentialStoreInitializationFailed
        | PlatformError::CredentialDataUnreadable { .. } => map_load_error(error, key),
        PlatformError::CredentialStoreUnavailable { .. } => CredentialError::StoreUnavailable {
            message: "OS credential store is unavailable".into(),
        },
        _ => CredentialError::Platform(PlatformError::CredentialStoreOperation {
            message: "could not load credential".into(),
        }),
    }
}

fn map_delete_result(result: Result<(), PlatformError>) -> Result<(), CredentialError> {
    match result {
        Ok(()) | Err(PlatformError::CredentialNotFound { .. }) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn escape_account_key(backend_id: &str) -> String {
    // Windows keyring joins account and service with `.`. Escape it to preserve the
    // namespace boundary even when a token's backend id contains dots. Escape `%`
    // to keep the mapping unambiguous and NUL to avoid truncation.
    backend_id
        .replace('%', "%25")
        .replace('.', "%2E")
        .replace('\0', "%00")
}

fn parse_saved<T: DeserializeOwned>(value: &str) -> Result<T, CredentialError> {
    serde_json::from_str(value).map_err(|error| CredentialError::InvalidSavedCredential {
        // Serde's error text can include values from the saved credential.
        message: format!(
            "invalid credential data at line {} column {}",
            error.line(),
            error.column()
        ),
    })
}

/// Persists backend tokens and secrets in the OS credential store.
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
        let service = format!("{TOKEN_SERVICE_PREFIX}-{backend_id}");
        let value = serde_json::to_string(token)?;
        self.store.store(&service, account_id, &value)?;
        Ok(())
    }

    pub fn load_token(
        &self,
        backend_id: &str,
        account_id: &str,
    ) -> Result<TokenSet, CredentialError> {
        let service = format!("{TOKEN_SERVICE_PREFIX}-{backend_id}");
        let value = self
            .store
            .load(&service, account_id)
            .map_err(|error| map_load_error(error, format!("{}:{}", backend_id, account_id)))?;
        parse_saved(&value)
    }

    /// Removes a saved token. A missing entry is already deleted.
    pub fn delete_token(&self, backend_id: &str, account_id: &str) -> Result<(), CredentialError> {
        let service = format!("{TOKEN_SERVICE_PREFIX}-{backend_id}");
        map_delete_result(self.store.delete(&service, account_id))
    }

    pub fn save_webdav_secret(
        &self,
        backend_id: &str,
        secret: &WebDavSecret,
    ) -> Result<(), CredentialError> {
        let value = serde_json::to_string(&secret.0)?;
        self.store
            .store(WEBDAV_SERVICE, &escape_account_key(backend_id), &value)?;
        Ok(())
    }

    pub fn load_webdav_secret(&self, backend_id: &str) -> Result<WebDavSecret, CredentialError> {
        let value = self
            .store
            .load(WEBDAV_SERVICE, &escape_account_key(backend_id))
            .map_err(|error| map_load_error(error, backend_id.to_owned()))?;
        parse_saved(&value).map(WebDavSecret)
    }

    /// Removes a WebDAV secret. A missing entry is already deleted.
    pub fn delete_webdav_secret(&self, backend_id: &str) -> Result<(), CredentialError> {
        map_delete_result(
            self.store
                .delete(WEBDAV_SERVICE, &escape_account_key(backend_id)),
        )
    }

    pub fn save_google_drive_secret(
        &self,
        backend_id: &str,
        secret: &GoogleDriveSecret,
    ) -> Result<(), CredentialError> {
        let value = serde_json::to_string(&secret.0)?;
        self.store.store(
            GOOGLE_DRIVE_SERVICE,
            &escape_account_key(backend_id),
            &value,
        )?;
        Ok(())
    }

    pub fn load_google_drive_secret(
        &self,
        backend_id: &str,
    ) -> Result<GoogleDriveSecret, CredentialError> {
        let value = self
            .store
            .load(GOOGLE_DRIVE_SERVICE, &escape_account_key(backend_id))
            .map_err(|error| map_oauth_secret_load_error(error, backend_id.to_owned()))?;
        parse_saved(&value).map(GoogleDriveSecret)
    }

    /// Removes a Google Drive secret. A missing entry is already deleted.
    pub fn delete_google_drive_secret(&self, backend_id: &str) -> Result<(), CredentialError> {
        map_delete_result(
            self.store
                .delete(GOOGLE_DRIVE_SERVICE, &escape_account_key(backend_id)),
        )
    }

    pub fn save_one_drive_secret(
        &self,
        backend_id: &str,
        secret: &OneDriveSecret,
    ) -> Result<(), CredentialError> {
        let value = serde_json::to_string(&secret.0)?;
        self.store
            .store(ONE_DRIVE_SERVICE, &escape_account_key(backend_id), &value)?;
        Ok(())
    }

    pub fn load_one_drive_secret(
        &self,
        backend_id: &str,
    ) -> Result<OneDriveSecret, CredentialError> {
        let value = self
            .store
            .load(ONE_DRIVE_SERVICE, &escape_account_key(backend_id))
            .map_err(|error| map_oauth_secret_load_error(error, backend_id.to_owned()))?;
        parse_saved(&value).map(OneDriveSecret)
    }

    /// Removes a OneDrive secret. A missing entry is already deleted.
    pub fn delete_one_drive_secret(&self, backend_id: &str) -> Result<(), CredentialError> {
        map_delete_result(
            self.store
                .delete(ONE_DRIVE_SERVICE, &escape_account_key(backend_id)),
        )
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
            message: "untrusted platform diagnostic with a saved value".into(),
        };
        assert!(matches!(
            map_load_error(error, "pcloud:account".into()),
            CredentialError::InvalidSavedCredential { message } if message == "unreadable credential data"
        ));
    }

    #[test]
    fn malformed_token_maps_to_invalid_saved_credential() {
        for value in ["not json", "{}"] {
            assert!(matches!(
                parse_saved::<TokenSet>(value),
                Err(CredentialError::InvalidSavedCredential { .. })
            ));
        }
    }

    #[test]
    fn backend_id_escapes_as_one_unambiguous_account_component() {
        assert_eq!(escape_account_key("webdav:1"), "webdav:1");
        assert_eq!(
            escape_account_key("server.iris-fm-test%2E\0"),
            "server%2Eiris-fm-test%252E%00"
        );
        assert_ne!(
            escape_account_key("server."),
            escape_account_key("server%2E")
        );
        assert_ne!(
            escape_account_key("server\0"),
            escape_account_key("server%00")
        );
    }

    #[test]
    fn webdav_secret_round_trips_without_altering_fields() {
        let username = "sample-user-é";
        let password = r#"sample-"quoted"-\-password"#;
        let secret = WebDavSecret::new(username.into(), password.into());
        let json = serde_json::to_string(&secret.0).unwrap();
        let loaded = parse_saved(&json).map(WebDavSecret).unwrap();
        assert_eq!(loaded.into_parts(), (username.into(), password.into()));
    }

    #[test]
    fn malformed_webdav_secret_does_not_echo_saved_data() {
        for json in [
            r#""sample-value""#,
            r#"{"username":"sample-value"}"#,
            r#"{"access_token":"sample-value"}"#,
        ] {
            let error = parse_saved::<WebDavSecretFields>(json)
                .err()
                .expect("malformed WebDAV data must fail to parse");
            assert!(matches!(
                error,
                CredentialError::InvalidSavedCredential { .. }
            ));
            assert!(!error.to_string().contains("sample-value"));
            assert!(!format!("{error:?}").contains("sample-value"));
        }
    }

    #[test]
    fn google_drive_secret_round_trips_only_refresh_token_and_exact_scope_uri() {
        let refresh_token = r#"synthetic-"quoted"-\-refresh"#;
        for scope_uri in [
            "https://www.googleapis.com/auth/drive.file",
            "https://www.googleapis.com/auth/drive",
        ] {
            let secret = GoogleDriveSecret::new(refresh_token.into(), scope_uri.into());
            let json = serde_json::to_string(&secret.0).unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&json).unwrap(),
                serde_json::json!({"refresh_token": refresh_token, "scope_uri": scope_uri})
            );
            let loaded = parse_saved(&json).map(GoogleDriveSecret).unwrap();
            assert_eq!(
                loaded.into_parts(),
                (refresh_token.into(), scope_uri.into())
            );
        }
    }

    #[test]
    fn malformed_google_drive_secret_does_not_echo_saved_data() {
        for json in [
            r#""synthetic-saved-value""#,
            r#"{"refresh_token":"synthetic-saved-value"}"#,
            r#"{"refresh_token":"synthetic-saved-value","scope_uri":false}"#,
        ] {
            let error = parse_saved::<GoogleDriveSecretFields>(json)
                .err()
                .expect("malformed Google Drive data must fail to parse");
            assert!(matches!(
                error,
                CredentialError::InvalidSavedCredential { .. }
            ));
            assert!(!error.to_string().contains("synthetic-saved-value"));
            assert!(!format!("{error:?}").contains("synthetic-saved-value"));
        }
    }

    #[test]
    fn one_drive_secret_stores_only_the_refresh_token_and_redacts_invalid_data() {
        let refresh_token = r#"synthetic-"quoted"-\-refresh"#;
        let secret = OneDriveSecret::new(refresh_token.into());
        let json = serde_json::to_string(&secret.0).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap(),
            serde_json::json!({"refresh_token": refresh_token})
        );
        assert_eq!(
            parse_saved(&json)
                .map(OneDriveSecret)
                .unwrap()
                .into_refresh_token(),
            refresh_token
        );
        for invalid in [
            r#"{"refresh_token": ["synthetic-saved-value"]}"#,
            r#"{"refresh_token":"sample", "access_token":"synthetic-saved-value"}"#,
            r#"{"client_secret":"synthetic-saved-value"}"#,
        ] {
            let error = parse_saved::<OneDriveSecretFields>(invalid)
                .err()
                .expect("invalid secret");
            assert!(matches!(
                error,
                CredentialError::InvalidSavedCredential { .. }
            ));
            assert!(!format!("{error:?}").contains("synthetic-saved-value"));
        }
    }

    #[test]
    fn oauth_secret_load_does_not_echo_store_diagnostics() {
        let message = "synthetic-saved-value";
        for error in [
            PlatformError::CredentialStoreUnavailable {
                message: message.into(),
            },
            PlatformError::CredentialDataUnreadable {
                message: message.into(),
            },
            PlatformError::CredentialStoreOperation {
                message: message.into(),
            },
        ] {
            let error = map_oauth_secret_load_error(error, "drive:1".into());
            assert!(!error.to_string().contains(message));
            assert!(!format!("{error:?}").contains(message));
        }
    }

    #[test]
    fn delete_ignores_only_missing_entry() {
        assert!(map_delete_result(Err(PlatformError::CredentialNotFound {
            message: "No matching credential found".into(),
        }))
        .is_ok());
        assert!(matches!(
            map_delete_result(Err(PlatformError::CredentialStoreInitializationFailed)),
            Err(CredentialError::StoreInitializationFailed)
        ));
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
