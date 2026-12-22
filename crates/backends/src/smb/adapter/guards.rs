use super::*;

pub(super) struct NativeListCursor {
    pub(super) directory: ObjectRef,
    pub(super) generation: u64,
    pub(super) enumeration: SmbDirectoryEnumeration,
    pub(super) touched: Option<Instant>,
}

pub(super) struct CursorRegistrationGuard {
    pub(super) cursors: Arc<Mutex<HashMap<String, NativeListCursor>>>,
    pub(super) token: Option<String>,
}

impl CursorRegistrationGuard {
    pub(super) fn new(
        cursors: Arc<Mutex<HashMap<String, NativeListCursor>>>,
        token: String,
    ) -> Self {
        Self {
            cursors,
            token: Some(token),
        }
    }

    pub(super) fn disarm(&mut self) {
        self.token = None;
    }
}

impl Drop for CursorRegistrationGuard {
    fn drop(&mut self) {
        let Some(token) = self.token.take() else {
            return;
        };
        let cursor = {
            let mut cursors = self
                .cursors
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            cursors.remove(&token)
        };
        // Drop outside the registry lock; an unclosed enumeration synchronously
        // retires its SMB actor generation.
        drop(cursor);
    }
}

pub(super) async fn close_list_cursors(
    cursors: Vec<NativeListCursor>,
    active_generation: u64,
) -> Result<(), BackendError> {
    let mut active_generation_error = None;
    for mut cursor in cursors {
        if let Err(error) = cursor.enumeration.close().await {
            if cursor.generation == active_generation && active_generation_error.is_none() {
                active_generation_error = Some(BackendError::Network(NetworkErrorDetail {
                    message: format!("SMB native directory cursor cleanup failed: {error}"),
                    is_timeout: false,
                }));
            }
        }
    }
    active_generation_error.map_or(Ok(()), Err)
}

pub(super) fn invalid_list_cursor() -> BackendError {
    BackendError::Internal(Box::new(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "SMB list cursor is expired, consumed, or belongs to another directory/generation",
    )))
}

// An interrupted or ambiguous handle operation retires its transport instead
// of reusing a generation with an unknown handle or requests still in flight.
pub(super) struct SmbGenerationGuard {
    pub(super) pool: Arc<SmbPool>,
    pub(super) generation: u64,
    pub(super) armed: bool,
}

impl SmbGenerationGuard {
    pub(super) fn new(pool: &Arc<SmbPool>, generation: u64) -> Self {
        Self {
            pool: Arc::clone(pool),
            generation,
            armed: true,
        }
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SmbGenerationGuard {
    fn drop(&mut self) {
        if self.armed {
            self.pool.mark_invalid(self.generation);
        }
    }
}

pub(super) struct SmbMoveSourcePin {
    pub(super) key: ObjectKey,
    pub(super) native: SmbNativeSession,
    pub(super) pool: Arc<SmbPool>,
    // Serialize requests that use this handle with the release that takes it.
    pub(super) file: tokio::sync::Mutex<Option<SmbHandle>>,
}

impl SmbMoveSourcePin {
    pub(super) async fn active_file(
        &self,
    ) -> Result<tokio::sync::MappedMutexGuard<'_, SmbHandle>, BackendError> {
        tokio::sync::MutexGuard::try_map(self.file.lock().await, Option::as_mut).map_err(|_| {
            BackendError::Unsupported {
                operation: "SMB move source pin has been released",
            }
        })
    }

    pub(super) async fn active_size(&self) -> Result<u64, BackendError> {
        let file = self.active_file().await?;
        self.native
            .actor
            .state()
            .await
            .map_err(|error| smb_network_error("check move source session", error))?;
        // The share lock protects the size captured by CREATE. Reopening for
        // path metadata would risk observing a different file.
        Ok(file.end_of_file)
    }

    pub(super) async fn release(&self) -> Result<(), BackendError> {
        let Some(file) = self.file.lock().await.take() else {
            return Ok(());
        };
        close_smb_file(&self.pool, &self.native, file)
            .await
            .map_err(|error| smb_network_error("close move source pin", error))
    }
}

impl Drop for SmbMoveSourcePin {
    fn drop(&mut self) {
        if let Some(file) = self.file.get_mut().take() {
            schedule_smb_file_close(&self.pool, &self.native, file);
        }
    }
}

pub(super) fn smb_move_source_pin(object: &ObjectRef) -> Option<&Arc<SmbMoveSourcePin>> {
    object.context.as_ref()?.downcast_ref()
}

pub(super) fn reject_pinned_path_operation(object: &ObjectRef) -> Result<(), BackendError> {
    if smb_move_source_pin(object).is_some() {
        return Err(BackendError::Unsupported {
            operation: "path operation on a pinned SMB move source",
        });
    }
    Ok(())
}
