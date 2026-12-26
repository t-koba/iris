//! Windows-only staged-write tests.

use super::*;

#[cfg(windows)]
#[tokio::test]
async fn staged_overwrite_preserves_windows_file_identity() {
    let temp = TempDir::new().expect("tempdir");
    let backend_id = BackendId("overwrite-windows-identity-test".into());
    let adapter = LocalFsAdapter::new(temp.path().into(), backend_id.clone());
    let destination = file_ref(&backend_id, "dst.txt");
    let destination_path = temp.path().join("dst.txt");
    std::fs::write(&destination_path, b"original bytes").expect("existing destination");
    let before = get_stable_id(&destination_path).expect("initial file identity");
    adapter
        .write_from_reader(
            &destination,
            Box::pin(std::io::Cursor::new(b"replacement bytes")),
            Some(17),
            ConflictResolution::Overwrite,
        )
        .await
        .expect("staged overwrite");
    assert_eq!(
        get_stable_id(&destination_path).expect("final file identity"),
        before,
        "in-place commit must retain the original NTFS file object and its DACL"
    );
    assert_eq!(
        std::fs::read(&destination_path).expect("contents"),
        b"replacement bytes"
    );
}

#[cfg(windows)]
#[test]
fn windows_staged_dir_and_file_stay_private_while_streaming() {
    use crate::common::windows_staging_audit;

    let temp = TempDir::new().expect("tempdir");
    let dst_path = temp.path().join("dst.txt");
    let reference_path = temp.path().join("reference.txt");
    std::fs::write(&reference_path, b"").expect("direct-parent reference");
    let target = WriteDestination::new_staged(&dst_path).expect("stage");
    assert!(target.path().is_file());
    assert_eq!(
        std::fs::metadata(target.path())
            .expect("staged metadata")
            .len(),
        0,
        "staged file must exist empty before payload"
    );
    // Payload stays private: the file inherits the atomic private directory
    // DACL and never carries the parent DACL while streaming.
    std::fs::write(target.path(), b"partial payload").expect("staged payload");
    let staging_dir = target
        .path()
        .parent()
        .expect("staging parent")
        .to_path_buf();
    let (dir_private, file_private, pre_equal) =
        windows_staging_audit(&staging_dir, target.path(), &reference_path)
            .expect("audit staging DACL");
    assert!(
        dir_private,
        "staging directory must be protected owner-only while streaming: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
    );
    assert!(
        file_private,
        "staged file must stay owner-only while payload is staged: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
    );
    assert!(
        !pre_equal,
        "private staged file must not yet match the direct-parent reference DACL: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
    );
    let names = dir_entry_names(temp.path());
    assert!(
        !names.iter().any(|name| name.starts_with(".iris-sentinel-")),
        "sentinel is only for post-stream finalization, found {names:?}"
    );
    assert!(
        names.iter().any(|name| name.starts_with(".iris-write-")),
        "staging directory must own the in-flight payload, found {names:?}"
    );
}

#[cfg(windows)]
#[test]
fn windows_absent_install_finalizes_through_sentinel_with_parent_acl() {
    // Handle-relative regression for the parent ABA fix: the sentinel is
    // created with `NtCreateFile` bound to the verified parent handle
    // (`RootDirectory`), never via a parent pathname, so an
    // ancestor/path swap during creation cannot redirect the copied DACL.
    // The one-character destination exercises the rename-record ABI minimum.
    use crate::common::windows_staging_audit;

    let temp = TempDir::new().expect("tempdir");
    let reference_path = temp.path().join("reference.txt");
    std::fs::write(&reference_path, b"reference").expect("direct-parent reference");
    let dst_path = temp.path().join("a");
    assert!(!dst_path.exists());
    let target = WriteDestination::new_staged(&dst_path).expect("stage");
    std::fs::write(target.path(), b"payload bytes").expect("staged payload");
    let staging_dir = target
        .path()
        .parent()
        .expect("staging parent")
        .to_path_buf();
    let (dir_private, file_private, pre_equal) =
        windows_staging_audit(&staging_dir, target.path(), &reference_path)
            .expect("pre-install audit");
    assert!(
        dir_private,
        "staging directory must stay private with payload: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
    );
    assert!(
        file_private,
        "staged payload must stay owner-only before install: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
    );
    assert!(
        !pre_equal,
        "private staged payload must not match the parent reference before finalization: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
    );
    let staged_path = target.path().to_path_buf();
    target
        .install(&dst_path, &ConflictResolution::Fail)
        .expect("absent no-replace install");
    assert_eq!(
        std::fs::read(&dst_path).expect("installed contents"),
        b"payload bytes"
    );
    assert!(
        !staged_path.exists(),
        "private staged file must not survive finalization"
    );
    let entries = dir_entry_names(temp.path());
    assert!(
        !entries.iter().any(|name| name.starts_with(".iris-write-")),
        "install must remove its staging directory, found {entries:?}"
    );
    assert!(
        !entries
            .iter()
            .any(|name| name.starts_with(".iris-sentinel-")),
        "install must remove its sentinel, found {entries:?}"
    );
    assert_eq!(
        entries.len(),
        2,
        "install must leave only reference and destination, found {entries:?}"
    );
    let (_, final_private, post_equal) =
        windows_staging_audit(temp.path(), &dst_path, &reference_path).expect("post-install audit");
    assert!(
        post_equal,
        "finalized new file must exactly match the direct-parent reference DACL"
    );
    // The finalized file inherits the parent ACL; it is not a private copy.
    assert!(
        !final_private,
        "finalized parent-ACL file must not stay owner-only"
    );
}

#[cfg(windows)]
#[test]
fn windows_existing_overwrite_stays_in_place_with_private_staging() {
    use crate::common::windows_staging_audit;

    let temp = TempDir::new().expect("tempdir");
    let reference_path = temp.path().join("reference.txt");
    let acl_reference_path = temp.path().join("acl-reference.txt");
    std::fs::write(&reference_path, b"reference").expect("direct-parent reference");
    std::fs::write(&acl_reference_path, b"custom ACL reference").expect("ACL reference");
    let dst_path = temp.path().join("dst.txt");
    std::fs::write(&dst_path, b"original bytes").expect("existing destination");
    let apply_synthetic_dacl = |path: &std::path::Path| {
        for args in [
            vec!["/inheritancelevel:d".to_owned()],
            vec!["/grant".to_owned(), "*S-1-5-4:R".to_owned()],
        ] {
            let output = std::process::Command::new("icacls")
                .arg(path)
                .args(&args)
                .output()
                .expect("run icacls for synthetic DACL");
            assert!(
                output.status.success(),
                "icacls failed to set synthetic protected DACL; stdout: {}; stderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    };
    // Preserve inherited access for the runner, but make both DACLs
    // protected and add the same mapped well-known Interactive SID ACE. The audit
    // helper compares exact ACE bytes and the DACL protection bit.
    apply_synthetic_dacl(&dst_path);
    apply_synthetic_dacl(&acl_reference_path);
    let (_, _, before_matches_parent) =
        windows_staging_audit(temp.path(), &dst_path, &reference_path)
            .expect("baseline parent-DACL audit");
    assert!(
        !before_matches_parent,
        "synthetic protected DACL must differ from the inherited parent DACL"
    );
    let (_, _, before_matches_synthetic) =
        windows_staging_audit(temp.path(), &dst_path, &acl_reference_path)
            .expect("baseline synthetic-DACL audit");
    assert!(
        before_matches_synthetic,
        "destination and synthetic reference must begin with identical DACL entries/protection"
    );
    let before = get_stable_id(&dst_path).expect("initial file identity");
    let target = WriteDestination::new_staged(&dst_path).expect("stage");
    let staging_dir = target
        .path()
        .parent()
        .expect("staging parent")
        .to_path_buf();
    std::fs::write(target.path(), b"staged replacement").expect("staged payload");
    let (dir_private, file_private, pre_equal) =
        windows_staging_audit(&staging_dir, target.path(), &reference_path).expect("staging audit");
    assert!(
        dir_private,
        "overwrite staging must stay private even for existing destinations: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
    );
    assert!(
        file_private,
        "overwrite staged payload must stay owner-only: dir_private={dir_private}, file_private={file_private}, pre_equal={pre_equal}"
    );
    target
        .install(&dst_path, &ConflictResolution::Overwrite)
        .expect("in-place overwrite");
    assert_eq!(
        std::fs::read(&dst_path).expect("contents"),
        b"staged replacement"
    );
    assert_eq!(
        get_stable_id(&dst_path).expect("final file identity"),
        before,
        "existing-file overwrite must reuse the file object and its DACL"
    );
    let (_, _, after_matches_synthetic) =
        windows_staging_audit(temp.path(), &dst_path, &acl_reference_path)
            .expect("post-overwrite synthetic-DACL audit");
    assert!(
        after_matches_synthetic,
        "in-place overwrite must preserve the destination's custom ACEs and DACL protection"
    );
    let entries = dir_entry_names(temp.path());
    assert!(
        !entries.iter().any(|name| name.starts_with(".iris-write-")),
        "overwrite must remove its staging directory, found {entries:?}"
    );
    assert!(
        !entries
            .iter()
            .any(|name| name.starts_with(".iris-sentinel-")),
        "existing overwrite must not leave a sentinel, found {entries:?}"
    );
    assert_eq!(
        entries.len(),
        3,
        "overwrite must leave only the two references and destination, found {entries:?}"
    );
}

#[cfg(windows)]
#[test]
fn windows_bound_overwrite_disappearance_fails_closed_without_create() {
    let temp = TempDir::new().expect("tempdir");
    let dst_path = temp.path().join("dst.txt");
    std::fs::write(&dst_path, b"original bytes").expect("existing destination");
    let target = WriteDestination::new_streamed(&dst_path, &ConflictResolution::Overwrite, true)
        .expect("bound stage");
    std::fs::write(target.path(), b"staged replacement").expect("staged payload");
    // Simulate a racer deleting the bound destination during streaming.
    std::fs::remove_file(&dst_path).expect("simulate disappearance");
    let result = target.install(&dst_path, &ConflictResolution::Overwrite);
    assert!(
        result.is_err(),
        "disappeared bound destination must fail closed, got {result:?}"
    );
    assert!(
        !dst_path.exists(),
        "disappeared destination must not be recreated as a parent-DACL file"
    );
    let entries = dir_entry_names(temp.path());
    assert!(
        !entries.iter().any(|name| name.starts_with(".iris-write-")),
        "failed bound overwrite must remove its staging directory, found {entries:?}"
    );
    assert!(
        !entries
            .iter()
            .any(|name| name.starts_with(".iris-sentinel-")),
        "failed bound overwrite must not leave a sentinel, found {entries:?}"
    );
    assert!(
        entries.is_empty(),
        "failed disappearance must leave no public file, found {entries:?}"
    );
}

#[cfg(windows)]
#[test]
fn windows_bound_overwrite_replacement_fails_closed_without_modify() {
    let temp = TempDir::new().expect("tempdir");
    let dst_path = temp.path().join("dst.txt");
    std::fs::write(&dst_path, b"original bytes").expect("existing destination");
    let target = WriteDestination::new_streamed(&dst_path, &ConflictResolution::Overwrite, true)
        .expect("bound stage");
    std::fs::write(target.path(), b"staged replacement").expect("staged payload");
    // Simulate a racer replacing the bound file with a broader-DACL file
    // during streaming: delete and recreate so the identity changes.
    std::fs::remove_file(&dst_path).expect("remove original");
    std::fs::write(&dst_path, b"racer bytes").expect("racer replacement");
    let racer_id = get_stable_id(&dst_path).expect("racer identity");
    let result = target.install(&dst_path, &ConflictResolution::Overwrite);
    assert!(
        result.is_err(),
        "replaced bound destination must fail closed, got {result:?}"
    );
    assert_eq!(
        std::fs::read(&dst_path).expect("racer contents"),
        b"racer bytes",
        "bound overwrite must not modify the replacement object"
    );
    assert_eq!(
        get_stable_id(&dst_path).expect("final racer identity"),
        racer_id,
        "bound overwrite must leave the replacement file object untouched"
    );
    let entries = dir_entry_names(temp.path());
    assert!(
        !entries.iter().any(|name| name.starts_with(".iris-write-")),
        "failed bound overwrite must remove its staging directory, found {entries:?}"
    );
    assert!(
        !entries
            .iter()
            .any(|name| name.starts_with(".iris-sentinel-")),
        "failed bound overwrite must not leave a sentinel, found {entries:?}"
    );
    assert_eq!(
        entries.len(),
        1,
        "failed replacement must leave only the racer file, found {entries:?}"
    );
}

#[cfg(windows)]
#[test]
fn windows_cancelled_staged_write_leaves_no_stage_or_temp() {
    let temp = TempDir::new().expect("tempdir");
    let dst_path = temp.path().join("dst.txt");
    let target = WriteDestination::new_staged(&dst_path).expect("stage");
    std::fs::write(target.path(), b"partial payload").expect("staged payload");
    let staging_dir = target
        .path()
        .parent()
        .expect("staging parent")
        .to_path_buf();
    assert!(staging_dir.exists());
    assert!(target.path().exists());
    drop(target);
    let entries = dir_entry_names(temp.path());
    assert!(
        entries.is_empty(),
        "cancellation must remove staging dir and leave no sentinel, found {entries:?}"
    );
}

#[cfg(windows)]
#[test]
fn windows_stage_substitution_fails_closed_without_install() {
    let temp = TempDir::new().expect("tempdir");
    let victim_path = temp.path().join("victim.txt");
    std::fs::write(&victim_path, b"victim bytes").expect("victim");
    let dst_path = temp.path().join("new.txt");
    let target = WriteDestination::new_staged(&dst_path).expect("stage");
    std::fs::write(target.path(), b"payload bytes").expect("staged payload");
    let staged_path = target.path().to_path_buf();
    // Simulate a same-user racer substituting the predictable staged file
    // with a different object after the writer handle was verified.
    std::fs::remove_file(&staged_path).expect("remove staged");
    std::fs::write(&staged_path, b"substituted bytes").expect("substituted");
    // The verified writer would now reject the substituted object before
    // any further payload.
    let expected = target
        .stage_identity
        .as_ref()
        .expect("bound stage identity")
        .clone();
    let writer_result = open_verified_staged_writer(&staged_path, &expected);
    assert!(
        writer_result.is_err(),
        "substituted staged file must fail writer verification, got {writer_result:?}"
    );
    let result = target.install(&dst_path, &ConflictResolution::Fail);
    assert!(
        result.is_err(),
        "substituted staged file must fail closed, got {result:?}"
    );
    assert!(
        !dst_path.exists(),
        "substituted staged file must not be installed"
    );
    assert_eq!(
        std::fs::read(&victim_path).expect("victim contents"),
        b"victim bytes",
        "stage substitution must not modify unrelated files"
    );
    let entries = dir_entry_names(temp.path());
    assert!(
        !entries.iter().any(|name| name.starts_with(".iris-write-")),
        "failed substitution must remove its staging directory, found {entries:?}"
    );
    assert!(
        !entries
            .iter()
            .any(|name| name.starts_with(".iris-sentinel-")),
        "failed substitution must not leave a sentinel, found {entries:?}"
    );
    assert_eq!(
        entries.len(),
        1,
        "failed substitution must leave only the victim file, found {entries:?}"
    );
}

#[cfg(windows)]
#[test]
fn windows_verified_writer_requires_private_inherited_dacl() {
    // Handle-level regression for the writer gate: the exact staged handle
    // must carry the single inherited OWNER RIGHTS allow ACE before any
    // payload, while an ordinary parent-inherited file must be rejected.
    let temp = TempDir::new().expect("tempdir");
    let dst_path = temp.path().join("dst.txt");
    let target = WriteDestination::new_staged(&dst_path).expect("stage");
    let staged_path = target.path().to_path_buf();
    let expected = target
        .stage_identity
        .as_ref()
        .expect("bound stage identity")
        .clone();
    // Inherited private success at the writer layer, matching the existing
    // pathname privacy audits.
    let verified =
        open_verified_staged_writer(&staged_path, &expected).expect("private writer verifies");
    drop(verified);
    // Ordinary files inherit the direct-parent DACL rather than the single
    // OWNER RIGHTS ACE, so the same gate must fail closed without writing.
    let plain_path = temp.path().join("plain.txt");
    std::fs::write(&plain_path, b"plain bytes").expect("plain file");
    let plain_id = get_stable_id(&plain_path).expect("plain identity");
    let rejected = open_verified_staged_writer(&plain_path, &plain_id);
    assert!(
        rejected.is_err(),
        "broad DACL must fail writer verification, got {rejected:?}"
    );
}

#[cfg(windows)]
#[test]
fn windows_parent_identity_mismatch_fails_closed_without_broaden() {
    use crate::common::finalize_staged_absent;

    let temp = TempDir::new().expect("tempdir");
    let reference_path = temp.path().join("reference.txt");
    std::fs::write(&reference_path, b"reference").expect("direct-parent reference");
    let dst_path = temp.path().join("new.txt");
    let target = WriteDestination::new_staged(&dst_path).expect("stage");
    std::fs::write(target.path(), b"payload bytes").expect("staged payload");
    let staged_path = target.path().to_path_buf();
    let stage_id = target
        .stage_identity
        .as_ref()
        .expect("bound stage identity")
        .to_string();
    // A mismatched parent identity must fail closed rather than applying a
    // parent DACL that was not proven to belong to the install directory.
    let bad_parent = "0:0";
    let result = finalize_staged_absent(&staged_path, &dst_path, &stage_id, bad_parent);
    assert!(
        result.is_err(),
        "mismatched parent identity must fail closed, got {result:?}"
    );
    assert!(
        !dst_path.exists(),
        "mismatched parent must not create the destination"
    );
    drop(target);
    let entries = dir_entry_names(temp.path());
    assert!(
        !entries
            .iter()
            .any(|name| name.starts_with(".iris-sentinel-")),
        "mismatched parent must not leave a sentinel, found {entries:?}"
    );
    assert_eq!(
        entries.len(),
        1,
        "mismatched parent must leave only the reference file, found {entries:?}"
    );
}

#[test]
fn overwrite_rejects_a_replaced_staged_payload() {
    let temp = TempDir::new().unwrap();
    let dst = temp.path().join("dst");
    std::fs::write(&dst, b"original").unwrap();
    let mode = ConflictResolution::Overwrite;
    let target = WriteDestination::new_streamed(&dst, &mode, true).unwrap();
    std::fs::rename(target.path(), temp.path().join("displaced")).unwrap();
    std::fs::write(target.path(), b"substitute").unwrap();
    assert!(target.install(&dst, &mode).is_err());
    assert_eq!(std::fs::read(dst).unwrap(), b"original");
}
