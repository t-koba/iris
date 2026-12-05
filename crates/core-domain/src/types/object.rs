use serde::{Deserialize, Serialize};
use std::{any::Any, fmt, sync::Arc};

/// Identifies a connection target; different servers of the same protocol get different ids.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BackendId(pub String);

impl fmt::Display for BackendId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Object identity within a connection: a backend file id (inode, cloud file id, ...)
/// that survives rename / move where available. Backends without a stable file id,
/// such as S3, use the exact object key, so renaming changes identity.
/// An ETag is version metadata, not identity.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StableId(pub String);

impl fmt::Display for StableId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `backend_id + stable_id`; used for identity.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ObjectKey {
    pub backend_id: BackendId,
    pub stable_id: StableId,
}

/// Advisory size from a listing or cached metadata. It may be stale; adapters may use it
/// to select an efficient operation, but correctness must not depend on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectSizeHint(pub u64);

/// Opaque in-memory backend data attached to an object reference.
///
/// Context may contain sensitive request metadata; adapters must not log or persist it.
#[derive(Clone)]
pub struct ObjectContext(Arc<dyn Any + Send + Sync>);

impl ObjectContext {
    /// Wraps a thread-safe backend-specific value; the wrapper's `Debug` output is redacted.
    pub fn new<T: Any + Send + Sync>(value: T) -> Self {
        Self(Arc::new(value))
    }

    pub fn downcast_ref<T: Any>(&self) -> Option<&T> {
        self.0.downcast_ref()
    }
}

impl fmt::Debug for ObjectContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ObjectContext([redacted])")
    }
}

/// Identity is `backend_id + stable_id`; `display_path` is for display only.
#[derive(Clone)]
pub struct ObjectRef {
    pub key: ObjectKey,
    pub parent_stable_id: Option<StableId>,
    pub display_path: String,
    /// The local native path could not round-trip through `display_path`. This marker
    /// must survive cloning and caching; string-addressed operations must refuse it.
    pub local_path_is_lossy: bool,
    /// Opaque backend-only in-memory data; keep sensitive values here, never in IDs or paths.
    pub context: Option<ObjectContext>,
}

impl fmt::Debug for ObjectRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObjectRef")
            .field("key", &self.key)
            .field("parent_stable_id", &self.parent_stable_id)
            .field("display_path", &self.display_path)
            .field("local_path_is_lossy", &self.local_path_is_lossy)
            .finish()
    }
}

impl ObjectRef {
    /// Until the operation/job layer carries native paths, never address their lossy alias.
    pub fn ensure_operable(&self) -> Result<(), super::error::BackendError> {
        if self.local_path_is_lossy {
            return Err(super::error::BackendError::Unsupported {
                operation: "local path cannot be represented losslessly as Unicode",
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_context_is_shared_typed_and_redacted() {
        let context = ObjectContext::new(String::from("synthetic context payload"));
        let object = ObjectRef {
            key: ObjectKey {
                backend_id: BackendId("backend".into()),
                stable_id: StableId("object".into()),
            },
            parent_stable_id: None,
            display_path: "file".into(),
            local_path_is_lossy: false,
            context: Some(context.clone()),
        };
        let cloned = object.clone();
        let value = cloned
            .context
            .as_ref()
            .unwrap()
            .downcast_ref::<String>()
            .unwrap();
        assert_eq!(value, "synthetic context payload");
        assert!(std::ptr::eq(
            value,
            context.downcast_ref::<String>().unwrap()
        ));
        assert!(context.downcast_ref::<u32>().is_none());
        assert_eq!(format!("{context:?}"), "ObjectContext([redacted])");
        assert!(!format!("{object:?}").contains("context"));
    }
}
