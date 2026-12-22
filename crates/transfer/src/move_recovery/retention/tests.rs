use super::*;
use iris_backends::localfs::{adapter::LocalFsAdapter, stable_id::get_stable_id};
use iris_core_domain::{backend_adapter::BackendAdapter, types::object::ObjectKey};
use std::fs;

// Independently inspect the existing folder; edit only for negative fixtures.
fn fixture_acl(root: &Path, descriptor: &str, set: bool) -> bool {
    let output = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", r#"
                $ErrorActionPreference = 'Stop'
                $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
                $sddl = $env:IRIS_SDDL.Replace('USER', $identity.User.Value)
                if ($sddl.StartsWith('O:BA')) {
                    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
                    if (!$principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
                        if ($env:RUNNER_ENVIRONMENT -eq 'github-hosted') { throw 'Expected enabled Administrators' }
                        exit 77
                    }
                }
                $acl = [Security.AccessControl.DirectorySecurity]::new()
                $acl.SetSecurityDescriptorSddlForm($sddl, 'Owner,Access')
                $path = $env:IRIS_FIXTURE
                if ($env:IRIS_EDIT -eq '1') {
                    [IO.Directory]::SetAccessControl($path, $acl)
                }
                # Ignore only the auto-inherited control bit, not protection or ACE flags.
                $actual = [IO.Directory]::GetAccessControl($path).GetSecurityDescriptorSddlForm('Owner,Access')
                if ($actual.Replace('D:PAI', 'D:P') -ne $acl.GetSecurityDescriptorSddlForm('Owner,Access')) {
                    throw 'Unexpected recovery directory owner or DACL'
                }
            "#])
            .env("IRIS_FIXTURE", root.join(r"nested\saved"))
            .env("IRIS_SDDL", descriptor)
            .env("IRIS_EDIT", if set { "1" } else { "0" })
            .output().unwrap();
    if output.status.code() == Some(77) {
        return false;
    }
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

async fn capture(root: &Path) -> (LocalFsAdapter, BackendId, ObjectRef) {
    let backend = BackendId("local".into());
    let adapter = LocalFsAdapter::new(root.into(), backend.clone());
    let dir = ObjectRef {
        key: ObjectKey {
            backend_id: backend.clone(),
            stable_id: StableId("nested".into()),
        },
        display_path: "nested".into(),
        parent_stable_id: None,
        local_path_is_lossy: false,
        context: None,
    };
    let page = adapter.list_names(&dir, None).await.unwrap();
    let entry = page
        .entries
        .iter()
        .map(iris_core_domain::types::list::ListedEntry::name)
        .find(|n| n.name == "原本")
        .unwrap();
    let object = adapter.pin_move_source(&entry.object_ref).await.unwrap();
    (adapter, backend, object)
}

async fn create(root: &Path) -> std::io::Result<StableId> {
    let (_, backend, object) = capture(root).await;
    require_move_source_pin(&object, &backend)
        .unwrap()
        .with_parent(|parent| RecoverySibling::create_directory(parent, "saved"))
}

async fn setup() -> (tempfile::TempDir, StableId) {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir(temp.path().join("nested")).unwrap();
    fs::write(temp.path().join(r"nested\原本"), b"original").unwrap();
    let id = create(temp.path()).await.unwrap();
    (temp, id)
}

// Negative fixtures also need to inject invalid IDs, ACLs and stores.
fn fixture(store: &Arc<JobStore>, root: &Path, leaf: &str, id: &StableId) -> MoveRetention {
    MoveRetention {
        store: store.clone(),
        backend: BackendId("local".into()),
        parent: get_stable_id(&root.join("nested")).unwrap().0,
        leaf: leaf.into(),
        directory: id.clone(),
    }
}

async fn try_pin(
    store: &Arc<JobStore>,
    root: &Path,
    sibling: &str,
    id: &StableId,
) -> Result<Pending, Refused> {
    let (_, backend, object) = capture(root).await;
    Reservation::prepare(fixture(store, root, sibling, id), &object, &backend)?.take(&object)
}

async fn pin(store: &Arc<JobStore>, root: &Path, id: &StableId) -> Pending {
    try_pin(store, root, "saved", id).await.unwrap()
}

#[tokio::test]
async fn localfs_pinned_move_rejects_invalid_handoff() {
    let (temp, saved) = setup().await;
    let root = temp.path();
    let store = Arc::new(JobStore::open(&root.join("jobs.sqlite")).unwrap());
    let prepare = |object: &ObjectRef, backend: &BackendId| {
        Reservation::prepare(fixture(&store, root, "saved", &saved), object, backend)
    };
    let refused = |object: &ObjectRef, backend: &BackendId| {
        assert!(matches!(prepare(object, backend), Err(Refused::Pin)));
    };
    let (_, backend, object) = capture(root).await;
    let mut foreign = fixture(&store, root, "saved", &saved);
    foreign.backend = BackendId("other".into());
    assert!(matches!(
        Reservation::prepare(foreign, &object, &backend),
        Err(Refused::Pin)
    ));

    let (_, backend, object) = capture(root).await;
    let reservation = prepare(&object, &backend).unwrap();
    let (other, _) = setup().await;
    let (_, _, mut different) = capture(other.path()).await;
    // A matching entry key cannot substitute for the reserved pin.
    different.key = object.key.clone();
    assert!(matches!(reservation.take(&different), Err(Refused::Pin)));
    assert!(require_move_source_pin(&object, &backend)
        .unwrap()
        .is_fully_released());
    let (adapter, backend, object) = capture(root).await;
    let mut wrong = object.clone();
    wrong.key.stable_id = saved.clone();
    refused(&wrong, &backend);
    refused(&object, &BackendId("other".into()));
    adapter.release_move_source_pin(&object).await.unwrap();
    refused(&object, &backend);

    let (_, backend, object) = capture(root).await;
    let pin = require_move_source_pin(&object, &backend).unwrap();
    let provision = |store| MoveRetention::provision(store, &object, &backend, "new");
    assert!(matches!(
        provision(Arc::new(JobStore::open_in_memory().unwrap())),
        Err(Refused::Journal)
    ));
    drop(pin.take_ancestors().unwrap());
    assert!(matches!(provision(store.clone()), Err(Refused::Pin)));
    assert!(!root.join("nested/new").try_exists().unwrap());
    refused(&object, &backend);
    assert!(pin.is_fully_released());

    let (_, backend, object) = capture(root).await;
    let reservation = prepare(&object, &backend).unwrap();
    let pin = require_move_source_pin(&object, &backend).unwrap();
    drop(pin.take_chain().unwrap());
    assert!(matches!(reservation.take(&object), Err(Refused::Pin)));
    assert!(pin.is_fully_released());
    assert!(store.move_recoveries(None, 1).unwrap().is_empty());

    // Preserve all real handles but substitute another native identity.
    use iris_backends::localfs::move_pin::{pinned_context, windows::create_pin};
    let (_, backend, object) = capture(root).await;
    let pin = require_move_source_pin(&object, &backend).unwrap();
    let inconsistent = create_pin(
        object.key.clone(),
        saved.clone(),
        pin.take_ancestors().unwrap(),
        pin.take_chain().unwrap(),
        pin.take_file().unwrap(),
    );
    refused(&pinned_context(&object, inconsistent), &backend);
}

#[tokio::test]
async fn localfs_pinned_move_checks_directory_at_pin_and_retention() {
    let (temp, saved) = setup().await;
    let root = temp.path();
    let store = Arc::new(JobStore::open(&root.join("jobs.sqlite")).unwrap());
    fixture_acl(root, "O:USERD:P(A;OICI;FA;;;USER)", false);
    assert!(create(root).await.is_err());
    fs::create_dir(root.join(r"nested\ordinary")).unwrap();
    assert!(matches!(
        try_pin(
            &store,
            root,
            "ordinary",
            &get_stable_id(&root.join(r"nested\ordinary")).unwrap()
        )
        .await,
        Err(Refused::Pin)
    ));

    // Change only the trustee or only the owner. Keep saved empty
    // until we restore the private descriptor below.
    use std::os::windows::fs::OpenOptionsExt;
    for descriptor in ["O:USERD:P(A;;FA;;;WD)", "O:BAD:P(A;;FA;;;OW)"] {
        if !fixture_acl(root, descriptor, true) {
            continue;
        }
        assert!(create(root).await.is_err());
        assert!(fixture_acl(root, descriptor, false));
        // Match rename_directory: access denial must not explain refusal.
        fs::OpenOptions::new()
            .access_mode(0x8000_0002) // GENERIC_READ | FILE_ADD_FILE
            .share_mode(3) // read and write
            .custom_flags(0x0220_0000) // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
            .open(root.join(r"nested\saved"))
            .unwrap();
        assert!(matches!(
            try_pin(&store, root, "saved", &saved).await,
            Err(Refused::Pin)
        ));
    }
    fixture_acl(root, "O:USERD:P(A;;FA;;;OW)", true);
    let pending = pin(&store, root, &saved).await;
    let intent = pending.intent.clone();

    fixture_acl(root, "O:USERD:P(A;;FA;;;USER)(A;;FR;;;S-1-0-0)", true);
    assert_eq!(pending.retain(), Err(Refused::Rename));
    assert!(matches!(
        try_pin(&store, root, "saved", &saved).await,
        Err(Refused::Pin)
    ));
    let (original, retained) = intent.paths().unwrap();
    assert_eq!(fs::read(original).unwrap(), b"original");
    assert!(!retained.try_exists().unwrap());
    acknowledge(&store, &intent).unwrap();
}

#[tokio::test]
async fn localfs_pinned_move_requires_fresh_durable_ack() {
    let (temp, saved) = setup().await;
    let root = temp.path();
    let db = root.join("jobs.sqlite");
    let store = Arc::new(JobStore::open(&db).unwrap());
    let root_id = get_stable_id(root).unwrap();
    let relative = Path::new(r"nested\原本");
    assert!(matches!(
        try_pin(&store, root, "saved", &root_id).await,
        Err(Refused::Pin)
    ));
    let memory = Arc::new(JobStore::open_in_memory().unwrap());
    assert!(matches!(
        try_pin(&memory, root, "saved", &saved).await,
        Err(Refused::Journal)
    ));
    let pending = pin(&store, root, &saved).await;
    let id = pending.intent.recovery_id.clone();
    pending.record().unwrap();
    assert!(locate(&store, &id).unwrap().is_none());
    assert_eq!(acknowledge(&store, &pending.intent), Err(Refused::Pin));
    drop(pending); // interrupted just after acknowledgement
    drop(store);
    let store = Arc::new(JobStore::open(&db).unwrap());
    assert!(matches!(
        locate(&store, &id).unwrap(),
        Some(HeldLocation::Original(_))
    ));
    let selected = store.move_recovery(&id).unwrap().unwrap();
    let alias = MoveRecovery {
        original_path: MoveRecovery::locator(&root.join(relative)),
        ..selected.clone()
    };
    assert_eq!(acknowledge(&store, &alias), Err(Refused::Journal));
    let next = pin(&store, root, &saved).await;
    assert_ne!(next.intent.recovery_id, id);
    next.record().unwrap();
    assert_eq!(next.retain(), Err(Refused::Journal));
    assert_eq!(store.move_recoveries(None, 3).unwrap().len(), 2);
    acknowledge(&store, &selected).unwrap();
    drop(store);
    let store = JobStore::open(&db).unwrap();
    assert!(store.move_recovery(&id).unwrap().is_none());
    assert_eq!(store.move_recoveries(None, 3).unwrap().len(), 1);
    store.insert_move_recovery(&alias).unwrap();
    assert!(locate(&store, &id).unwrap().is_none());
    assert_eq!(acknowledge(&store, &alias), Err(Refused::Pin));
    assert!(selected_on_disk(&store, &alias));
    // A malformed unused location must also prevent an original pin.
    store.remove_move_recovery(&alias, ()).unwrap();
    let bad = MoveRecovery {
        retained_path: MoveRecovery::locator(&root.join("nested/saved").join(&id)),
        ..selected
    };
    store.insert_move_recovery(&bad).unwrap();
    assert!(locate(&store, &id).unwrap().is_none());
    assert_eq!(acknowledge(&store, &bad), Err(Refused::Pin));
    assert!(selected_on_disk(&store, &bad));
    assert_eq!(fs::read(root.join(r"nested\原本")).unwrap(), b"original");
}

#[tokio::test]
async fn localfs_pinned_move_restore_after_restart() {
    let (temp, saved) = setup().await;
    let root = temp.path();
    let db = root.join("jobs.sqlite");
    use tokio::io::AsyncReadExt;
    let (adapter, backend, object) = capture(root).await;
    let store = Arc::new(JobStore::open(&db).unwrap());
    let prepare =
        || Reservation::prepare(fixture(&store, root, "saved", &saved), &object, &backend);
    let reservation = prepare().unwrap();
    let mut bytes = Vec::new();
    adapter
        .read(&object, None)
        .await
        .unwrap()
        .stream
        .read_to_end(&mut bytes)
        .await
        .unwrap();
    assert_eq!(bytes, b"original");
    use std::os::windows::io::AsRawHandle;
    let handle = require_move_source_pin(&object, &backend)
        .unwrap()
        .with_file(|f| Ok(f.as_raw_handle()))
        .unwrap();
    let pending = reservation.take(&object).unwrap();
    assert_eq!(pending.file.as_raw_handle(), handle);
    assert!(matches!(prepare(), Err(Refused::Pin)));
    adapter.release_move_source_pin(&object).await.unwrap();
    assert!(fs::rename(root.join(r"nested\原本"), root.join("other")).is_err());
    let id = pending.retain().unwrap();
    drop(store);
    let store = JobStore::open(&db).unwrap();
    let selected = store.move_recovery(&id).unwrap().unwrap();
    assert_eq!(
        check_selected(&store, &selected),
        Some(VerifiedLocation::Retained)
    );
    assert!(selected_on_disk(&store, &selected));
    // Same ID, still a valid pin at the retained location, but not
    // the inspected row. Neither selection may follow the other.
    let changed = MoveRecovery {
        original_path: MoveRecovery::locator(
            &selected.paths().unwrap().0.with_file_name("another"),
        ),
        ..selected.clone()
    };
    assert_eq!(check_selected(&store, &changed), None);
    store.remove_move_recovery(&selected, ()).unwrap();
    store.insert_move_recovery(&changed).unwrap();
    assert_eq!(check_selected(&store, &selected), None);
    store.remove_move_recovery(&changed, ()).unwrap();
    store.insert_move_recovery(&selected).unwrap();
    let (original, retained) = selected.paths().unwrap();
    let stream = |path: &Path| {
        let mut name = path.as_os_str().to_owned();
        name.push(":late");
        PathBuf::from(name)
    };
    assert_eq!(acknowledge(&store, &selected), Err(Refused::Pin));
    // Even a matching retained file cannot authorize an alias for
    // the recorded destination.
    store.remove_move_recovery(&selected, ()).unwrap();
    let alias = MoveRecovery {
        original_path: MoveRecovery::locator(&root.join(r"nested\原本")),
        ..selected.clone()
    };
    store.insert_move_recovery(&alias).unwrap();
    assert!(locate(&store, &id).unwrap().is_none());
    assert_eq!(restore(&store, &alias), Err(Refused::Pin));
    assert!(selected_on_disk(&store, &alias));
    store.remove_move_recovery(&alias, ()).unwrap();
    store.insert_move_recovery(&selected).unwrap();
    // A later directory ACL change must not strand an existing file.
    fixture_acl(root, "O:USERD:P(A;;FA;;;USER)(A;;FR;;;S-1-0-0)", true);
    fs::write(stream(&retained), b"extra").unwrap();
    // Preserve the recovery directory and file IDs under a different
    // original parent at the same spelling.
    fs::rename(root.join("nested"), root.join("old")).unwrap();
    fs::create_dir(root.join("nested")).unwrap();
    fs::rename(root.join(r"old\saved"), root.join(r"nested\saved")).unwrap();
    assert_eq!(restore(&store, &selected), Err(Refused::Pin));
    assert!(!original.try_exists().unwrap());
    fs::rename(root.join(r"nested\saved"), root.join(r"old\saved")).unwrap();
    fs::rename(root.join("nested"), root.join("other")).unwrap();
    fs::rename(root.join("old"), root.join("nested")).unwrap();

    fs::write(&original, b"occupied").unwrap();
    assert_eq!(restore(&store, &selected), Err(Refused::Rename));
    assert_eq!(acknowledge(&store, &selected), Err(Refused::Pin));
    assert!(selected_on_disk(&store, &selected));
    assert_eq!(fs::read(&original).unwrap(), b"occupied");
    fs::rename(&original, root.join("occupied")).unwrap();
    store.remove_move_recovery(&selected, ()).unwrap();
    assert_eq!(restore(&store, &selected), Err(Refused::Journal));
    assert_eq!(fs::read(&retained).unwrap(), b"original");
    store.insert_move_recovery(&selected).unwrap();
    restore(&store, &selected).unwrap();
    assert!(!retained.try_exists().unwrap());
    assert!(selected_on_disk(&store, &selected));
    assert!(matches!(
        locate(&store, &id).unwrap(),
        Some(HeldLocation::Original(_))
    ));
    assert_eq!(
        check_selected(&store, &selected),
        Some(VerifiedLocation::Original)
    );
    assert_eq!(restore(&store, &selected), Err(Refused::Pin));
    acknowledge(&store, &selected).unwrap();
    drop(store);
    assert!(JobStore::open(&db)
        .unwrap()
        .move_recovery(&id)
        .unwrap()
        .is_none());
    assert_eq!(fs::read(&original).unwrap(), b"original");
    assert_eq!(fs::read(stream(&original)).unwrap(), b"extra");
}

#[tokio::test]
async fn localfs_pinned_move_retention_collision_and_restart() {
    let (temp, saved) = setup().await;
    let root = temp.path();
    let db = root.join("jobs.sqlite");
    let store = Arc::new(JobStore::open(&db).unwrap());
    let pending = pin(&store, root, &saved).await;
    let collision = pending.intent.clone();
    let (original, occupied) = collision.paths().unwrap();
    fs::write(&occupied, b"occupied").unwrap();
    assert_eq!(pending.retain(), Err(Refused::Rename));
    assert!(
        store
            .move_recovery(&collision.recovery_id)
            .unwrap()
            .as_ref()
            == Some(&collision)
    );
    assert_eq!(fs::read(&occupied).unwrap(), b"occupied");
    assert_eq!(fs::read(&original).unwrap(), b"original");
    assert!(matches!(
        locate(&store, &collision.recovery_id).unwrap(),
        Some(HeldLocation::Original(_))
    ));
    let id = pin(&store, root, &saved).await.retain().unwrap();
    assert!(!original.try_exists().unwrap());
    drop(store);
    fs::write(&original, b"replacement").unwrap();
    let store = JobStore::open(&db).unwrap();
    let intent = store.move_recovery(&id).unwrap().unwrap();
    let (_, retained) = intent.paths().unwrap();
    let proof = locate(&store, &id).unwrap();
    assert!(matches!(proof, Some(HeldLocation::Retained(_))));
    assert!(fs::rename(&retained, root.join("other")).is_err());
    drop(proof);
    assert!(locate(&store, &collision.recovery_id).unwrap().is_none());
    assert!(store.move_recovery(&id).unwrap().as_ref() == Some(&intent));
    store.remove_move_recovery(&intent, ()).unwrap();
    assert!(locate(&store, &id).unwrap().is_none());
    let stale = MoveRecovery {
        source: identity(&File::open(&occupied).unwrap()).unwrap().1,
        ..intent
    };
    store.insert_move_recovery(&stale).unwrap();
    assert!(locate(&store, &id).unwrap().is_none());
    assert_eq!(fs::read(original).unwrap(), b"replacement");
    assert_eq!(fs::read(retained).unwrap(), b"original");
}

#[tokio::test]
async fn localfs_pinned_move_discard_after_restart() {
    let (temp, saved) = setup().await;
    let root = temp.path();
    let db = root.join("jobs.sqlite");
    let store = Arc::new(JobStore::open(&db).unwrap());
    let pending = pin(&store, root, &saved).await;
    let id = pending.intent.recovery_id.clone();
    pending.retain().unwrap();
    let selected = store.move_recovery(&id).unwrap().unwrap();
    let (original, retained) = selected.paths().unwrap();
    assert!(!original.try_exists().unwrap());
    assert_eq!(fs::read(&retained).unwrap(), b"original");
    // Stand-in for the Move copy: discard must never touch it.
    let destination = root.join("destination.bin");
    fs::write(&destination, b"original").unwrap();
    drop(store);
    let store = JobStore::open(&db).unwrap();
    let selected = store.move_recovery(&id).unwrap().unwrap();
    assert_eq!(
        check_selected(&store, &selected),
        Some(VerifiedLocation::Retained)
    );
    assert!(discard_selected(&store, &selected));
    assert!(!retained.try_exists().unwrap());
    assert_eq!(fs::read(&destination).unwrap(), b"original");
    // Finished ownership: the resolved row takes its now-empty
    // sibling with it.
    assert!(!root.join(r"nested\saved").try_exists().unwrap());
    assert!(store.move_recovery(&id).unwrap().is_none());
}

#[tokio::test]
async fn localfs_pinned_move_discard_absent_after_manual_deletion() {
    let (temp, saved) = setup().await;
    let root = temp.path();
    let db = root.join("jobs.sqlite");
    let store = Arc::new(JobStore::open(&db).unwrap());
    let pending = pin(&store, root, &saved).await;
    let id = pending.intent.recovery_id.clone();
    pending.retain().unwrap();
    let selected = store.move_recovery(&id).unwrap().unwrap();
    let (_, retained) = selected.paths().unwrap();
    fs::remove_file(&retained).unwrap();
    // Stand-in for the Move copy: discard must never touch it.
    let destination = root.join("destination.bin");
    fs::write(&destination, b"original").unwrap();
    assert!(discard_selected(&store, &selected));
    assert!(!retained.try_exists().unwrap());
    assert_eq!(fs::read(&destination).unwrap(), b"original");
    assert!(!root.join(r"nested\saved").try_exists().unwrap());
    assert!(store.move_recovery(&id).unwrap().is_none());
}

#[tokio::test]
async fn localfs_pinned_move_discard_preserves_nonempty_sibling() {
    let (temp, saved) = setup().await;
    let root = temp.path();
    let db = root.join("jobs.sqlite");
    let store = Arc::new(JobStore::open(&db).unwrap());
    let pending = pin(&store, root, &saved).await;
    let id = pending.intent.recovery_id.clone();
    pending.retain().unwrap();
    let selected = store.move_recovery(&id).unwrap().unwrap();
    let (_, retained) = selected.paths().unwrap();
    let sibling = retained.parent().unwrap().to_owned();
    fs::write(sibling.join("extra"), b"unrelated").unwrap();
    assert!(discard_selected(&store, &selected));
    // The row and the retained leaf are gone, but a sibling that
    // still contains files is left for the user.
    assert!(!retained.try_exists().unwrap());
    assert!(store.move_recovery(&id).unwrap().is_none());
    assert_eq!(fs::read(sibling.join("extra")).unwrap(), b"unrelated");
    assert!(sibling.is_dir());
}

#[tokio::test]
async fn localfs_pinned_move_discard_preserves_sibling_with_second_row() {
    let (temp, saved) = setup().await;
    let root = temp.path();
    let db = root.join("jobs.sqlite");
    let store = Arc::new(JobStore::open(&db).unwrap());
    let pending = pin(&store, root, &saved).await;
    let id = pending.intent.recovery_id.clone();
    pending.retain().unwrap();
    let selected = store.move_recovery(&id).unwrap().unwrap();
    let (_, retained) = selected.paths().unwrap();
    // A second row still referencing the same sibling pins it:
    // the first discard resolves its own row but leaves the folder.
    // Its retained leaf differs (retained_path is unique) but lives
    // in the same sibling directory.
    // NTFS identities are near-sequential, so source + 1 can
    // collide with a parent identity, which paths() rejects.
    let mut peer_source = selected.source.wrapping_add(1);
    while peer_source == 0
        || peer_source == selected.source
        || peer_source == selected.original_parent
        || peer_source == selected.recovery_parent
    {
        peer_source = peer_source.wrapping_add(1);
    }
    let peer = MoveRecovery {
        recovery_id: format!("{id}-peer"),
        retained_path: iris_platform_integration::staging::encode_path(
            &retained.parent().unwrap().join("peer.bin"),
        ),
        source: peer_source,
        ..selected.clone()
    };
    store.insert_move_recovery(&peer).unwrap();
    assert!(discard_selected(&store, &selected));
    assert!(store.move_recovery(&id).unwrap().is_none());
    assert!(store.move_recovery(&peer.recovery_id).unwrap().is_some());
    assert!(!retained.try_exists().unwrap());
    assert!(root.join(r"nested\saved").is_dir());
    store.remove_move_recovery(&peer, ()).unwrap();
}

#[tokio::test]
async fn localfs_pinned_move_discard_preserves_substituted_file() {
    let (temp, saved) = setup().await;
    let root = temp.path();
    let db = root.join("jobs.sqlite");
    let store = Arc::new(JobStore::open(&db).unwrap());
    let pending = pin(&store, root, &saved).await;
    let id = pending.intent.recovery_id.clone();
    pending.retain().unwrap();
    let selected = store.move_recovery(&id).unwrap().unwrap();
    let (_, retained) = selected.paths().unwrap();
    assert_eq!(fs::read(&retained).unwrap(), b"original");
    fs::remove_file(&retained).unwrap();
    fs::write(&retained, b"substitute").unwrap();
    assert!(!discard_selected(&store, &selected));
    assert_eq!(fs::read(&retained).unwrap(), b"substitute");
    assert!(store.move_recovery(&id).unwrap().as_ref() == Some(&selected));
}
