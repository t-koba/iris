use iris_core_domain::types::capability::CapabilitySet;

pub fn localfs_capabilities(can_clone: bool) -> CapabilitySet {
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
        can_pin_move_source: false,
        can_etag: false,
    }
}

#[cfg(test)]
mod tests {
    use super::localfs_capabilities;

    #[test]
    fn cross_backend_move_stays_disabled_without_identity_bound_removal() {
        for can_clone in [false, true] {
            let capabilities = localfs_capabilities(can_clone);
            assert!(!capabilities.can_pin_move_source);
            assert!(!capabilities.can_conditional_trash);
        }
    }
}
