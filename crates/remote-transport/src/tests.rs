use super::*;

fn mk(local: &str, remote: &str, host: &str) -> RemoteTransportMapping {
    RemoteTransportMapping {
        id: RemoteTransportMapping::new_id(),
        local_mount_path: local.into(),
        host: host.into(),
        ssh_port: 22,
        ssh_username: "user".into(),
        remote_base_path: remote.into(),
        auth: SshAuthKind::Agent,
        ssh_identity_file: String::new(),
        ssh_password: String::new(),
        enabled: true,
        auto_detected: false,
        notes: String::new(),
    }
}

#[test]
fn remote_path_builds_correctly() {
    let m = mk("/Volumes/share", "/data/share/", "host");
    assert_eq!(
        m.remote_path_for(Path::new("/Volumes/share")).unwrap(),
        "/data/share"
    );
    assert_eq!(
        m.remote_path_for(Path::new("/Volumes/share/photos/2024"))
            .unwrap(),
        "/data/share/photos/2024"
    );
    assert!(m.remote_path_for(Path::new("/other")).is_none());
    assert!(m
        .remote_path_for(Path::new("/Volumes/share/../other"))
        .is_none());
}

#[cfg(windows)]
#[test]
fn canonicalized_drive_paths_keep_their_mapped_remote_target() {
    let mapping = mk(r"Z:\share", "/data/share", "host");
    let canonical = Path::new(r"\\?\Z:\share\photos\image.raw");
    let different_drive = Path::new(r"\\?\Y:\share\photos\image.raw");

    assert_eq!(
        MappingTable::lookup_for_local_path(std::slice::from_ref(&mapping), canonical)
            .map(|found| found.host.as_str()),
        Some("host")
    );
    assert_eq!(
        mapping.remote_path_for(canonical).as_deref(),
        Some("/data/share/photos/image.raw")
    );
    assert!(
        MappingTable::lookup_for_local_path(std::slice::from_ref(&mapping), different_drive)
            .is_none()
    );
    assert!(mapping.remote_path_for(different_drive).is_none());
}

#[cfg(windows)]
#[test]
fn canonicalized_unc_paths_match_case_insensitive_mapped_roots() {
    let mapping = mk(r"\\SERVER\SHÄRE", "/data/share", "host");
    let canonical = Path::new(r"\\?\UNC\server\shäre\photos\image.raw");
    let different_server = Path::new(r"\\?\UNC\other\shäre\photos\image.raw");
    let different_share = Path::new(r"\\?\UNC\server\other\photos\image.raw");

    assert_eq!(
        MappingTable::lookup_for_local_path(std::slice::from_ref(&mapping), canonical)
            .map(|found| found.host.as_str()),
        Some("host")
    );
    assert_eq!(
        mapping.remote_path_for(canonical).as_deref(),
        Some("/data/share/photos/image.raw")
    );
    for unrelated in [different_server, different_share] {
        assert!(
            MappingTable::lookup_for_local_path(std::slice::from_ref(&mapping), unrelated)
                .is_none()
        );
        assert!(mapping.remote_path_for(unrelated).is_none());
    }

    let verbatim_root = mk(r"\\?\UNC\server\SHÄRE", "/data/share", "host");
    let ordinary_path = Path::new(r"\\server\shäre\photos\image.raw");
    assert_eq!(
        verbatim_root.remote_path_for(ordinary_path).as_deref(),
        Some("/data/share/photos/image.raw")
    );
}

#[test]
fn only_a_unique_deepest_enabled_mount_selects_a_server() {
    let mut mappings = vec![
        mk("/Volumes/share/a", "/data", "child"),
        mk("/Volumes/share/./", "/mnt", "parent"),
    ];
    let path = Path::new("/Volumes/share/a/file.raw");
    let host = |entries: &[RemoteTransportMapping]| {
        MappingTable::lookup_for_local_path(entries, path).map(|m| m.host.clone())
    };
    assert_eq!(host(&mappings).as_deref(), Some("child"));
    mappings.push(mk("/Volumes/share/a/", "/other", "duplicate"));
    assert_eq!(host(&mappings), None);
    mappings[2].enabled = false;
    assert_eq!(host(&mappings).as_deref(), Some("child"));
    mappings[0].enabled = false;
    assert_eq!(host(&mappings).as_deref(), Some("parent"));
    mappings[1].enabled = false;
    assert_eq!(host(&mappings), None);
}

#[test]
fn merge_preserves_user_edits() {
    let mut existing = vec![mk("/Volumes/share/", "/custom/data", "user-host")];
    let auto = vec![mk("/Volumes/share", "/auto/path", "auto-host")];
    let added = MappingTable::merge_auto_detected(&mut existing, auto);
    assert_eq!(added, 0);
    assert_eq!(existing[0].remote_base_path, "/custom/data");
    assert_eq!(existing[0].host, "user-host");
}

#[test]
fn merge_adds_new_auto_entries() {
    let mut existing = vec![mk("/Volumes/a", "/data/a", "host-a")];
    let auto = vec![
        mk("/Volumes/a", "/x", "x"),
        mk("/Volumes/b", "/data/b", "host-b"),
    ];
    let added = MappingTable::merge_auto_detected(&mut existing, auto);
    assert_eq!(added, 1);
    assert_eq!(existing.len(), 2);
    assert_eq!(existing[1].local_mount_path, "/Volumes/b");
}

#[test]
fn validate_rejects_bad_inputs() {
    let mut m = RemoteTransportMapping::new_user_defined();
    assert!(m.validate().is_err());
    m.local_mount_path = "/Volumes/share".into();
    assert!(m.validate().is_err());
    m.host = "host".into();
    assert!(m.validate().is_err());
    m.remote_base_path = "data/rel".into();
    assert!(m.validate().is_err());
    m.remote_base_path = "/data/share".into();
    assert!(m.validate().is_ok());
}

#[test]
fn identity_file_mode_requires_absolute_path() {
    let mut m = mk("/Volumes/share", "/data/share", "host");
    m.auth = SshAuthKind::IdentityFile;
    assert!(m.validate().is_err());
    m.ssh_identity_file = "id_ed25519".into();
    assert!(m.validate().is_err());
    m.ssh_identity_file = "/Users/test/.ssh/id_ed25519".into();
    assert!(m.validate().is_ok());
}

#[test]
fn password_mode_requires_password() {
    let mut m = mk("/Volumes/share", "/data/share", "host");
    m.auth = SshAuthKind::Password;
    assert!(m.validate().is_err());
    m.ssh_password = "secret".into();
    assert!(m.validate().is_ok());
}

#[test]
fn ssh_auth_availability_is_explicit_per_platform() {
    // Synthetic platform switch: `false` stands in for a build without agent
    // support so the unsupported branch is exercisable on the host without a
    // live agent.
    for auth in SshAuthKind::ALL {
        assert!(
            auth.is_available_on(true),
            "{auth:?} must stay available where the agent is supported"
        );
    }
    assert!(!SshAuthKind::Agent.is_available_on(false));
    for auth in [
        SshAuthKind::DefaultKey,
        SshAuthKind::IdentityFile,
        SshAuthKind::Password,
    ] {
        assert!(
            auth.is_available_on(false),
            "{auth:?} must stay available without agent support"
        );
    }
    assert_eq!(SshAuthKind::available_on(true), SshAuthKind::ALL.as_slice());
    assert_eq!(
        SshAuthKind::available_on(false),
        SshAuthKind::WITHOUT_AGENT.as_slice()
    );
    assert!(!SshAuthKind::available_on(false).contains(&SshAuthKind::Agent));
    // Order is preserved for the remaining methods.
    assert_eq!(SshAuthKind::available_on(false), &SshAuthKind::ALL[1..]);
}

#[cfg(windows)]
#[test]
fn windows_offers_the_openssh_agent_authentication_method() {
    assert!(SshAuthKind::available().contains(&SshAuthKind::Agent));
}
