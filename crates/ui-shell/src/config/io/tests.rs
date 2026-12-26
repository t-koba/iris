use super::*;
use crate::config::sftp_credentials::load_sftp_credential_with;
use crate::remote_transport::SshAuthKind;
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Mutex as StdMutex;

#[test]
fn corrupt_sort_key_parses_timestamp_suffix() {
    assert_eq!(corrupt_sort_key("settings.json.corrupt-123"), Some(123));
    assert_eq!(corrupt_sort_key("settings.json"), None);
    assert_eq!(corrupt_sort_key("settings.json.corrupt-nope"), None);
}

#[derive(Default)]
struct MemoryStore(StdMutex<MemoryStoreState>);

#[derive(Default)]
struct MemoryStoreState {
    credentials: HashMap<String, String>,
    unavailable: bool,
    fail_after_write: bool,
    fail_deletes: bool,
    delete_attempts: usize,
    fail_commit_path: Option<std::path::PathBuf>,
}

#[async_trait]
impl CredentialStore for MemoryStore {
    async fn store(&self, reference: &str, secret: String) -> Result<(), SftpCredentialError> {
        let mut state = self.0.lock().unwrap();
        if state.unavailable {
            return Err(SftpCredentialError::Unavailable);
        }
        state.credentials.insert(reference.into(), secret);
        let fail_after_write = state.fail_after_write;
        let fail_commit_path = state.fail_commit_path.take();
        drop(state);
        if let Some(path) = fail_commit_path {
            std::fs::create_dir(path).map_err(|_| SftpCredentialError::OperationFailed)?;
        }
        if fail_after_write {
            return Err(SftpCredentialError::OperationFailed);
        }
        Ok(())
    }

    async fn load(&self, reference: &str) -> Result<String, SftpCredentialError> {
        let state = self.0.lock().unwrap();
        if state.unavailable {
            return Err(SftpCredentialError::Unavailable);
        }
        state
            .credentials
            .get(reference)
            .cloned()
            .ok_or(SftpCredentialError::NotFound)
    }

    async fn delete(&self, reference: &str) -> Result<(), SftpCredentialError> {
        let mut state = self.0.lock().unwrap();
        state.delete_attempts += 1;
        if state.unavailable || state.fail_deletes {
            return Err(SftpCredentialError::Unavailable);
        }
        state
            .credentials
            .remove(reference)
            .map(drop)
            .ok_or(SftpCredentialError::NotFound)
    }
}

fn password_location() -> SavedSftpLocation {
    SavedSftpLocation {
        id: "backup".into(),
        host: "backup.example.test".into(),
        port: 22,
        username: "example".into(),
        base_path: "/images".into(),
        auth: SshAuthKind::Password,
        identity_file: String::new(),
        credential_ref: None,
    }
}

async fn connections(dir: &Path) -> ConnectionsFile {
    read_connections_for_update(&dir.join(CONNECTIONS_FILE_NAME))
        .await
        .unwrap()
}

#[tokio::test]
async fn sftp_credential_round_trip_preserves_mount_mappings() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::default();
    let mut mapping = RemoteTransportMapping::new_user_defined();
    mapping.host = "mount.example.test".into();
    mapping.remote_base_path = "/files".into();
    mapping.local_mount_path = dir.path().to_string_lossy().into_owned();
    mapping.auth = SshAuthKind::DefaultKey;
    mapping.ssh_password = "synthetic-old".into();
    change_mapping_at(
        dir.path(),
        MappingChange::save(mapping.clone(), &[]),
        &store,
    )
    .await
    .unwrap();
    let secret = "synthetic-password";
    let saved = save_sftp_location_at(dir.path(), password_location(), Some(secret.into()), &store)
        .await
        .unwrap();
    let loaded = load_config_at(Some(dir.path()), &store).await;
    assert_eq!(loaded.saved_sftp_locations, std::slice::from_ref(&saved));
    assert_eq!(loaded.remote_transport_mappings[0].id, mapping.id);
    assert_eq!(loaded.remote_transport_mappings[0].host, mapping.host);
    assert_eq!(
        load_sftp_credential_with(&saved, &store)
            .await
            .unwrap()
            .as_deref(),
        Some(secret)
    );
    let json = tokio::fs::read_to_string(dir.path().join(CONNECTIONS_FILE_NAME))
        .await
        .unwrap();
    assert!(!json.contains(secret));
    assert!(!json.contains("pending_sftp_credential_deletions"));
    assert!(!json.contains("synthetic-old"));
    let mut replacement = mapping.clone();
    replacement.host = "new.example.test".into();
    replacement.ssh_password = "synthetic-new".into();
    store.0.lock().unwrap().fail_after_write = true;
    assert!(change_mapping_at(
        dir.path(),
        MappingChange::save(replacement.clone(), &loaded.remote_transport_mappings),
        &store
    )
    .await
    .is_err());
    store.0.lock().unwrap().unavailable = true;
    let unavailable = load_config_at(Some(dir.path()), &store).await;
    assert_eq!(unavailable.remote_transport_secret_warnings.len(), 1);
    let mut edit = unavailable.remote_transport_mappings[0].clone();
    edit.notes = "edited offline".into();
    change_mapping_at(
        dir.path(),
        MappingChange::save(edit, &unavailable.remote_transport_mappings),
        &store,
    )
    .await
    .unwrap();
    save_config_at(dir.path(), unavailable, &store)
        .await
        .unwrap();
    {
        let mut state = store.0.lock().unwrap();
        state.unavailable = false;
        state.fail_after_write = false;
    }
    let recovered = load_config_at(Some(dir.path()), &store).await;
    assert_eq!(
        recovered.remote_transport_mappings[0].notes,
        "edited offline"
    );
    assert_eq!(recovered.remote_transport_mappings[0].host, mapping.host);
    assert_eq!(
        recovered.remote_transport_mappings[0].ssh_password,
        mapping.ssh_password
    );
    let (updated, _) = change_mapping_at(
        dir.path(),
        MappingChange::save(replacement, &recovered.remote_transport_mappings),
        &store,
    )
    .await
    .unwrap();
    assert_eq!(updated[0].ssh_password, "synthetic-new");
    let mut cleared = updated[0].clone();
    cleared.ssh_password.clear();
    let (without_passphrase, _) =
        change_mapping_at(dir.path(), MappingChange::save(cleared, &updated), &store)
            .await
            .unwrap();
    assert!(without_passphrase[0].ssh_password.is_empty());
    change_mapping_at(dir.path(), MappingChange::Remove(mapping.id), &store)
        .await
        .unwrap();
    assert_eq!(store.0.lock().unwrap().credentials.len(), 1);
    assert!(load_sftp_credential_with(&saved, &store)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn stale_layout_save_cannot_remove_a_new_sftp_location_or_credential() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::default();
    let mut stale_layout = LayoutConfig::default();
    let saved = save_sftp_location_at(
        dir.path(),
        password_location(),
        Some("synthetic-password".into()),
        &store,
    )
    .await
    .unwrap();
    stale_layout.show_hidden_files = true;

    save_config_at(dir.path(), stale_layout, &store)
        .await
        .unwrap();

    assert_eq!(
        connections(dir.path()).await.saved_sftp_locations,
        std::slice::from_ref(&saved)
    );
    assert_eq!(
        load_sftp_credential_with(&saved, &store)
            .await
            .unwrap()
            .as_deref(),
        Some("synthetic-password")
    );
    assert!(
        load_config_at(Some(dir.path()), &store)
            .await
            .show_hidden_files
    );
}

#[tokio::test]
async fn missing_and_unavailable_credentials_do_not_drop_locations_or_block_config_save() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::default();
    let saved = save_sftp_location_at(
        dir.path(),
        password_location(),
        Some("synthetic-password".into()),
        &store,
    )
    .await
    .unwrap();
    store.0.lock().unwrap().credentials.clear();
    for (unavailable, expected) in [
        (false, SftpCredentialError::NotFound),
        (true, SftpCredentialError::Unavailable),
    ] {
        store.0.lock().unwrap().unavailable = unavailable;
        let mut config = load_config_at(Some(dir.path()), &store).await;
        assert_eq!(config.saved_sftp_locations, std::slice::from_ref(&saved));
        assert_eq!(
            load_sftp_credential_with(&saved, &store).await,
            Err(expected)
        );
        config.show_hidden_files = true;
        save_config_at(dir.path(), config, &store).await.unwrap();
        assert!(
            load_config_at(Some(dir.path()), &store)
                .await
                .show_hidden_files
        );
        assert_eq!(
            connections(dir.path()).await.saved_sftp_locations,
            std::slice::from_ref(&saved)
        );
    }
}

#[tokio::test]
async fn failed_credential_update_keeps_previous_data_and_owns_uncommitted_key() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::default();
    let saved = save_sftp_location_at(
        dir.path(),
        password_location(),
        Some("synthetic-old".into()),
        &store,
    )
    .await
    .unwrap();
    let mut updated = saved.clone();
    updated.base_path = "/different".into();
    store.0.lock().unwrap().fail_after_write = true;
    assert_eq!(
        save_sftp_location_at(dir.path(), updated, Some("synthetic-new".into()), &store)
            .await
            .unwrap_err(),
        "SFTP credential store operation failed"
    );
    let file = connections(dir.path()).await;
    assert_eq!(file.saved_sftp_locations, std::slice::from_ref(&saved));
    assert_eq!(file.pending_sftp_credential_deletions.len(), 1);
    assert!(!file
        .pending_sftp_credential_deletions
        .contains(saved.credential_ref.as_ref().unwrap()));
    assert_eq!(store.0.lock().unwrap().credentials.len(), 2);
    let config = load_config_at(Some(dir.path()), &store).await;
    assert_eq!(config.saved_sftp_locations, std::slice::from_ref(&saved));
    assert!(connections(dir.path())
        .await
        .pending_sftp_credential_deletions
        .is_empty());
    assert_eq!(store.0.lock().unwrap().credentials.len(), 1);
    assert_eq!(
        load_sftp_credential_with(&saved, &store)
            .await
            .unwrap()
            .as_deref(),
        Some("synthetic-old")
    );
}

#[tokio::test]
async fn changed_and_removed_refs_retry_cleanup_on_save_and_load() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::default();
    let old = save_sftp_location_at(
        dir.path(),
        password_location(),
        Some("synthetic-old".into()),
        &store,
    )
    .await
    .unwrap();
    store.0.lock().unwrap().fail_deletes = true;
    let saved = save_sftp_location_at(
        dir.path(),
        old.clone(),
        Some("synthetic-new".into()),
        &store,
    )
    .await
    .unwrap();
    let file = connections(dir.path()).await;
    assert_eq!(file.saved_sftp_locations, std::slice::from_ref(&saved));
    assert_eq!(
        file.pending_sftp_credential_deletions,
        [old.credential_ref.clone().unwrap()].into()
    );
    let config = load_config_at(Some(dir.path()), &store).await;
    assert_eq!(store.0.lock().unwrap().delete_attempts, 2);
    assert!(remove_sftp_location_at(dir.path(), &saved.id, &store)
        .await
        .unwrap());
    let file = connections(dir.path()).await;
    assert!(file.saved_sftp_locations.is_empty());
    assert_eq!(file.pending_sftp_credential_deletions.len(), 2);
    // One key is already absent; deleting it returns NotFound and must clear its journal entry.
    {
        let mut state = store.0.lock().unwrap();
        state
            .credentials
            .remove(old.credential_ref.as_deref().unwrap());
        state.fail_deletes = false;
    }
    save_config_at(dir.path(), config, &store).await.unwrap();
    let file = connections(dir.path()).await;
    assert!(file.saved_sftp_locations.is_empty());
    assert!(file.pending_sftp_credential_deletions.is_empty());
    assert!(store.0.lock().unwrap().credentials.is_empty());
}

#[tokio::test]
async fn active_references_are_removed_from_cleanup_without_deleting_their_secret() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::default();
    let saved = save_sftp_location_at(
        dir.path(),
        password_location(),
        Some("synthetic-secret".into()),
        &store,
    )
    .await
    .unwrap();
    let mut file = connections(dir.path()).await;
    file.pending_sftp_credential_deletions
        .insert(saved.credential_ref.clone().unwrap());
    write_connections(&dir.path().join(CONNECTIONS_FILE_NAME), &mut file)
        .await
        .unwrap();

    let loaded = load_config_at(Some(dir.path()), &store).await;
    assert_eq!(loaded.saved_sftp_locations, std::slice::from_ref(&saved));
    assert!(connections(dir.path())
        .await
        .pending_sftp_credential_deletions
        .is_empty());
    assert_eq!(
        load_sftp_credential_with(&saved, &store)
            .await
            .unwrap()
            .as_deref(),
        Some("synthetic-secret")
    );
}

#[tokio::test]
async fn empty_sftp_secrets_are_rejected_before_any_state_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::default();
    assert_eq!(
        save_sftp_location_at(dir.path(), password_location(), Some(String::new()), &store)
            .await
            .unwrap_err(),
        "saved SFTP credential must not be empty"
    );
    assert!(connections(dir.path())
        .await
        .saved_sftp_locations
        .is_empty());
    assert!(store.0.lock().unwrap().credentials.is_empty());
}

#[tokio::test]
async fn failed_config_commit_keeps_old_location_and_retries_new_key_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::default();
    let old = save_sftp_location_at(
        dir.path(),
        password_location(),
        Some("synthetic-old".into()),
        &store,
    )
    .await
    .unwrap();
    let mut updated = old.clone();
    updated.base_path = "/new-path".into();
    store.0.lock().unwrap().fail_commit_path = Some(dir.path().join("connections.json.tmp"));

    assert_eq!(
        save_sftp_location_at(dir.path(), updated, Some("synthetic-new".into()), &store)
            .await
            .unwrap_err(),
        "could not write connections configuration"
    );
    let file = connections(dir.path()).await;
    assert_eq!(file.saved_sftp_locations, std::slice::from_ref(&old));
    assert_eq!(file.pending_sftp_credential_deletions.len(), 1);
    assert_eq!(store.0.lock().unwrap().credentials.len(), 2);

    std::fs::remove_dir(dir.path().join("connections.json.tmp")).unwrap();
    let recovered = load_config_at(Some(dir.path()), &store).await;
    assert_eq!(recovered.saved_sftp_locations, std::slice::from_ref(&old));
    assert!(connections(dir.path())
        .await
        .pending_sftp_credential_deletions
        .is_empty());
    assert_eq!(store.0.lock().unwrap().credentials.len(), 1);
    assert_eq!(
        load_sftp_credential_with(&old, &store)
            .await
            .unwrap()
            .as_deref(),
        Some("synthetic-old")
    );
}

#[tokio::test]
async fn saved_sftp_credential_cannot_follow_a_changed_login_identity() {
    for change in ["host", "port", "username"] {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::default();
        let old = save_sftp_location_at(
            dir.path(),
            password_location(),
            Some("synthetic-password".into()),
            &store,
        )
        .await
        .unwrap();
        let mut updated = old.clone();
        match change {
            "host" => updated.host = "other.example.test".into(),
            "port" => updated.port = 2223,
            "username" => updated.username = "other-user".into(),
            _ => unreachable!(),
        }

        assert_eq!(
            save_sftp_location_at(dir.path(), updated, None, &store)
                .await
                .unwrap_err(),
            "saved SFTP credential must be stored before use",
            "a stored password cannot follow a changed {change}"
        );
        assert_eq!(
            connections(dir.path()).await.saved_sftp_locations,
            std::slice::from_ref(&old)
        );
        assert_eq!(
            load_sftp_credential_with(&old, &store)
                .await
                .unwrap()
                .as_deref(),
            Some("synthetic-password")
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::default();
    let mut key = password_location();
    key.auth = SshAuthKind::IdentityFile;
    key.identity_file = std::env::current_dir()
        .unwrap()
        .join("first-key")
        .to_string_lossy()
        .into_owned();
    let old = save_sftp_location_at(dir.path(), key, Some("synthetic-passphrase".into()), &store)
        .await
        .unwrap();
    let mut changed_key = old.clone();
    changed_key.identity_file = std::env::current_dir()
        .unwrap()
        .join("second-key")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        save_sftp_location_at(dir.path(), changed_key, None, &store)
            .await
            .unwrap_err(),
        "saved SFTP credential must be stored before use"
    );
    assert_eq!(connections(dir.path()).await.saved_sftp_locations, [old]);
}

#[tokio::test]
async fn saved_sftp_credential_survives_a_base_path_only_change() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::default();
    let old = save_sftp_location_at(
        dir.path(),
        password_location(),
        Some("synthetic-password".into()),
        &store,
    )
    .await
    .unwrap();
    let mut updated = old.clone();
    updated.base_path = "/another/path".into();

    let saved = save_sftp_location_at(dir.path(), updated, None, &store)
        .await
        .unwrap();
    assert_eq!(saved.credential_ref, old.credential_ref);
    assert_eq!(
        load_sftp_credential_with(&saved, &store)
            .await
            .unwrap()
            .as_deref(),
        Some("synthetic-password")
    );
}
