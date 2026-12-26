//! Durable application configuration.
//!
//! On disk the configuration is split into app settings, layout state and remote connections;
//! in memory it is the single `LayoutConfig`.

mod io;
mod model;
mod sftp_credentials;

pub(crate) use io::{change_mapping, MappingChange};
pub use io::{
    config_dir_for_storage, load_config, parse_config_files, remove_sftp_location, save_config,
    save_sftp_location, LoadedMappings,
};
pub(crate) use model::default_batch_rename_max_padding;
pub use model::{
    LayoutConfig, LocaleChoice, PaneTabConfig, PdfTextSearchSettings, RemoteTransportSecretWarning,
    SavedSftpLocation, ShortcutOverride, SidebarGroupConfig, SidebarItemConfig, ThemeChoice,
};

pub use sftp_credentials::{load_sftp_credential, SftpCredentialError};

#[cfg(test)]
mod tests;
