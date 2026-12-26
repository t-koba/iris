use super::model::*;
use super::sftp_credentials::{CredentialStore, SftpCredentialError};
use crate::remote_transport::RemoteTransportMapping;
use crate::state::{ListColumnKind, ListColumnSpec};
use iris_platform_integration::credential_store::OsCredentialStore;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, MutexGuard};

const SETTINGS_FILE_NAME: &str = "settings.json";
const LAYOUT_FILE_NAME: &str = "layout.json";
const CONNECTIONS_FILE_NAME: &str = "connections.json";

static CONFIG_IO: Mutex<()> = Mutex::const_new(());

async fn lock_config(dir: &Path) -> Result<(File, MutexGuard<'static, ()>), String> {
    // Queue local callers asynchronously rather than tying up blocking threads on the OS lock.
    let local = CONFIG_IO.lock().await;
    let dir = dir.to_owned();
    // Lock a persistent sibling, never the JSON file that is atomically replaced.
    let file = tokio::task::spawn_blocking(move || -> std::io::Result<File> {
        std::fs::create_dir_all(&dir)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("config.lock"))?;
        file.lock()?;
        Ok(file)
    })
    .await
    .map_err(|_| "configuration lock task failed")?
    .map_err(|_| "could not lock configuration")?;
    Ok((file, local))
}

fn config_dir() -> Option<PathBuf> {
    dirs_next::config_dir().map(|d| d.join("iris"))
}

pub fn config_dir_for_storage() -> Option<PathBuf> {
    config_dir()
}

/// Returns defaults when the files do not exist.
#[tracing::instrument(name = "config.load", skip_all)]
pub async fn load_config() -> LayoutConfig {
    let dir = config_dir();
    // Finish any in-flight cleanup even if the caller stops waiting for the config.
    tokio::spawn(async move { load_config_at(dir.as_deref(), &OsCredentialStore).await })
        .await
        .unwrap_or_else(|_| {
            tracing::warn!("configuration load task failed");
            LayoutConfig::default()
        })
}

async fn load_config_at(dir: Option<&Path>, store: &dyn CredentialStore) -> LayoutConfig {
    let mut quarantined_files = Vec::new();
    let (settings, layout, connections) = {
        let lock = match dir {
            Some(dir) => lock_config(dir)
                .await
                .map_err(|error| tracing::warn!("{error}"))
                .ok(),
            None => None,
        };
        let mut quarantine = lock.as_ref().map(|_| &mut quarantined_files);
        let settings =
            load_segment::<SettingsFile>(dir, SETTINGS_FILE_NAME, quarantine.as_deref_mut()).await;
        let layout =
            load_segment::<LayoutFile>(dir, LAYOUT_FILE_NAME, quarantine.as_deref_mut()).await;
        let mut connections =
            load_segment::<ConnectionsFile>(dir, CONNECTIONS_FILE_NAME, quarantine).await;
        if let (Some(dir), Some(_lock)) = (dir, lock) {
            retry_pending_sftp_deletions(&dir.join(CONNECTIONS_FILE_NAME), &mut connections, store)
                .await;
        }
        (settings, layout, connections)
    };
    let notification_timeout_secs = settings.normalized_notification_timeout_secs();
    let (remote_transport_mappings, remote_transport_secret_warnings) =
        load_remote_transport_mappings(connections.remote_transport_mappings, store).await;

    LayoutConfig {
        show_hidden_files: settings.show_hidden_files,
        cache_encryption_policy: settings.cache_encryption_policy,
        thumbnail_cache_limit_bytes: settings.thumbnail_cache_limit_bytes,
        memory_budget_limit_bytes: settings.memory_budget_limit_bytes,
        map_tile_fetch_enabled: settings.map_tile_fetch_enabled,
        theme: settings.theme,
        locale: settings.locale,
        shortcut_overrides: settings.shortcut_overrides,
        remote_copy_undo_enabled: settings.remote_copy_undo_enabled,
        notification_timeout_secs,
        pdf_text_search: settings.pdf_text_search,
        batch_rename_max_padding: settings.batch_rename_max_padding,
        direct_thumbnail: settings.direct_thumbnail,
        sidebar_width: layout.sidebar_width,
        right_panel_width: layout.right_panel_width,
        preview_panel_height: layout.preview_panel_height,
        window_width: layout.window_width.clamp(640.0, 7680.0),
        window_height: layout.window_height.clamp(480.0, 4320.0),
        window_x: layout.window_x.filter(|value| value.is_finite()),
        window_y: layout.window_y.filter(|value| value.is_finite()),
        preview_position: layout.preview_position,
        dual_pane_enabled: layout.dual_pane_enabled,
        pane_split_ratio: layout.pane_split_ratio.clamp(0.1, 0.9),
        sidebar_visible: layout.sidebar_visible,
        preview_panel_visible: layout.preview_panel_visible,
        properties_panel_visible: layout.properties_panel_visible,
        list_columns: normalize_list_columns(layout.list_columns),
        secondary_list_columns: normalize_list_columns(layout.secondary_list_columns),
        properties_split_ratio: layout.properties_split_ratio.clamp(0.1, 0.9),
        properties_position: layout.properties_position,
        sidebar_groups: layout.sidebar_groups,
        tabs: layout.tabs,
        saved_sftp_locations: connections.saved_sftp_locations,
        remote_transport_mappings,
        remote_transport_secret_warnings,
        quarantined_files,
    }
}

pub(super) fn normalize_list_columns(columns: Vec<ListColumnSpec>) -> Vec<ListColumnSpec> {
    let mut normalized = Vec::new();
    for mut column in columns {
        if normalized
            .iter()
            .any(|current: &ListColumnSpec| current.kind == column.kind)
        {
            continue;
        }
        column.width = normalize_list_column_width(column.kind, column.width);
        if column.kind == ListColumnKind::Name {
            column.visible = true;
        }
        normalized.push(column);
    }

    for mut default_column in ListColumnSpec::default_columns() {
        if normalized
            .iter()
            .any(|current| current.kind == default_column.kind)
        {
            continue;
        }
        default_column.width =
            normalize_list_column_width(default_column.kind, default_column.width);
        normalized.push(default_column);
    }

    normalized
}

fn normalize_list_column_width(kind: ListColumnKind, width: f32) -> f32 {
    match kind {
        ListColumnKind::Name => width.max(0.0),
        ListColumnKind::Size => width.clamp(50.0, 300.0),
        ListColumnKind::Date => width.clamp(60.0, 300.0),
    }
}

async fn load_remote_transport_mappings(
    mappings: Vec<RemoteTransportMappingFile>,
    store: &dyn CredentialStore,
) -> (
    Vec<RemoteTransportMapping>,
    Vec<RemoteTransportSecretWarning>,
) {
    let mut loaded = Vec::new();
    let mut warnings = Vec::new();

    for file_mapping in mappings {
        let secret_ref = file_mapping.ssh_secret_ref.clone();
        let mut mapping = match file_mapping.into_mapping() {
            Ok(mapping) => mapping,
            Err(error) => {
                tracing::warn!("invalid remote transport mapping: {error}");
                continue;
            }
        };
        if mapping.local_mount_path.is_empty() && mapping.host.is_empty() {
            continue;
        }

        if let Some(secret_ref) = secret_ref.as_deref() {
            let (updated, warning) = apply_ssh_secret_load_result(
                mapping,
                store
                    .load(&format!("ssh:{secret_ref}"))
                    .await
                    .map_err(|error| error.to_string()),
            );
            mapping = updated;
            if let Some(warning) = warning {
                tracing::warn!(
                    mapping_id_hash = %crate::observability::stable_hash(mapping.id.as_bytes()),
                    host_hash = %crate::observability::stable_hash(mapping.host.as_bytes()),
                    "failed to load SSH secret: {}",
                    warning.error
                );
                warnings.push(warning);
            }
        }

        loaded.push(mapping);
    }

    (loaded, warnings)
}

pub(crate) fn apply_ssh_secret_load_result(
    mut mapping: RemoteTransportMapping,
    result: Result<String, String>,
) -> (RemoteTransportMapping, Option<RemoteTransportSecretWarning>) {
    match result {
        Ok(secret) => {
            mapping.ssh_password = secret;
            (mapping, None)
        }
        Err(error) => {
            mapping.enabled = false;
            let warning = RemoteTransportSecretWarning {
                mapping_id: mapping.id.clone(),
                host: mapping.host.clone(),
                error,
            };
            (mapping, Some(warning))
        }
    }
}

/// Reads one config file, using defaults for unreadable files and quarantining them when locked.
async fn load_segment<T>(
    dir: Option<&Path>,
    file_name: &str,
    quarantined: Option<&mut Vec<String>>,
) -> T
where
    T: Default + for<'de> Deserialize<'de>,
{
    let Some(path) = dir.map(|dir| dir.join(file_name)) else {
        tracing::warn!(
            config_file = file_name,
            "configuration directory is unavailable"
        );
        return T::default();
    };
    let path_hash = crate::observability::path_hash(&path);
    let content = match tokio::fs::read_to_string(&path).await {
        Ok(content) => {
            tracing::debug!(config_file = file_name, path_hash, "read config file");
            content
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            tracing::debug!(config_file = file_name, path_hash, "config file missing");
            return T::default();
        }
        Err(error) => {
            tracing::warn!(
                config_file = file_name,
                path_hash,
                "failed to read config file: {error}"
            );
            return T::default();
        }
    };

    match parse_segment(&content) {
        Ok(config) => config,
        Err(reason) => {
            // Deserialization diagnostics can contain arbitrary input from connections.json.
            let reason = if file_name == CONNECTIONS_FILE_NAME {
                "invalid connections configuration"
            } else {
                &reason
            };
            if let Some(quarantined) = quarantined {
                quarantine_config_file(&path, reason).await;
                quarantined.push(file_name.to_string());
            } else {
                tracing::warn!(
                    config_file = file_name,
                    reason,
                    "could not quarantine unreadable config file"
                );
            }
            T::default()
        }
    }
}

/// Parses one config file; the error is the quarantine reason.
pub(super) fn parse_segment<T: for<'de> Deserialize<'de>>(content: &str) -> Result<T, String> {
    let value = serde_json::from_str::<serde_json::Value>(content)
        .map_err(|error| format!("invalid-json-{error}"))?;
    schema_version_quarantine_reason(&value)?;
    serde_json::from_value(value).map_err(|error| format!("invalid-shape-{error}"))
}

/// Parses `content` as each config file kind; the entry point of the `config_load` fuzz target.
pub fn parse_config_files(content: &str) {
    let _ = parse_segment::<SettingsFile>(content);
    let _ = parse_segment::<LayoutFile>(content);
    let _ = parse_segment::<ConnectionsFile>(content);
}

pub(super) fn schema_version_quarantine_reason(value: &serde_json::Value) -> Result<(), String> {
    match value
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
    {
        Some(version) if version == u64::from(SCHEMA_VERSION) => Ok(()),
        Some(version) => Err(format!("unsupported-schema-{version}")),
        None => Err("missing-schema-version".to_string()),
    }
}

async fn quarantine_config_file(path: &Path, reason: &str) {
    let path_hash = crate::observability::path_hash(path);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let corrupt_path = path.with_file_name(format!(
        "{}.corrupt-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("config.json"),
        ts
    ));
    match tokio::fs::rename(path, &corrupt_path).await {
        Ok(()) => {
            cleanup_corrupt_siblings(path).await;
            tracing::warn!(
                path_hash,
                corrupt_path_hash = crate::observability::path_hash(&corrupt_path),
                reason,
                "quarantined unreadable config file"
            );
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(
                path_hash,
                corrupt_path_hash = crate::observability::path_hash(&corrupt_path),
                reason,
                "failed to quarantine unreadable config file: {error}"
            );
        }
    }
}

async fn cleanup_corrupt_siblings(path: &Path) {
    let Some(parent) = path.parent() else {
        return;
    };
    let Some(base_name) = path.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let prefix = format!("{base_name}.corrupt-");
    let Ok(mut dir) = tokio::fs::read_dir(parent).await else {
        return;
    };

    let mut corrupt_files = Vec::new();
    while let Ok(Some(entry)) = dir.next_entry().await {
        let file_name = entry.file_name().to_string_lossy().to_string();
        if !file_name.starts_with(&prefix) {
            continue;
        }
        let path = entry.path();
        let metadata_sort_key = async {
            let metadata = entry.metadata().await.ok()?;
            let modified = metadata.modified().ok()?;
            let duration = modified.duration_since(UNIX_EPOCH).ok()?;
            Some(duration.as_secs())
        }
        .await;
        let sort_key = corrupt_sort_key(&file_name).or(metadata_sort_key);
        corrupt_files.push((sort_key.unwrap_or(0), path));
    }

    corrupt_files.sort_by(|lhs, rhs| rhs.0.cmp(&lhs.0).then_with(|| rhs.1.cmp(&lhs.1)));
    for (_, path) in corrupt_files.into_iter().skip(3) {
        let _ = tokio::fs::remove_file(path).await;
    }
}

fn corrupt_sort_key(file_name: &str) -> Option<u64> {
    file_name.rsplit_once(".corrupt-")?.1.parse().ok()
}

#[tracing::instrument(name = "config.save", skip_all)]
pub async fn save_config(config: LayoutConfig) -> Result<(), String> {
    let dir = config_dir().ok_or("configuration directory is unavailable")?;
    tokio::spawn(async move { save_config_at(&dir, config, &OsCredentialStore).await })
        .await
        .map_err(|_| "configuration save task failed")?
}

async fn save_config_at(
    dir: &Path,
    config: LayoutConfig,
    store: &dyn CredentialStore,
) -> Result<(), String> {
    let _lock = lock_config(dir).await?;
    let path = dir.join(CONNECTIONS_FILE_NAME);
    let mut connections = read_connections_for_update(&path).await?;
    // Connections have dedicated locked mutations; a layout snapshot may be stale.

    let settings = SettingsFile {
        schema_version: SCHEMA_VERSION,
        show_hidden_files: config.show_hidden_files,
        cache_encryption_policy: config.cache_encryption_policy,
        thumbnail_cache_limit_bytes: config.thumbnail_cache_limit_bytes,
        memory_budget_limit_bytes: config.memory_budget_limit_bytes,
        map_tile_fetch_enabled: config.map_tile_fetch_enabled,
        theme: config.theme,
        locale: config.locale,
        shortcut_overrides: config.shortcut_overrides,
        remote_copy_undo_enabled: config.remote_copy_undo_enabled,
        notification_timeout_secs: config.notification_timeout_secs,
        pdf_text_search: config.pdf_text_search,
        batch_rename_max_padding: config.batch_rename_max_padding,
        direct_thumbnail: config.direct_thumbnail,
    };
    let layout = LayoutFile {
        schema_version: SCHEMA_VERSION,
        sidebar_width: config.sidebar_width,
        right_panel_width: config.right_panel_width,
        preview_panel_height: config.preview_panel_height,
        window_width: config.window_width,
        window_height: config.window_height,
        window_x: config.window_x,
        window_y: config.window_y,
        preview_position: config.preview_position,
        dual_pane_enabled: config.dual_pane_enabled,
        pane_split_ratio: config.pane_split_ratio,
        sidebar_visible: config.sidebar_visible,
        preview_panel_visible: config.preview_panel_visible,
        properties_panel_visible: config.properties_panel_visible,
        list_columns: config.list_columns,
        secondary_list_columns: config.secondary_list_columns,
        properties_split_ratio: config.properties_split_ratio,
        properties_position: config.properties_position,
        sidebar_groups: config.sidebar_groups,
        tabs: config.tabs,
    };
    atomic_write_json(&dir.join(SETTINGS_FILE_NAME), &settings).await?;
    atomic_write_json(&dir.join(LAYOUT_FILE_NAME), &layout).await?;
    retry_pending_sftp_deletions(&path, &mut connections, store).await;
    Ok(())
}

/// Removes one saved location. Credential cleanup is journaled when the store is unavailable.
/// Returns whether the identifier matched an existing location.
#[tracing::instrument(name = "config.remove_sftp_location", skip_all)]
pub async fn remove_sftp_location(id: String) -> Result<bool, String> {
    let dir = config_dir().ok_or("configuration directory is unavailable")?;
    tokio::spawn(async move { remove_sftp_location_at(&dir, &id, &OsCredentialStore).await })
        .await
        .map_err(|_| "saved SFTP location removal task failed")?
}

/// Saves or replaces one location without changing mount mappings or other settings. A supplied
/// secret gets a fresh reference; without one, the location can only retain its existing reference
/// or use an auth method that needs none. Use the returned location in subsequent config snapshots.
#[tracing::instrument(name = "config.save_sftp_location", skip_all)]
pub async fn save_sftp_location(
    location: SavedSftpLocation,
    secret: Option<String>,
) -> Result<SavedSftpLocation, String> {
    let dir = config_dir().ok_or("configuration directory is unavailable")?;
    // A caller cancellation must not release the lock while a blocking keyring write is running.
    tokio::spawn(
        async move { save_sftp_location_at(&dir, location, secret, &OsCredentialStore).await },
    )
    .await
    .map_err(|_| "saved SFTP location save task failed")?
}

async fn save_sftp_location_at(
    dir: &Path,
    mut location: SavedSftpLocation,
    secret: Option<String>,
    store: &dyn CredentialStore,
) -> Result<SavedSftpLocation, String> {
    let _lock = lock_config(dir).await?;
    let path = dir.join(CONNECTIONS_FILE_NAME);
    let previous = read_connections_for_update(&path).await?;
    let new_credential = if let Some(secret) = secret {
        if secret.is_empty() {
            return Err("saved SFTP credential must not be empty".into());
        }
        let reference = fresh_reference()?;
        location.credential_ref = Some(reference.clone());
        Some((reference, secret))
    } else {
        None
    };
    let mut updated = previous.clone();
    let locations = &mut updated.saved_sftp_locations;
    let old = locations.iter_mut().find(|saved| saved.id == location.id);
    if new_credential.is_none()
        && location.credential_ref.is_some()
        && !old.as_ref().is_some_and(|saved| {
            saved.credential_ref == location.credential_ref
                && saved.same_credential_binding(&location)
        })
    {
        return Err("saved SFTP credential must be stored before use".into());
    }
    if let Some(saved) = old {
        *saved = location.clone();
    } else {
        locations.push(location.clone());
    }
    validate_saved_sftp_locations(locations)?;
    commit_update(&path, previous, &mut updated, new_credential, store).await?;
    Ok(location)
}

fn fresh_reference() -> Result<String, String> {
    let mut random = [0; 16];
    getrandom::fill(&mut random).map_err(|_| "could not generate a credential reference")?;
    Ok(format!("{:032x}", u128::from_be_bytes(random)))
}

fn active_credentials(file: &ConnectionsFile) -> HashSet<String> {
    file.saved_sftp_locations
        .iter()
        .filter_map(|location| location.credential_ref.clone())
        .chain(
            file.remote_transport_mappings
                .iter()
                .filter_map(|mapping| Some(format!("ssh:{}", mapping.ssh_secret_ref.as_ref()?))),
        )
        .collect()
}

async fn commit_update(
    path: &Path,
    mut previous: ConnectionsFile,
    updated: &mut ConnectionsFile,
    new_credential: Option<(String, String)>,
    store: &dyn CredentialStore,
) -> Result<(), String> {
    let active = active_credentials(&previous);
    updated
        .pending_sftp_credential_deletions
        .extend(active.difference(&active_credentials(updated)).cloned());
    if let Some((reference, secret)) = new_credential {
        // Journal before touching the keyring; a failed store or commit leaves the
        // previous binding intact and the uncommitted key owned by cleanup.
        if active.contains(&reference)
            || !previous
                .pending_sftp_credential_deletions
                .insert(reference.clone())
        {
            return Err("credential reference is already in use".into());
        }
        write_connections(path, &mut previous).await?;
        store
            .store(&reference, secret)
            .await
            .map_err(|error| error.to_string())?;
    }
    write_connections(path, updated).await?;
    retry_pending_sftp_deletions(path, updated, store).await;
    Ok(())
}

async fn remove_sftp_location_at(
    dir: &Path,
    id: &str,
    store: &dyn CredentialStore,
) -> Result<bool, String> {
    let _lock = lock_config(dir).await?;
    let path = dir.join(CONNECTIONS_FILE_NAME);
    let previous = read_connections_for_update(&path).await?;
    let mut connections = previous.clone();
    let locations = &mut connections.saved_sftp_locations;
    let original_len = locations.len();
    locations.retain(|location| location.id != id);
    let removed = locations.len() != original_len;
    commit_update(&path, previous, &mut connections, None, store).await?;
    Ok(removed)
}

async fn read_connections_for_update(path: &Path) -> Result<ConnectionsFile, String> {
    match tokio::fs::read_to_string(path).await {
        Ok(content) => {
            parse_segment(&content).map_err(|_| "invalid connections configuration".into())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(ConnectionsFile::default()),
        Err(_) => Err("could not read connections configuration".into()),
    }
}

async fn write_connections(path: &Path, connections: &mut ConnectionsFile) -> Result<(), String> {
    connections.schema_version = SCHEMA_VERSION;
    atomic_write_json(path, connections)
        .await
        .map_err(|_| "could not write connections configuration".into())
}

async fn retry_pending_sftp_deletions(
    path: &Path,
    connections: &mut ConnectionsFile,
    store: &dyn CredentialStore,
) {
    if connections.pending_sftp_credential_deletions.is_empty() {
        return;
    }
    let active = active_credentials(connections);
    let pending = std::mem::take(&mut connections.pending_sftp_credential_deletions);
    let before = pending.len();
    for reference in pending {
        // A malformed or manually edited file must not cause deletion of a live key.
        if active.contains(reference.as_str()) {
            continue;
        }
        match store.delete(&reference).await {
            Ok(()) | Err(SftpCredentialError::NotFound) => continue,
            Err(error) => tracing::warn!("saved SFTP credential deletion deferred: {error}"),
        }
        connections
            .pending_sftp_credential_deletions
            .insert(reference);
    }
    if before != connections.pending_sftp_credential_deletions.len()
        && write_connections(path, connections).await.is_err()
    {
        // The on-disk entries still own their cleanup. A later NotFound counts as success.
        tracing::warn!("could not record saved SFTP credential deletions");
    }
}

pub(crate) enum MappingChange {
    Save {
        mapping: RemoteTransportMapping,
        unchanged_secret: bool,
    },
    Remove(String),
    Toggle(RemoteTransportMapping),
    Detect(Vec<RemoteTransportMapping>),
}

impl MappingChange {
    pub(crate) fn save(
        mapping: RemoteTransportMapping,
        current: &[RemoteTransportMapping],
    ) -> Self {
        // An empty field after a keyring failure is not a request to erase a key.
        let unchanged_secret = current
            .iter()
            .any(|old| old.id == mapping.id && old.ssh_password == mapping.ssh_password);
        Self::Save {
            mapping,
            unchanged_secret,
        }
    }
}

pub type LoadedMappings = (
    Vec<RemoteTransportMapping>,
    Vec<RemoteTransportSecretWarning>,
);

pub(crate) async fn change_mapping(change: MappingChange) -> Result<LoadedMappings, String> {
    let dir = config_dir().ok_or("configuration directory is unavailable")?;
    tokio::spawn(async move { change_mapping_at(&dir, change, &OsCredentialStore).await })
        .await
        .map_err(|_| "mapping save task failed")?
}

async fn change_mapping_at(
    dir: &Path,
    change: MappingChange,
    store: &dyn CredentialStore,
) -> Result<LoadedMappings, String> {
    let _lock = lock_config(dir).await?;
    let path = dir.join(CONNECTIONS_FILE_NAME);
    let previous = read_connections_for_update(&path).await?;
    let mut updated = previous.clone();
    let mappings = &mut updated.remote_transport_mappings;
    let mut credential = None;
    match change {
        MappingChange::Save {
            mapping,
            unchanged_secret,
        } => {
            mapping.validate().map_err(|error| error.to_string())?;
            let mut file = RemoteTransportMappingFile::from(&mapping);
            let existing = mappings.iter_mut().find(|m| m.id == file.id);
            if let Some(old) = existing.as_ref().filter(|old| {
                unchanged_secret
                    && old.host == file.host
                    && old.ssh_port == file.ssh_port
                    && old.ssh_username == file.ssh_username
                    && old.auth == file.auth
                    && old.ssh_identity_file == file.ssh_identity_file
            }) {
                file.ssh_secret_ref = old.ssh_secret_ref.clone();
            } else if !mapping.ssh_password.is_empty() {
                let reference = fresh_reference()?;
                credential = Some((format!("ssh:{reference}"), mapping.ssh_password));
                file.ssh_secret_ref = Some(reference);
            }
            if let Some(old) = existing {
                *old = file;
            } else {
                mappings.push(file);
            }
        }
        MappingChange::Remove(id) => mappings.retain(|m| m.id != id),
        MappingChange::Toggle(mapping) => {
            let saved = mappings
                .iter_mut()
                .find(|m| m.id == mapping.id)
                .ok_or("mapping no longer exists")?;
            let mut expected = RemoteTransportMappingFile::from(&mapping);
            expected.ssh_secret_ref = saved.ssh_secret_ref.clone();
            if *saved != expected {
                return Err("mapping changed; reload before toggling".into());
            }
            saved.enabled = !saved.enabled;
        }
        MappingChange::Detect(detected) => {
            let mut existing = mappings
                .iter()
                .cloned()
                .map(RemoteTransportMappingFile::into_mapping)
                .collect::<Result<Vec<_>, _>>()?;
            let start = existing.len();
            crate::remote_transport::MappingTable::merge_auto_detected(&mut existing, detected);
            mappings.extend(
                existing[start..]
                    .iter()
                    .map(RemoteTransportMappingFile::from),
            );
        }
    }
    commit_update(&path, previous, &mut updated, credential, store).await?;
    Ok(load_remote_transport_mappings(updated.remote_transport_mappings, store).await)
}

async fn atomic_write_json<T>(path: &Path, value: &T) -> Result<(), String>
where
    T: Serialize,
{
    let Some(parent) = path.parent() else {
        return Err(format!("{} has no parent directory", path.display()));
    };
    let path_hash = crate::observability::path_hash(path);
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|error| error.to_string())?;

    let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    let tmp_path = path.with_extension(format!(
        "{}.tmp",
        path.extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("json")
    ));
    {
        let mut file = tokio::fs::File::create(&tmp_path)
            .await
            .map_err(|error| error.to_string())?;
        file.write_all(&bytes)
            .await
            .map_err(|error| error.to_string())?;
        file.write_all(b"\n")
            .await
            .map_err(|error| error.to_string())?;
        file.sync_all().await.map_err(|error| error.to_string())?;
    }

    rename_replacing(&tmp_path, path).await?;
    sync_parent_dir(parent).await;
    tracing::debug!(
        path_hash,
        bytes = bytes.len(),
        "atomically wrote config segment"
    );
    Ok(())
}

#[cfg(target_os = "windows")]
async fn rename_replacing(tmp_path: &Path, path: &Path) -> Result<(), String> {
    // Windows rename already requests replacement. Never unlink the old configuration first.
    let mut last_error = None;
    for _ in 0..5 {
        match tokio::fs::rename(tmp_path, path).await {
            Ok(()) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    Err(last_error
        .map(|error| error.to_string())
        .unwrap_or_else(|| "rename failed".to_string()))
}

#[cfg(not(target_os = "windows"))]
async fn rename_replacing(tmp_path: &Path, path: &Path) -> Result<(), String> {
    tokio::fs::rename(tmp_path, path)
        .await
        .map_err(|error| error.to_string())
}

#[cfg(unix)]
async fn sync_parent_dir(parent: &Path) {
    if let Ok(dir) = tokio::fs::File::open(parent).await {
        if let Err(error) = dir.sync_all().await {
            tracing::debug!(
                path_hash = crate::observability::path_hash(parent),
                "failed to fsync config directory: {error}"
            );
        }
    }
}

#[cfg(not(unix))]
async fn sync_parent_dir(_parent: &Path) {}

#[cfg(test)]
mod tests;
