use super::*;

#[tokio::test]
async fn webdav_rejects_unsafe_input_before_network_or_persistence() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let guidance = runtime.backend_error_guidance();
    for (url, username, expected) in [
        ("http://dav.invalid/", "user", "HTTPS collection URL"),
        (
            "https://userinfo:secret@dav.invalid/",
            "user",
            "HTTPS collection URL",
        ),
        ("https://dav.invalid/", "invalid:name", "Basic credentials"),
    ] {
        let error = match runtime
            .connect_webdav_account(
                "Work files".into(),
                url.into(),
                WebDavSecret::new(username.into(), "secret".into()),
                Arc::clone(&guidance),
            )
            .await
        {
            Ok(_) => panic!("invalid WebDAV form connected"),
            Err(error) => error,
        };
        assert!(error.contains(expected));
        assert!(!error.contains("secret") && !error.contains("invalid:name"));
    }
    assert!(!runtime.cloud_accounts_path().unwrap().exists());
}

#[tokio::test]
async fn webdav_restores_saved_account_and_retries_credentials_on_access() {
    initialize(Some("en"));
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let saved = serde_json::json!({
        "provider": "webdav",
        "backend_id": "webdav:stable-id",
        "display_name": "Work files",
        "base_url": "https://dav.invalid/team/",
    });
    let config: CloudAccountConfig = serde_json::from_value(saved.clone()).unwrap();
    seed_accounts(&runtime, &[config]);
    let bytes = std::fs::read(runtime.cloud_accounts_path().unwrap()).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
        serde_json::json!([saved])
    );
    let mut configs = runtime.load_cloud_accounts().unwrap();
    let CloudAccountConfig::WebDav {
        backend_id,
        display_name,
        base_url,
    } = configs.pop().unwrap()
    else {
        panic!("wrong provider");
    };
    let backend_id = BackendId(backend_id);
    let calls = Arc::new(AtomicU64::new(0));
    let location =
        runtime.restore_webdav_account(backend_id.clone(), display_name, &base_url, |id, base| {
            let calls = Arc::clone(&calls);
            let load = webdav_credential_loader(&id, move |id| {
                assert_eq!(id, "webdav:stable-id");
                match calls.fetch_add(1, Ordering::Relaxed) {
                    0 | 1 => Err(CredentialError::StoreUnavailable {
                        message: format!("synthetic store locked: {id}"),
                    }),
                    2 => Err(CredentialError::StoreInitializationFailed),
                    3 => Err(CredentialError::InvalidSavedCredential {
                        message: "synthetic credential contents".into(),
                    }),
                    4 => Ok(WebDavSecret::new(
                        "invalid:username".into(),
                        "synthetic".into(),
                    )),
                    5 => Err(CredentialError::NotFound { key: id.into() }),
                    _ => panic!("unexpected credential load"),
                }
            });
            WebDavAdapter::with_credential_loader(id, base, load)
        });
    assert_eq!(location.name, "Work files");
    let root = Path::new(&location.path);
    assert_eq!(root, virtual_root_path(&backend_id));
    let resolved = runtime.resolve_backend(root);
    assert_eq!(resolved.backend_id, backend_id);
    assert_eq!(resolved.root_stable_id, StableId(String::new()));
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    let dir = runtime.object_ref_for_display_path(root, true).unwrap();
    let error = resolved.adapter.list_names(&dir, None).await.unwrap_err();
    assert!(matches!(
        error,
        BackendError::CredentialStoreUnavailable { .. }
    ));
    assert!(!error.to_string().contains(&backend_id.0));
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    let guidance = runtime.backend_error_guidance();
    for (i, message) in [
        "backend-error-credential-store",
        "backend-error-credential-store-initialization",
        "backend-error-credential-repair",
        "backend-error-credential-repair",
        "backend-error-auth",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            runtime
                .read_directory_entries(&location.path, false, None, &guidance)
                .await
                .unwrap_err(),
            tr(message),
        );
        assert_eq!(calls.load(Ordering::Relaxed), i as u64 + 2);
        assert_eq!(runtime.resolve_backend(root).backend_id, backend_id);
    }
}

#[tokio::test]
async fn webdav_restored_listing_discovers_conditional_rename() {
    use super::webdav_loopback::*;

    const MOVE_ALLOWED: &str = "Allow: PROPFIND, MOVE, COPY\r\nAccept-Ranges: bytes\r\n";
    for (options_status, allow, move_status) in [
        (200, MOVE_ALLOWED, Some(201)),
        (200, MOVE_ALLOWED, Some(405)),
        (200, "Allow: PROPFIND\r\n", None),
        (503, MOVE_ALLOWED, None),
    ] {
        let server = Loopback::new().await;
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let loads = Arc::new(AtomicU64::new(0));
        let location = runtime.restore_webdav_account(
            BackendId("webdav:loopback".into()),
            "Test files".into(),
            &format!("{}/team/", server.origin),
            |id, base| {
                let loads = Arc::clone(&loads);
                let load = webdav_credential_loader(&id, move |id| {
                    assert_eq!(id, "webdav:loopback");
                    loads.fetch_add(1, Ordering::Relaxed);
                    Ok(WebDavSecret::new("synthetic".into(), "app-pass".into()))
                });
                let builder = reqwest::Client::builder()
                    .no_proxy()
                    .tls_certs_only([reqwest::Certificate::from_pem(TEST_CA).unwrap()]);
                WebDavAdapter::with_credential_loader_for_test(id, base, load, builder)
            },
        );
        let adapter = runtime.resolve_backend(Path::new(&location.path)).adapter;
        assert!(!adapter.capabilities().can_rename);
        assert_eq!(loads.load(Ordering::Relaxed), 0);
        server.assert_idle().await;

        let guidance = runtime.backend_error_guidance();
        let document = xml(&format!(
            "{}{}",
            resource("/team/", COLLECTION),
            resource("/team/old.txt", "<resourcetype/>")
        ));
        let (entries, (mut options, _)) = bounded(
            async {
                runtime
                    .read_directory_entries(&location.path, false, None, &guidance)
                    .await
                    .unwrap()
            },
            async {
                let (mut socket, request) = server.accept("PROPFIND /team/").await;
                assert_eq!(request.header("depth"), Some("1"));
                request.body(&mut socket).await;
                response(&mut socket, 207, "", document.as_bytes()).await;
                server.accept("OPTIONS /team/").await
            },
        )
        .await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "old.txt");
        let rename = || runtime.rename_object(&entries[0].object_ref, "new name.txt", &guidance);
        // The listing is usable while OPTIONS is held, but rename must fail closed.
        assert!(!adapter.capabilities().can_rename);
        let error = tokio::time::timeout(DEADLINE, rename())
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.contains("does not allow rename"));
        server.assert_idle().await;

        response(&mut options, options_status, allow, b"").await;
        if move_status.is_some() {
            wait_for_webdav_rename(adapter.as_ref()).await;
        }
        let caps = adapter.capabilities();
        assert_eq!(caps.can_rename, move_status.is_some());
        assert_eq!(caps.can_server_side_copy, caps.can_rename);
        assert_eq!(caps.can_range_read, caps.can_rename);

        if let Some(status) = move_status {
            bounded(
                async {
                    let result = rename().await;
                    if status == 201 {
                        result.unwrap();
                        let path = Path::new(&location.path).join("new name.txt");
                        assert!(runtime
                            .remote_directory_target(path.to_str().unwrap())
                            .unwrap_err()
                            .contains("Incomplete remote listing"));
                    } else {
                        assert_eq!(result.unwrap_err(), guidance.unsupported);
                        assert!(!adapter.capabilities().can_rename);
                    }
                },
                async {
                    let (mut socket, request) = server.accept("MOVE /team/old.txt").await;
                    let destination = format!("{}/team/new%20name.txt", server.origin);
                    assert_eq!(request.header("destination"), Some(destination.as_str()));
                    assert_eq!(request.header("overwrite"), Some("F"));
                    response(&mut socket, status, "", b"").await;
                },
            )
            .await;
        } else {
            let error = tokio::time::timeout(DEADLINE, rename())
                .await
                .unwrap()
                .unwrap_err();
            assert!(error.contains("does not allow rename"));
        }
        server.assert_idle().await;
        assert_eq!(loads.load(Ordering::Relaxed), 1);
    }
}

async fn wait_for_webdav_rename(adapter: &dyn BackendAdapter) {
    tokio::time::timeout(webdav_loopback::DEADLINE, async {
        while !adapter.capabilities().can_rename {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("OPTIONS did not establish WebDAV rename");
}

fn restore_webdav_loopback(runtime: &AppRuntime, base_url: &str) -> CloudSidebarLocation {
    runtime.restore_webdav_account(
        BackendId("webdav:loopback".into()),
        "Test files".into(),
        base_url,
        |id, base| {
            let load = webdav_credential_loader(&id, |_| {
                Ok(WebDavSecret::new("synthetic".into(), "app-pass".into()))
            });
            let builder = reqwest::Client::builder().no_proxy().tls_certs_only([
                reqwest::Certificate::from_pem(webdav_loopback::TEST_CA).unwrap(),
            ]);
            WebDavAdapter::with_credential_loader_for_test(id, base, load, builder)
        },
    )
}

async fn webdav_transfer_listing(
    runtime: &AppRuntime,
    server: &webdav_loopback::Loopback,
    allow: &str,
) -> (CloudSidebarLocation, ObjectRef) {
    use super::webdav_loopback::*;
    let location = restore_webdav_loopback(runtime, &format!("{}/", server.origin));
    let (entries, ()) = bounded(
        runtime.read_directory_entries(
            &location.path,
            false,
            None,
            &runtime.backend_error_guidance(),
        ),
        async {
            let document = xml(&format!(
                "{}{}{}",
                resource("/", COLLECTION),
                resource("/source.txt", "<resourcetype/>"),
                resource("/taken.txt", "<resourcetype/>"),
            ));
            let (mut socket, request) = server.accept("PROPFIND /").await;
            assert_eq!(request.header("depth"), Some("1"));
            request.body(&mut socket).await;
            response(&mut socket, 207, "", document.as_bytes()).await;
            let (mut socket, _) = server.accept("OPTIONS /").await;
            response(&mut socket, 200, allow, b"").await;
        },
    )
    .await;
    let source = entries
        .unwrap()
        .into_iter()
        .find(|entry| entry.name == "source.txt")
        .unwrap();
    (location, source.object_ref)
}

// Model the name before the mutation. A 412 at the mutation simulates a late arrival.
async fn webdav_preflight_stat(server: &webdav_loopback::Loopback, path: &str, exists: bool) {
    use super::webdav_loopback::*;
    let (mut socket, request) = server.accept(&format!("PROPFIND {path}")).await;
    assert_eq!(request.header("depth"), Some("0"));
    request.body(&mut socket).await;
    if exists {
        let document = xml(&resource(path, "<resourcetype/>"));
        response(&mut socket, 207, "", document.as_bytes()).await;
    } else {
        response(&mut socket, 404, "", b"").await;
    }
}

#[tokio::test]
async fn webdav_transfer_native_skip_and_rename_never_replace_a_destination() {
    use super::webdav_loopback::*;
    use ConflictResolution::{Rename, Skip};

    // Rejected native mutations never alter the source. Move without conditional
    // source removal is refused before trying a COPY fallback.
    for (resolution, requested, target, can_move, is_move, method, unsupported_move) in [
        (Skip, "taken.txt", "", true, true, None, false),
        (
            Skip,
            "new.txt",
            "/new.txt",
            true,
            true,
            Some(("MOVE", 412)),
            false,
        ),
        (
            Rename,
            "taken.txt",
            "/taken%20%281%29.txt",
            true,
            false,
            Some(("COPY", 412)),
            false,
        ),
        (
            Rename,
            "taken.txt",
            "/taken%20%281%29.txt",
            false,
            true,
            None,
            true,
        ),
        (
            Rename,
            "taken.txt",
            "/taken%20%281%29.txt",
            true,
            true,
            Some(("MOVE", 201)),
            false,
        ),
    ] {
        let server = Loopback::new().await;
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(temp.path());
        let allow = if can_move {
            "Allow: PROPFIND, COPY, MOVE\r\n"
        } else {
            "Allow: PROPFIND, COPY\r\n"
        };
        let (location, source) = webdav_transfer_listing(&runtime, &server, allow).await;
        let root = Path::new(&location.path);
        let adapter = runtime.resolve_backend(root).adapter;
        tokio::time::timeout(DEADLINE, async {
            loop {
                let caps = adapter.capabilities();
                if caps.can_server_side_copy && caps.can_rename == can_move {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        let item = PendingFileItem {
            source,
            destination_path: root.join(requested).to_string_lossy().into_owned(),
            installed_path: None,
            undoable: true,
        };
        let id = JobId(9_901_101);
        runtime
            .persist_pending_job(
                &id,
                "WebDAV conflict",
                std::slice::from_ref(&item),
                is_move,
                false,
            )
            .unwrap();

        let (result, ()) = bounded(
            Arc::clone(&runtime).apply_pending_item(id.clone(), 0, item, is_move, resolution, 0),
            async {
                if requested == "taken.txt" {
                    webdav_preflight_stat(&server, "/taken.txt", true).await;
                }
                if !target.is_empty() {
                    webdav_preflight_stat(&server, target, false).await;
                }
                if let Some((method, status)) = method {
                    let (mut socket, request) =
                        server.accept(&format!("{method} /source.txt")).await;
                    let destination = format!("{}{target}", server.origin);
                    assert_eq!(request.header("destination"), Some(destination.as_str()));
                    assert_eq!(request.header("overwrite"), Some("F"));
                    response(&mut socket, status, "", b"").await;
                    if status == 201 {
                        webdav_preflight_stat(&server, target, true).await;
                    }
                }
            },
        )
        .await;
        let state = match method {
            Some((_, 201)) => {
                let outcome = result.unwrap();
                assert!(outcome.applied);
                assert_eq!(
                    outcome.installed_path,
                    Some(root.join("taken (1).txt").to_string_lossy().into_owned())
                );
                TaskState::Completed
            }
            Some(_) => {
                let error = result.unwrap_err();
                assert!(error.message().contains("conflict:"), "{error}");
                TaskState::Failed
            }
            None if unsupported_move => {
                let error = result.unwrap_err();
                assert!(
                    error.message().contains("does not support that operation"),
                    "{error}"
                );
                TaskState::Failed
            }
            None => {
                assert!(!result.unwrap().applied);
                TaskState::Skipped
            }
        };
        assert_eq!(runtime.persisted_task_state(&id, 0), Some(state));
        // No retry with another name, overwrite, or DELETE of the source.
        server.assert_idle().await;
    }
}

#[tokio::test]
async fn webdav_local_moves_fail_closed_and_copies_keep_source_on_late_conflict() {
    use super::webdav_loopback::*;

    for (directory, is_move) in [(false, true), (true, true), (false, false)] {
        let server = Loopback::new().await;
        let temp = tempfile::tempdir().unwrap();
        let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        let (location, _) =
            webdav_transfer_listing(&runtime, &server, "Allow: PROPFIND, PUT, MKCOL\r\n").await;
        let source = temp.path().join("source");
        let contents = if directory {
            std::fs::create_dir(&source).unwrap();
            source.join("child.txt")
        } else {
            source.clone()
        };
        std::fs::write(&contents, b"source content").unwrap();
        let item = PendingFileItem {
            source: ObjectRef {
                display_path: source.to_string_lossy().into_owned(),
                ..runtime.object_ref_for_display_path(&source, false).unwrap()
            },
            destination_path: Path::new(&location.path)
                .join("new")
                .to_string_lossy()
                .into_owned(),
            installed_path: None,
            undoable: true,
        };
        let id = JobId(9_901_102);
        runtime
            .persist_pending_job(
                &id,
                "WebDAV transfer conflict",
                std::slice::from_ref(&item),
                is_move,
                false,
            )
            .unwrap();

        let resolution = ConflictResolution::Skip;
        let (result, ()) = bounded(
            Arc::clone(&runtime).apply_pending_item(id.clone(), 0, item, is_move, resolution, 0),
            async {
                webdav_preflight_stat(&server, "/new", false).await;
                if is_move {
                    server.assert_idle().await;
                } else {
                    let (mut socket, request) = server.accept("PUT /new").await;
                    assert_eq!(request.header("if-none-match"), Some("*"));
                    assert_eq!(request.body(&mut socket).await, b"source content");
                    response(&mut socket, 412, "", b"").await;
                }
            },
        )
        .await;
        let error = result.unwrap_err();
        assert!(
            if is_move {
                error.message().contains("does not support")
                    || error.message().contains("cannot safely remove this source")
            } else {
                error.message().contains("conflict:")
            },
            "{error}"
        );
        assert_eq!(
            runtime.persisted_task_state(&id, 0),
            Some(TaskState::Failed)
        );
        assert_eq!(std::fs::read(&contents).unwrap(), b"source content");
        server.assert_idle().await;
    }
}

#[tokio::test]
async fn webdav_uncached_upload_preserves_listed_parent_wire_path() {
    use super::webdav_loopback::*;

    let server = Loopback::new().await;
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let location = restore_webdav_loopback(&runtime, &format!("{}/", server.origin));
    let root = Path::new(&location.path);
    let adapter = runtime.resolve_backend(root).adapter;
    let guidance = runtime.backend_error_guidance();
    let mut stored = Vec::new();

    let cases = [
        (
            "",
            "/",
            "team:files",
            "/team:files/",
            "report.txt",
            "/team:files/report.txt",
        ),
        (
            "team:files",
            "/team:files/",
            "drafts %2F ready",
            "/team:files/drafts%20%252F%20ready/",
            "100% report.txt",
            "/team:files/drafts%20%252F%20ready/100%25%20report.txt",
        ),
    ];
    for (dir, dir_wire, parent_name, parent_wire, child_name, target) in cases {
        let dir_path = root.join(dir);
        let dir_display = dir_path.to_str().unwrap();
        let parent_path = dir_path.join(parent_name);
        let document = xml(&format!(
            "{}{}",
            resource(dir_wire, COLLECTION),
            resource(parent_wire, COLLECTION),
        ));
        let (entries, ()) = bounded(
            runtime.read_directory_entries(dir_display, false, None, &guidance),
            async {
                let (mut socket, request) = server.accept(&format!("PROPFIND {dir_wire}")).await;
                assert_eq!(request.header("depth"), Some("1"));
                request.body(&mut socket).await;
                response(&mut socket, 207, "", document.as_bytes()).await;
                if dir.is_empty() {
                    let (mut socket, _) = server.accept("OPTIONS /").await;
                    response(&mut socket, 200, "Allow: PROPFIND, PUT\r\n", b"").await;
                }
            },
        )
        .await;
        let entries = entries.unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].is_dir);
        assert_eq!(Path::new(&entries[0].object_ref.display_path), parent_path);
        let parent_id = runtime.stable_id_for_path(&parent_path);
        assert_eq!(parent_id.0, parent_wire.trim_start_matches('/'));

        let (listing, ()) = bounded(
            runtime.read_directory_object(&entries[0].object_ref, false, None, &guidance),
            async {
                let mut contents = resource(parent_wire, COLLECTION);
                if dir.is_empty() {
                    contents.push_str(&resource(cases[1].3, COLLECTION));
                }
                let document = xml(&contents);
                let (mut socket, request) = server.accept(&format!("PROPFIND {parent_wire}")).await;
                assert_eq!(request.header("depth"), Some("1"));
                request.body(&mut socket).await;
                response(&mut socket, 207, "", document.as_bytes()).await;
            },
        )
        .await;
        assert_eq!(listing.unwrap().len(), usize::from(dir.is_empty()));

        let upload = runtime
            .object_ref_for_display_path(&parent_path.join(child_name), false)
            .unwrap();
        assert_eq!(
            upload.display_path,
            [dir, parent_name, child_name]
                .join("/")
                .trim_start_matches('/')
        );
        let (result, ()) = bounded(
            adapter.write_object(
                &upload,
                child_name.as_bytes().to_vec(),
                ConflictResolution::Fail,
            ),
            async {
                let (mut socket, request) = server.accept(&format!("PUT {target}")).await;
                assert_eq!(request.header("if-none-match"), Some("*"));
                let body = request.body(&mut socket).await;
                stored.push((request.target, body));
                response(&mut socket, 201, "", b"").await;
            },
        )
        .await;
        result.unwrap();
        assert_eq!(upload.parent_stable_id, Some(parent_id));
    }
    assert_eq!(
        stored,
        cases.map(|(_, _, _, _, name, target)| (target.to_owned(), name.as_bytes().to_vec()))
    );
    server.assert_idle().await;
}

#[tokio::test]
async fn webdav_uncached_upload_and_conditional_rename_use_decoded_names() {
    use super::webdav_loopback::*;

    const MOVE_ALLOWED: &str = "Allow: PROPFIND, MOVE\r\n";
    let server = Loopback::new().await;
    let temp = tempfile::tempdir().unwrap();
    let runtime = AppRuntime::initialize_in(temp.path());
    let location = restore_webdav_loopback(&runtime, &format!("{}/team/", server.origin));
    let adapter = runtime.resolve_backend(Path::new(&location.path)).adapter;
    let root = Path::new(&location.path);
    let nested = root.join("nested %");
    let nested_path = nested.join("child dir");
    let guidance = runtime.backend_error_guidance();
    for (path, wire, child) in [
        (root, "/team/", "/team/nested%20%25/"),
        (
            &nested,
            "/team/nested%20%25/",
            "/team/nested%20%25/child%20dir/",
        ),
    ] {
        let (listing, ()) = bounded(
            runtime.read_directory_entries(path.to_str().unwrap(), false, None, &guidance),
            async {
                let document = xml(&format!(
                    "{}{}",
                    resource(wire, COLLECTION),
                    resource(child, COLLECTION)
                ));
                let (mut socket, request) = server.accept(&format!("PROPFIND {wire}")).await;
                assert_eq!(request.header("depth"), Some("1"));
                request.body(&mut socket).await;
                response(&mut socket, 207, "", document.as_bytes()).await;
                if path == root {
                    let (mut socket, _) = server.accept("OPTIONS /team/").await;
                    response(&mut socket, 200, MOVE_ALLOWED, b"").await;
                }
            },
        )
        .await;
        assert_eq!(listing.unwrap().len(), 1);
    }
    let document = xml(&format!(
        "{}{}",
        resource("/team/nested%20%25/child%20dir/", COLLECTION),
        resource(
            "/team/nested%20%25/child%20dir/old%20%25%20source.txt",
            "<resourcetype/>"
        )
    ));
    let (entries, ()) = bounded(
        async {
            runtime
                .read_directory_entries(nested_path.to_str().unwrap(), false, None, &guidance)
                .await
                .unwrap()
        },
        async {
            let (mut socket, request) = server
                .accept("PROPFIND /team/nested%20%25/child%20dir/")
                .await;
            assert_eq!(request.header("depth"), Some("1"));
            request.body(&mut socket).await;
            response(&mut socket, 207, "", document.as_bytes()).await;
        },
    )
    .await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "old % source.txt");
    assert_eq!(
        entries[0].object_ref.key.stable_id.0,
        "nested%20%25/child%20dir/old%20%25%20source.txt"
    );

    let upload_path = nested_path.join("100% report.txt");
    let upload = runtime
        .object_ref_for_display_path(&upload_path, false)
        .unwrap();
    assert_eq!(
        upload.key.stable_id.0,
        "nested%20%25/child%20dir/100%25%20report.txt"
    );
    assert_eq!(upload.display_path, "nested %/child dir/100% report.txt");
    let upload_target = "/team/nested%20%25/child%20dir/100%25%20report.txt";
    let mut stored = std::collections::HashMap::new();
    let (_, ()) = bounded(
        async {
            adapter
                .write_object(
                    &upload,
                    b"synthetic upload".to_vec(),
                    ConflictResolution::Fail,
                )
                .await
                .unwrap()
        },
        async {
            let (mut socket, request) = server.accept(&format!("PUT {upload_target}")).await;
            assert_eq!(request.target, upload_target);
            assert_eq!(request.header("if-none-match"), Some("*"));
            let payload = request.body(&mut socket).await;
            stored.insert(request.target, payload);
            response(&mut socket, 201, "", b"").await;
        },
    )
    .await;
    assert_eq!(
        stored.get(upload_target).map(Vec::as_slice),
        Some(&b"synthetic upload"[..])
    );
    wait_for_webdav_rename(adapter.as_ref()).await;
    let source_target = "/team/nested%20%25/child%20dir/old%20%25%20source.txt";
    let destination_target = "/team/nested%20%25/child%20dir/new%20%25%20destination.txt";
    let source_contents = b"synthetic rename source";
    stored.insert(source_target.to_owned(), source_contents.to_vec());
    let rename = runtime.rename_object(&entries[0].object_ref, "new % destination.txt", &guidance);
    bounded(
        async {
            rename.await.unwrap();
        },
        async {
            let (mut socket, request) = server.accept(&format!("MOVE {source_target}")).await;
            assert_eq!(request.target, source_target);
            let destination = format!("{}{}", server.origin, destination_target);
            assert_eq!(request.header("destination"), Some(destination.as_str()));
            assert_eq!(request.header("overwrite"), Some("F"));
            let stored_source = stored.remove(&request.target).expect("source exists");
            assert!(stored
                .insert(destination_target.to_owned(), stored_source)
                .is_none());
            response(&mut socket, 201, "", b"").await;
        },
    )
    .await;
    let renamed_path = nested_path.join("new % destination.txt");
    assert!(runtime
        .remote_directory_target(renamed_path.to_str().unwrap())
        .unwrap_err()
        .contains("Incomplete remote listing"));
    assert!(!stored.contains_key(source_target));
    assert_eq!(
        stored.get(destination_target).map(Vec::as_slice),
        Some(source_contents.as_slice())
    );
    server.assert_idle().await;
}
