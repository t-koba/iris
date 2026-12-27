//! Connection, configuration.

use super::prelude::*;
use super::support::*;

#[test]
fn default_private_key_candidates_exclude_rsa() {
    assert_eq!(DEFAULT_KEY_CANDIDATES, ["id_ed25519", "id_ecdsa"]);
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
            options.resolved_username(),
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
fn transfer_window_keeps_eight_mib_in_flight_within_request_cap() {
    assert_eq!(transfer_window(SFTP_READ_CHUNK_BYTES), 64);
    assert_eq!(transfer_window(256 * 1024), 32);
    assert_eq!(transfer_window(TRANSFER_BUDGET_BYTES), 1);
    assert_eq!(transfer_window(TRANSFER_BUDGET_BYTES * 2), 1);
    assert_eq!(transfer_window(0), 64);
}
