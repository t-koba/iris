#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    #[error("trash operation failed: {message}")]
    Trash { message: String },

    #[error("file watch failed: {message}")]
    FileWatch { message: String },

    #[error("default app launch failed: {message}")]
    DefaultApp { message: String },

    #[error("credential not found in store: {message}")]
    CredentialNotFound { message: String },

    #[error("credential store unavailable: {message}")]
    CredentialStoreUnavailable { message: String },

    #[error("mount operation failed: {message}")]
    Mount { message: String },

    #[error("path error: {message}")]
    Path { message: String },

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}
