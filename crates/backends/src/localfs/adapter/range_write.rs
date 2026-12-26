//! Range-write sessions over local files, staged or in place.

use super::*;
use iris_core_domain::backend_adapter::CopyControl;
use std::sync::Arc;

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
    pub(super) stage: Arc<PersistentRangeFile>,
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
            PersistentRangeFile::Staged(stage) => {
                crate::localfs::staged_write::stable_id_from_opened_target(
                    &stage.path(),
                    &stage.data,
                )
                .ok()
            }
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
        let stage = Arc::clone(&self.stage);
        let final_size = self.final_size;
        // The task retains the lock even if the caller's future is dropped while
        // Tokio has filesystem work in flight. No new owner can race that work.
        tokio::spawn(async move {
            let open_stage = Arc::clone(&stage);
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
        let stage = Arc::clone(&self.stage);
        let final_size = self.final_size;
        tokio::task::spawn_blocking(move || {
            use std::io::{Read, Seek};
            let length = crate::common::checked_range_len(&range, final_size)?;
            let length = usize::try_from(length).map_err(std::io::Error::other)?;
            let mut file = stage.open_data()?;
            file.seek(std::io::SeekFrom::Start(range.offset))?;
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(length)
                .map_err(std::io::Error::other)?;
            bytes.resize(length, 0);
            file.read_exact(&mut bytes)?;
            Ok::<_, std::io::Error>(bytes)
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))?
        .map_err(|e| BackendError::Internal(Box::new(e)))
    }

    async fn complete(
        self: Box<Self>,
        control: Option<Arc<dyn CopyControl>>,
    ) -> Result<(), BackendError> {
        tokio::task::spawn_blocking(move || {
            let stage = Arc::try_unwrap(self.stage).map_err(|_| {
                BackendError::Internal(Box::new(std::io::Error::other(
                    "staging IO is still active",
                )))
            })?;
            match stage {
                PersistentRangeFile::Staged(stage) => {
                    stage
                        .data
                        .sync_all()
                        .and_then(|()| stage.validate(self.final_size))
                        .map_err(|e| BackendError::Internal(Box::new(e)))?;
                    if let Some(control) = control {
                        control.check_cancelled()?;
                    }
                    install_with_conflict(
                        &stage.path(),
                        &self.dst_path,
                        &ConflictResolution::Fail,
                    )?;
                    // Jobstore owns filesystem cleanup. Its durable identity survives
                    // every cleanup boundary until both session and chunks are removed.
                    Ok(())
                }
                PersistentRangeFile::Installed(stage) => stage
                    .open_data()
                    .map(|_| ())
                    .map_err(|e| BackendError::Internal(Box::new(e))),
            }
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))?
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
        self.target.committed_id()
    }

    async fn write_range(
        &self,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        range: ByteRange,
    ) -> Result<(), BackendError> {
        let file = self.target.writer()?;
        write_range_to_file(file, reader, range, self.final_size).await
    }

    async fn complete(
        self: Box<Self>,
        control: Option<Arc<dyn CopyControl>>,
    ) -> Result<(), BackendError> {
        tokio::task::spawn_blocking(move || {
            let mut target = self.target;
            target.refresh_size(self.final_size)?;
            if let Some(control) = control {
                control.check_cancelled()?;
            }
            target.install(&self.dst_path, &self.on_conflict)
        })
        .await
        .map_err(|e| BackendError::Internal(Box::new(e)))??;
        Ok(())
    }
}
