/// How to resolve a same-name conflict.
#[derive(Clone, Debug, Default)]
pub enum ConflictResolution {
    #[default]
    Fail,
    Skip,
    /// Rename automatically by adding a suffix.
    Rename,
    Overwrite,
}

#[derive(Clone, Debug)]
pub struct CopyOptions {
    pub on_conflict: ConflictResolution,
}

#[derive(Clone, Debug)]
pub struct MoveOptions {
    pub on_conflict: ConflictResolution,
}

#[derive(Clone, Debug, Default)]
pub struct ExactMoveOptions<'a> {
    pub expected_name: Option<&'a str>,
    pub name: Option<&'a str>,
    pub on_conflict: ConflictResolution,
}

#[derive(Clone, Debug)]
pub enum DeleteMode {
    Trash,
    Permanent,
}
