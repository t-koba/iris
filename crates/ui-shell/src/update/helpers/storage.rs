use super::*;

/// Disk usage per category of the directories the app manages.
pub async fn calculate_storage_usage() -> StorageUsage {
    let dirs = app_runtime().storage_directories();
    tokio::task::spawn_blocking(move || {
        let mut usage = StorageUsage::default();
        for (category, dir) in &dirs {
            if dir.exists() {
                let size = match category {
                    StorageCategory::Quarantine => corrupt_size_recursive(dir),
                    _ => dir_size_recursive(dir),
                };
                match category {
                    StorageCategory::Thumbnail => {
                        usage.thumbnail_bytes = usage.thumbnail_bytes.saturating_add(size);
                    }
                    StorageCategory::Index => {
                        usage.index_bytes = usage.index_bytes.saturating_add(size);
                    }
                    StorageCategory::Tile => {
                        usage.tile_bytes = usage.tile_bytes.saturating_add(size);
                    }
                    StorageCategory::Log => {
                        usage.log_bytes = usage.log_bytes.saturating_add(size);
                    }
                    StorageCategory::Quarantine => {
                        usage.quarantined_bytes = usage.quarantined_bytes.saturating_add(size);
                    }
                }
            }
        }
        usage
    })
    .await
    .unwrap_or_default()
}

fn dir_size_recursive(path: &Path) -> u64 {
    let mut size = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let meta = entry.metadata();
            if let Ok(meta) = meta {
                if meta.is_dir() {
                    size += dir_size_recursive(&entry.path());
                } else {
                    size += meta.len();
                }
            }
        }
    }
    size
}

fn corrupt_size_recursive(path: &Path) -> u64 {
    let mut size = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let meta = entry.metadata();
            if let Ok(meta) = meta {
                if meta.is_dir() {
                    size += corrupt_size_recursive(&entry.path());
                } else if entry.file_name().to_string_lossy().contains(".corrupt-") {
                    size += meta.len();
                }
            }
        }
    }
    size
}

pub async fn clear_disk_cache() -> Result<(), String> {
    let dirs = app_runtime().cache_directories();
    tokio::task::spawn_blocking(move || {
        clear_disk_cache_dirs(&dirs).map_err(|error| error.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

pub(super) fn clear_disk_cache_dirs(dirs: &[PathBuf]) -> std::io::Result<()> {
    for dir in dirs {
        if dir.exists() {
            std::fs::remove_dir_all(dir)?;
        }
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}
