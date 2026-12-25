/// Operations a backend supports; used to pick a transfer method. The default has every
/// capability off; adapters enable what they support.
#[derive(Clone, Debug, Default)]
pub struct CapabilitySet {
    pub can_range_read: bool,
    pub can_range_write: bool,
    pub can_direct_thumbnail: bool,
    pub can_rename: bool,
    pub can_clone: bool,
    pub can_server_side_copy: bool,
    pub can_provide_progress: bool,
    pub can_verify_by_checksum: bool,
    /// Whether the adapter implements `DeleteMode::Permanent`.
    /// This does not guarantee that any particular resource permits deletion.
    pub can_permanently_delete: bool,
    /// Whether `DeleteMode::Trash` is available. The UI defaults to it when supported and offers
    /// a permanent-delete choice only when both modes are available.
    pub can_trash: bool,
    /// Whether move cleanup can trash the exact file revision given a strong ETag.
    pub can_conditional_trash: bool,
    /// Whether the adapter supports pinning and deleting an immutable move source.
    /// It must still establish that a particular source has a usable revision before copying.
    pub can_pin_move_source: bool,
    /// Whether a committed write has an exact destination and a revision or content
    /// proof that can be rechecked before a copy-delete Move removes its source.
    pub can_verify_move_destination_current: bool,
    /// Whether the backend returns an ETag, letting VerifyLight compare it.
    pub can_etag: bool,
}
