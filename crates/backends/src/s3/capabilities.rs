use iris_core_domain::types::capability::CapabilitySet;

pub fn s3_capabilities(default_aws_endpoint: bool) -> CapabilitySet {
    CapabilitySet {
        can_range_read: true,
        can_range_write: false,
        can_direct_thumbnail: false,
        can_rename: false,
        can_clone: false,
        can_server_side_copy: true,
        can_provide_progress: false, // CopyObject reports no progress
        can_verify_by_checksum: true,
        can_permanently_delete: true,
        can_trash: false,
        can_conditional_trash: false,
        can_pin_move_source: default_aws_endpoint,
        can_verify_move_destination_current: default_aws_endpoint,
        can_etag: true,
    }
}
