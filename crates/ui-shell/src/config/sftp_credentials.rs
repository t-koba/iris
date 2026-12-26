use super::model::SavedSftpLocation;
use async_trait::async_trait;
use iris_platform_integration::{credential_store::OsCredentialStore, error::PlatformError};
use std::fmt;

/// A credential error with no keyring payload, account name, or reference.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SftpCredentialError {
    NotFound,
    Unavailable,
    Unreadable,
    OperationFailed,
    InvalidReference,
    InvalidLocation,
}

impl fmt::Display for SftpCredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotFound => "saved SFTP credential was not found",
            Self::Unavailable => "SFTP credential store is unavailable",
            Self::Unreadable => "saved SFTP credential could not be read",
            Self::OperationFailed => "SFTP credential store operation failed",
            Self::InvalidReference => "invalid saved SFTP credential reference",
            Self::InvalidLocation => "invalid saved SFTP location",
        })
    }
}

impl std::error::Error for SftpCredentialError {}

impl From<PlatformError> for SftpCredentialError {
    fn from(error: PlatformError) -> Self {
        match error {
            PlatformError::CredentialNotFound { .. } => Self::NotFound,
            PlatformError::CredentialStoreUnavailable { .. }
            | PlatformError::CredentialStoreInitializationFailed => Self::Unavailable,
            PlatformError::CredentialDataUnreadable { .. } => Self::Unreadable,
            _ => Self::OperationFailed,
        }
    }
}

#[async_trait]
pub(super) trait CredentialStore: Sync {
    async fn store(&self, reference: &str, secret: String) -> Result<(), SftpCredentialError>;
    async fn load(&self, reference: &str) -> Result<String, SftpCredentialError>;
    async fn delete(&self, reference: &str) -> Result<(), SftpCredentialError>;
}

#[async_trait]
impl CredentialStore for OsCredentialStore {
    async fn store(&self, reference: &str, secret: String) -> Result<(), SftpCredentialError> {
        with_os_store(reference, move |service, reference| {
            Self.store(service, reference, &secret)
        })
        .await
    }

    async fn load(&self, reference: &str) -> Result<String, SftpCredentialError> {
        with_os_store(reference, |service, reference| {
            Self.load(service, reference)
        })
        .await
    }

    async fn delete(&self, reference: &str) -> Result<(), SftpCredentialError> {
        with_os_store(reference, |service, reference| {
            Self.delete(service, reference)
        })
        .await
    }
}

async fn with_os_store<T: Send + 'static>(
    reference: &str,
    operation: impl FnOnce(&str, &str) -> Result<T, PlatformError> + Send + 'static,
) -> Result<T, SftpCredentialError> {
    let reference = reference.to_owned();
    tokio::task::spawn_blocking(move || {
        // keyring-core logs its account name at debug level through the log bridge.
        tracing::dispatcher::with_default(&tracing::Dispatch::none(), || {
            // A colon cannot occur in a saved location token. The cleanup journal
            // uses this qualifier to address the separate mount keyring service.
            let result = match reference.strip_prefix("ssh:") {
                Some(account) => operation("iris-ssh", account),
                None => operation("iris-sftp", &reference),
            };
            result.map_err(SftpCredentialError::from)
        })
    })
    .await
    .map_err(|_| SftpCredentialError::OperationFailed)?
}

/// Loads a password or key passphrase on demand, without changing the saved location.
/// `Ok(None)` means the location has no credential reference, not that its credential is missing.
pub async fn load_sftp_credential(
    location: &SavedSftpLocation,
) -> Result<Option<String>, SftpCredentialError> {
    load_sftp_credential_with(location, &OsCredentialStore).await
}

pub(super) async fn load_sftp_credential_with(
    location: &SavedSftpLocation,
    store: &dyn CredentialStore,
) -> Result<Option<String>, SftpCredentialError> {
    if location
        .credential_ref
        .as_deref()
        .is_some_and(|reference| !super::model::valid_sftp_token(reference))
    {
        return Err(SftpCredentialError::InvalidReference);
    }
    location
        .validate()
        .map_err(|_| SftpCredentialError::InvalidLocation)?;
    let Some(reference) = location.credential_ref.as_deref() else {
        return Ok(None);
    };
    store.load(reference).await.map(Some)
}
