use iris_core_domain::types::capability::CapabilitySet;

pub fn localfs_capabilities(
    can_clone: bool,
    network_mount: bool,
    has_trusted_root: bool,
) -> CapabilitySet {
    CapabilitySet {
        can_range_read: true,
        can_range_write: true,
        can_direct_thumbnail: false,
        can_rename: true,
        can_clone,
        can_server_side_copy: false,
        can_provide_progress: true,
        can_verify_by_checksum: true,
        can_permanently_delete: true,
        can_trash: true,
        can_conditional_trash: false,
        can_pin_move_source: cfg!(windows) && !network_mount && has_trusted_root,
        // A trusted local destination can be re-read and checked against the
        // verified source checksum; native IDs alone are not revision proofs.
        can_verify_move_destination_current: !network_mount && has_trusted_root,
        can_etag: false,
    }
}

#[cfg(test)]
mod tests {
    use super::localfs_capabilities;

    #[test]
    fn local_move_capabilities_require_trusted_local_root() {
        for can_clone in [false, true] {
            let local = localfs_capabilities(can_clone, false, true);
            assert_eq!(local.can_pin_move_source, cfg!(windows));
            assert!(local.can_verify_move_destination_current);
            assert!(!local.can_conditional_trash);

            let network = localfs_capabilities(can_clone, true, true);
            assert!(!network.can_pin_move_source);
            assert!(!network.can_verify_move_destination_current);

            let missing_root = localfs_capabilities(can_clone, false, false);
            assert!(!missing_root.can_pin_move_source);
            assert!(!missing_root.can_verify_move_destination_current);
        }
    }
}
