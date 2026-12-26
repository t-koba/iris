pub use iris_remote_transport::*;

/// Text fields of the edit dialog, so the update handler can use a single `match`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditField {
    LocalPath,
    Host,
    SshUser,
    SshPort,
    SshIdentityFile,
    RemoteBase,
    Notes,
}
