//! Range-write sessions over local files, staged or in place.

use super::*;

pub(super) enum PersistentRangeFile {
    Staged(iris_platform_integration::staging::OwnedStage),
    Installed(iris_platform_integration::staging::InstalledStage),
}

impl PersistentRangeFile {
    fn open_data(&self) -> std::io::Result<std::fs::File> {
        match self {
            Self::Staged(stage) => stage.open_data(),
            Self::Installed(stage) => stage.open_data(),
        }
    }
}

pub(super) struct PersistentLocalRangeWrite {
    pub(super) stage: std::sync::Arc<PersistentRangeFile>,
    pub(super) dst_path: PathBuf,
    pub(super) final_size: u64,
}

#[async_trait]
impl RangeWriteSession for PersistentLocalRangeWrite {
    fn file_identity(&self) -> Result<Option<String>, BackendError> {
        match &*self.stage {
            PersistentRangeFile::Staged(stage) => stage.file_identity(),
            PersistentRangeFile::Installed(stage) => Ok(stage.file_identity().to_owned()),
        }
        .map(Some)
        .map_err(|e| BackendError::Internal(Box::new(e)))
    }

    fn install_id(&self) -> Option<StableId> {
        match &*self.stage {
            PersistentRangeFile::Staged(stage) => get_stable_id(&stage.path()).ok(),
            PersistentRangeFile::Installed(_) => None,
        }
    }

    fn is_installed(&self) -> bool {
        matches!(&*self.stage, PersistentRangeFile::Installed(_))
    }

    async fn write_range(
        &self,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        range: ByteRange,
    ) -> Result<(), BackendError> {
        if self.is_installed() {
            return Err(BackendError::Unsupported {
                operation: "write installed range session",
            });
        }
        let stage = std::sync::Arc::clone(&self.stage);
        let final_size = self.final_size;
        // The task retains the lock even if the caller's future is dropped while
        // Tokio has filesystem work in flight. No new owner can race that work.
        tokio::spawn(async move {
            let open_stage = std::sync::Arc::clone(&stage);
            let file = tokio::task::spawn_blocking(move || open_stage.open_data())
                .await
                .map_err(|e| BackendError::Internal(Box::new(e)))?
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            write_range_to_file(file, reader, range, final_size).await?;
            tokio::task::spawn_blocking(move || stage.open_data().and_then(|file| file.sync_data()))
                .await
                .map_err(|e| BackendError::Internal(Box::new(e)))?
                .map_err(|e| BackendError::Internal(Box::new(e)))
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))?
    }

    async fn read_range(&self, range: ByteRange) -> Result<Vec<u8>, BackendError> {
        let stage = std::sync::Arc::clone(&self.stage);
        tokio::task::spawn_blocking(move || {
            use std::io::{Read, Seek};
            let mut file = stage.open_data()?;
            file.seek(std::io::SeekFrom::Start(range.offset))?;
            let mut bytes = Vec::new();
            match range.length {
                Some(length) => {
                    let length = usize::try_from(length).map_err(|_| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "range length exceeds the address space",
                        )
                    })?;
                    bytes.resize(length, 0);
                    file.read_exact(&mut bytes)?;
                }
                // The range contract reads to the end when no length is given.
                None => {
                    file.read_to_end(&mut bytes)?;
                }
            }
            Ok::<_, std::io::Error>(bytes)
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))?
        .map_err(|e| BackendError::Internal(Box::new(e)))
    }

    async fn complete(self: Box<Self>) -> Result<(), BackendError> {
        let stage = std::sync::Arc::try_unwrap(self.stage).map_err(|_| {
            BackendError::Internal(Box::new(std::io::Error::other(
                "staging IO is still active",
            )))
        })?;
        match stage {
            PersistentRangeFile::Staged(stage) => {
                stage
                    .validate()
                    .and_then(|()| stage.data.sync_all())
                    .map_err(|e| BackendError::Internal(Box::new(e)))?;
                install_with_conflict(&stage.path(), &self.dst_path, &ConflictResolution::Fail)?;
                // Jobstore owns filesystem cleanup. Its durable identity survives
                // every cleanup boundary until both session and chunks are removed.
                Ok(())
            }
            PersistentRangeFile::Installed(stage) => stage
                .open_data()
                .map(|_| ())
                .map_err(|e| BackendError::Internal(Box::new(e))),
        }
    }
}

pub(super) struct LocalRangeWrite {
    pub(super) target: WriteDestination,
    pub(super) dst_path: PathBuf,
    pub(super) final_size: u64,
    pub(super) on_conflict: ConflictResolution,
}

#[async_trait]
impl RangeWriteSession for LocalRangeWrite {
    fn install_id(&self) -> Option<StableId> {
        self.target.install_id(&self.on_conflict)
    }

    async fn write_range(
        &self,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        range: ByteRange,
    ) -> Result<(), BackendError> {
        // Open without creation while the owner is alive. Cancellation cannot leave a
        // detached path-creating operation that resurrects staging after its cleanup.
        // On Windows the bound staged handle is verified before any payload.
        #[cfg(windows)]
        let file = {
            let expected = self.target.stage_identity.as_ref().ok_or_else(|| {
                BackendError::Internal(Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "staged range lacks bound stage identity",
                )))
            })?;
            open_verified_staged_writer(self.target.path(), expected)?
        };
        #[cfg(not(windows))]
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(self.target.path())
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        write_range_to_file(file, reader, range, self.final_size).await
    }

    async fn complete(self: Box<Self>) -> Result<(), BackendError> {
        tokio::task::spawn_blocking(move || self.target.install(&self.dst_path, &self.on_conflict))
            .await
            .map_err(|e| BackendError::Internal(Box::new(e)))??;
        Ok(())
    }
}
