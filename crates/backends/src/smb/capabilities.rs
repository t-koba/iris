use iris_core_domain::types::capability::CapabilitySet;

pub fn smb_capabilities() -> CapabilitySet {
    CapabilitySet {
        can_range_read: true,
        can_rename: true,
        can_server_side_copy: true,
        // Regular-file-only: ShareAccess READ excludes later writes, deletes and renames
        // on that file; it does not pin directory membership.
        can_pin_move_source: true,
        can_provide_progress: true,
        can_verify_by_checksum: true,
        can_permanently_delete: true,
        ..CapabilitySet::default()
    }
}
