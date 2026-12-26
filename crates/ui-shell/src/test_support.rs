//! Builders shared by the unit tests.

use iris_core_domain::types::list::ListEntry;
use iris_core_domain::types::metadata::MetadataLevel;
use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
use iris_core_domain::types::progress::ProgressInfo;
use iris_core_domain::types::transfer::{JobId, JobState};

pub(crate) fn local_object_ref(path: &str) -> ObjectRef {
    ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            #[cfg(windows)]
            backend_id: crate::runtime::local_backend_for_path(std::path::Path::new(path)).0,
            #[cfg(not(windows))]
            backend_id: BackendId("local".to_string()),
            stable_id: StableId(path.to_string()),
        },
        parent_stable_id: None,
        display_path: path.to_string(),
    }
}

/// A queued display job with no progress yet.
pub(crate) fn push_test_job(
    app: &mut crate::state::AppState,
    id: JobId,
    job_state: JobState,
    files_total: Option<u64>,
) {
    app.jobs.push(crate::state::JobDisplayInfo {
        id,
        description: String::new(),
        state: job_state,
        progress: ProgressInfo {
            bytes_completed: 0,
            bytes_total: None,
            files_completed: 0,
            files_total,
        },
        speed_samples: std::collections::VecDeque::new(),
        speed_bps: None,
    });
}

/// An L1 entry for a local file or directory; the name is the last path component.
pub(crate) fn local_entry(path: &str, is_dir: bool) -> ListEntry {
    let name = path.rsplit('/').next().unwrap_or(path).to_string();
    ListEntry {
        metadata_level: MetadataLevel::L1,
        ..ListEntry::new(local_object_ref(path), name, is_dir)
    }
}

/// A file entry in `/tmp`.
pub(crate) fn tmp_entry(name: &str) -> ListEntry {
    local_entry(&format!("/tmp/{name}"), false)
}

/// A file whose provider identity is independent of its display path.
pub(crate) fn synthetic_remote_entry(path: &str, stable_id: &str) -> ListEntry {
    let mut entry = local_entry(path, false);
    entry.object_ref.key = ObjectKey {
        backend_id: BackendId("synthetic:remote".into()),
        stable_id: StableId(stable_id.into()),
    };
    entry
}

/// A saved location without a credential or an external endpoint.
/// General fixtures use portable auth; Agent-specific tests select Agent explicitly.
pub(crate) fn saved_sftp_location(id: &str) -> crate::config::SavedSftpLocation {
    crate::config::SavedSftpLocation {
        id: id.into(),
        host: "127.0.0.1".into(),
        port: 2222,
        username: "synthetic-user".into(),
        base_path: "/configured-root".into(),
        auth: crate::remote_transport::SshAuthKind::DefaultKey,
        identity_file: String::new(),
        credential_ref: None,
    }
}
