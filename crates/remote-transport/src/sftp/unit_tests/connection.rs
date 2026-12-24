//! Connection, configuration and pool behaviour.

use super::super::{SftpPlanError, SftpPlanProgress};
use super::prelude::*;
use super::support::*;

#[test]
fn default_private_key_candidates_exclude_rsa() {
    assert_eq!(DEFAULT_KEY_CANDIDATES, ["id_ed25519", "id_ecdsa"]);
}

#[test]
fn remote_parent_handles_root_and_nested_paths() {
    assert_eq!(
        remote_parent("/volume1/data/file.txt"),
        Some("/volume1/data".into())
    );
    assert_eq!(remote_parent("/file.txt"), Some("/".into()));
    assert_eq!(remote_parent("/"), None);
    assert_eq!(remote_parent("relative"), None);
}

#[test]
fn join_remote_path_preserves_root() {
    assert_eq!(join_remote_path("/", "album"), "/album");
    assert_eq!(
        join_remote_path("/volume1/data", "album"),
        "/volume1/data/album"
    );
    assert_eq!(join_remote_path("", "album"), "album");
}

#[test]
fn remote_dir_chain_returns_incremental_directories() {
    assert_eq!(
        remote_dir_chain("/volume1/data/album"),
        vec!["/volume1", "/volume1/data", "/volume1/data/album"]
    );
    assert_eq!(
        remote_dir_chain("relative/data"),
        vec!["relative", "relative/data"]
    );
    assert!(remote_dir_chain("/").is_empty());
    assert!(remote_dir_chain("").is_empty());
}

#[test]
fn remote_dir_create_cache_skips_previously_attempted_segments() {
    let mut cache = RemoteDirCreateCache::default();

    assert_eq!(
        cache.pending_chain("/volume1/data/album"),
        vec!["/volume1", "/volume1/data", "/volume1/data/album"]
    );
    assert_eq!(
        cache.pending_chain("/volume1/data/raw"),
        vec!["/volume1/data/raw"]
    );
    assert!(cache.pending_chain("/volume1/data/album").is_empty());
}

#[test]
fn default_key_candidates_live_under_dot_ssh() {
    let paths = default_private_key_paths();
    for path in paths {
        assert!(path.to_string_lossy().contains(".ssh/"));
    }
}

#[test]
fn ssh_client_config_enables_keepalive_and_nodelay() {
    let config = ssh_client_config();

    assert_eq!(
        config.keepalive_interval,
        Some(Duration::from_secs(KEEPALIVE_SECS))
    );
    assert!(config.nodelay);
    assert_eq!(config.window_size, 2 * 1024 * 1024);
    assert_eq!(config.maximum_packet_size, SFTP_PIPELINE_CHUNK_BYTES as u32);
}

#[test]
fn ssh_client_config_preserves_current_and_legacy_sftp_algorithms() {
    let preferred = ssh_client_config().preferred;

    assert!(preferred.kex.contains(&russh::kex::MLKEM768X25519_SHA256));
    assert!(preferred.kex.contains(&russh::kex::CURVE25519));
    assert!(preferred.kex.contains(&russh::kex::DH_G14_SHA256));
    for legacy_group in [
        russh::kex::DH_G15_SHA512,
        russh::kex::DH_G16_SHA512,
        russh::kex::DH_G17_SHA512,
        russh::kex::DH_G18_SHA512,
    ] {
        assert!(preferred.kex.contains(&legacy_group));
    }
    let fast_group_position = preferred
        .kex
        .iter()
        .position(|algorithm| *algorithm == russh::kex::DH_G14_SHA256)
        .expect("current fast group");
    let legacy_group_position = preferred
        .kex
        .iter()
        .position(|algorithm| *algorithm == russh::kex::DH_G15_SHA512)
        .expect("legacy fallback group");
    assert!(fast_group_position < legacy_group_position);
    assert!(preferred.key.contains(&Algorithm::Ed25519));
    assert!(preferred
        .key
        .iter()
        .any(|algorithm| matches!(algorithm, Algorithm::Ecdsa { .. })));
    assert!(preferred.cipher.contains(&russh::cipher::AES_256_GCM));
    assert!(preferred.cipher.contains(&russh::cipher::AES_256_CTR));
}

#[test]
fn ssh_rekey_rejects_a_changed_server_key() {
    let trusted = russh::keys::PrivateKey::new(
        russh::keys::ssh_key::private::KeypairData::Ed25519(
            russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[0x11; 32]),
        ),
        "trusted-host",
    )
    .expect("trusted host key");
    let changed = russh::keys::PrivateKey::new(
        russh::keys::ssh_key::private::KeypairData::Ed25519(
            russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[0x22; 32]),
        ),
        "changed-host",
    )
    .expect("changed host key");
    let trusted = russh::keys::PublicKeyOrCertificate::from(trusted.public_key().clone());
    let changed = russh::keys::PublicKeyOrCertificate::from(changed.public_key().clone());

    assert!(rekey_server_key_matches(&trusted, &trusted));
    assert!(!rekey_server_key_matches(&changed, &trusted));
}

#[test]
fn pipeline_depth_stays_within_protocol_tuning_bounds() {
    assert_eq!(normalize_pipeline_depth(0), DEFAULT_SFTP_PIPELINE_DEPTH);
    assert_eq!(normalize_pipeline_depth(12), 12);
    assert_eq!(
        normalize_pipeline_depth(usize::MAX),
        MAX_SFTP_PIPELINE_DEPTH
    );
}

#[test]
fn sftp_connection_options_copy_ssh_settings_from_mapping() {
    let mut mapping = mapping_with_auth(SshAuthKind::IdentityFile);
    mapping.ssh_username = " alice ".into();
    let options = SftpConnectionOptions::from(&mapping);

    assert_eq!(options.host, mapping.host);
    assert_eq!(options.port, mapping.ssh_port);
    assert_eq!(options.username, mapping.ssh_username);
    assert_eq!(options.resolved_username().as_deref(), Ok(" alice "));
    assert_eq!(options.auth, mapping.auth);
    assert_eq!(options.identity_file, mapping.ssh_identity_file);
    assert!(options.password == mapping.ssh_password);
}

#[test]
fn sftp_connection_options_default_blank_mapping_username() {
    let mut mapping = mapping_with_auth(SshAuthKind::Agent);
    let expected = std::env::var("USER").or_else(|_| std::env::var("USERNAME"));

    for blank in ["", " \t"] {
        mapping.ssh_username = blank.into();
        let options = SftpConnectionOptions::from(&mapping);
        assert!(options.username.is_empty());
        assert_eq!(
            sftp_pool_key(&options).map(|key| key.username),
            expected
                .clone()
                .map_err(|_| "failed to resolve local SSH username from environment".into())
        );
    }
}

#[test]
fn sftp_connection_debug_redacts_password_and_passphrase() {
    for auth in [SshAuthKind::Password, SshAuthKind::IdentityFile] {
        let mapping = mapping_with_auth(auth);
        let options = SftpConnectionOptions::from(&mapping);
        for output in [format!("{options:?}"), format!("{mapping:?}")] {
            assert!(output.contains("[redacted]"));
            assert!(!output.contains(&mapping.ssh_password));
            assert!(!output.contains(&mapping.ssh_identity_file));
        }
    }
}

#[test]
fn sftp_pool_key_hashes_password_without_storing_secret() {
    let mapping = mapping_with_auth(SshAuthKind::Password);
    let key = sftp_pool_key(&SftpConnectionOptions::from(&mapping)).expect("pool key");

    assert_eq!(key.host, "nas.local");
    assert_eq!(key.port, 2222);
    assert_eq!(key.username, "alice");
    assert_eq!(key.auth, "Password");
    assert_ne!(key.auth_detail, mapping.ssh_password);
    assert_eq!(
        key.auth_detail,
        iris_core_domain::observability::stable_hash(mapping.ssh_password.as_bytes())
    );
    assert!(!key.auth_detail.contains("top-secret"));
}

#[test]
fn sftp_pool_key_includes_identity_file_and_hashed_passphrase() {
    let mapping = mapping_with_auth(SshAuthKind::IdentityFile);
    let key = sftp_pool_key(&SftpConnectionOptions::from(&mapping)).expect("pool key");

    assert_eq!(key.auth, "IdentityFile");
    assert!(key.auth_detail.contains("/Users/alice/.ssh/id_ed25519"));
    assert!(!key.auth_detail.contains("top-secret"));
    assert!(key
        .auth_detail
        .contains(&iris_core_domain::observability::stable_hash(
            mapping.ssh_password.as_bytes()
        )));
}

#[test]
fn pooled_retry_gate_uses_typed_transport_errors() {
    let mut status = memory_ok(7);
    status.status_code = SftpStatusCode::Failure;
    status.error_message = "connection reset".into();
    let cases = [
        (
            true,
            false,
            SftpPlanError::Readiness(SftpError::IO("connection reset".into())),
            true,
        ),
        (
            true,
            false,
            SftpPlanError::Readiness(SftpError::Timeout),
            true,
        ),
        (
            true,
            false,
            SftpPlanError::Readiness(SftpError::Status(status)),
            false,
        ),
        (
            true,
            false,
            SftpPlanError::Readiness(SftpError::UnexpectedPacket),
            false,
        ),
        (
            true,
            true,
            SftpPlanError::Readiness(SftpError::Timeout),
            false,
        ),
        (
            false,
            false,
            SftpPlanError::Readiness(SftpError::IO("connection reset".into())),
            false,
        ),
    ];

    for (reused, entry_started, error, expected) in cases {
        assert_eq!(
            SftpPlanProgress {
                completed: 1,
                entry_started,
            }
            .can_retry(reused, &error),
            expected,
            "reused={reused}, entry_started={entry_started}"
        );
    }
}

#[tokio::test]
async fn pooled_checkout_probe_is_reused_at_first_entry() {
    let mut mapping = mapping_with_auth(SshAuthKind::Password);
    mapping.id = "probe-count-test".into();
    mapping.host = "probe-count-test.invalid".into();
    let options = SftpConnectionOptions::from(&mapping);
    let key = sftp_pool_key(&options).expect("pool key");
    let (transfer_session, server) = memory_sftp_session().await;
    let control_session = memory_control_session(&server).await;
    let mut lease = SftpConnectionLease {
        key,
        connected: Some(ConnectedSftp {
            _handle: None,
            session: control_session,
            transfer_session,
        }),
        reused: false,
        readiness_checked: false,
    };
    lease.return_to_pool();

    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("file");
    tokio::fs::write(&source, b"payload")
        .await
        .expect("write source");
    let plan = SftpTransferPlan {
        mapping,
        direction: SftpTransferDirection::Upload,
        delete_sources: false,
        pipeline_depth: DEFAULT_SFTP_PIPELINE_DEPTH,
        entries: vec![SftpTransferEntry {
            local_path: source,
            remote_path: "/file".into(),
            is_dir: false,
        }],
    };

    execute_sftp_plan(&plan)
        .await
        .expect("pooled transfer should succeed");
    {
        let faults = server.faults.lock().unwrap();
        assert_eq!(faults.probes, 1, "checkout probe serves the first entry");
        assert_eq!(faults.published, ["/file"]);
    }
    assert_eq!(server.files.lock().await.get("/file").unwrap(), b"payload");

    let mut pooled = SftpConnectionLease::checkout(&options, &plan.mapping.id)
        .await
        .expect("take pooled connection for cleanup");
    pooled.close().await;
}

#[tokio::test]
async fn pooled_move_does_not_retry_status_text_or_replay_ambiguous_publish() {
    // The memory server's readiness fault is an SFTP Status packet, not a
    // transport failure, even when its message contains a transport keyword.
    for ambiguous in [false, true] {
        let (transfer, server) = memory_sftp_session().await;
        let control = memory_control_session(&server).await;
        let temp = tempfile::tempdir().expect("tempdir");
        let entries = ["first", "second"].map(|name| SftpTransferEntry {
            local_path: temp.path().join(name),
            remote_path: format!("/{name}"),
            is_dir: false,
        });
        for entry in &entries {
            tokio::fs::write(&entry.local_path, entry.remote_path.as_bytes())
                .await
                .expect("write move source");
        }
        {
            let mut faults = server.faults.lock().unwrap();
            if ambiguous {
                // The second publication committed but its reply is lost.
                faults.fail_publish_reply_for = Some("/second".into());
            } else {
                faults.fail_probe_at = Some(2);
            }
        }
        let plan = SftpTransferPlan {
            mapping: mapping_with_auth(SshAuthKind::Password),
            direction: SftpTransferDirection::Upload,
            delete_sources: true,
            pipeline_depth: DEFAULT_SFTP_PIPELINE_DEPTH,
            entries: entries.to_vec(),
        };
        let key = sftp_pool_key(&SftpConnectionOptions::from(&plan.mapping)).expect("pool key");
        let leases = Arc::new(Mutex::new(VecDeque::from([SftpConnectionLease {
            key,
            connected: Some(ConnectedSftp {
                _handle: None,
                session: control,
                transfer_session: transfer,
            }),
            reused: true,
            readiness_checked: false,
        }])));
        let fresh_calls = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::clone(&fresh_calls);
        let _factory_guard = install_test_lease_factory(move |_options, fresh| {
            calls.lock().unwrap().push(fresh);
            leases
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| "unexpected extra lease checkout".to_string())
        });
        execute_sftp_plan(&plan)
            .await
            .expect_err("status or ambiguous publication failure must surface");
        assert!(entries[1].local_path.exists(), "uncertain source retained");
        assert_eq!(
            *fresh_calls.lock().unwrap(),
            vec![false],
            "server status text and an ambiguous publish do not trigger retry"
        );
        assert!(!entries[0].local_path.exists(), "first move source removed");
        let files = server.files.lock().await;
        assert_eq!(files.get("/first").unwrap(), b"/first");
        assert_eq!(files.contains_key("/second"), ambiguous);
        let faults = server.faults.lock().unwrap();
        assert_eq!(
            faults.published,
            if ambiguous {
                vec!["/first".to_string(), "/second".to_string()]
            } else {
                vec!["/first".to_string()]
            }
        );
        assert_eq!(
            faults.opened.len(),
            if ambiguous { 2 } else { 1 },
            "committed entry must never be replayed"
        );
        assert!(faults
            .opened
            .iter()
            .all(|path| path.starts_with("/.iris-sftp-")));
    }
}
