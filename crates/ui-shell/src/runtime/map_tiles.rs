use super::*;
use crate::views::filter::map_panel::{
    osm_tile_url, tile_cache_relative_path, TileCoord, DEFAULT_TILE_CACHE_LIMIT_BYTES,
};

const MAP_TILE_USER_AGENT: &str = concat!("Iris/", env!("CARGO_PKG_VERSION"));
const MAX_TILE_BYTES: usize = 512 * 1024;
const MAP_TILE_FETCH_LOCK_COUNT: usize = 32;
const MAP_TILE_CACHE_MAINTENANCE_INTERVAL: u64 = 32;
const MAP_TILE_TOUCH_INTERVAL: StdDuration = StdDuration::from_secs(60 * 60);
static MAP_TILE_FETCH_LOCKS: OnceLock<Vec<tokio::sync::Mutex<()>>> = OnceLock::new();

/// Built on first use: map tiles are optional, and a TLS set-up failure must only disable them
/// rather than stop the app at start-up.
fn map_tile_http_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            iris_backends::ensure_tls_crypto_provider();
            reqwest::Client::builder()
                .tcp_nodelay(true)
                .connect_timeout(StdDuration::from_secs(5))
                .timeout(StdDuration::from_secs(15))
                .pool_idle_timeout(StdDuration::from_secs(90))
                .pool_max_idle_per_host(8)
                .build()
                .map_err(|error| format!("map tile HTTP client is unavailable: {error}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

impl AppRuntime {
    pub fn map_tile_cache_path(&self, tile: TileCoord) -> Option<PathBuf> {
        Some(
            self.cache_dir("map-tiles")?
                .join(tile_cache_relative_path(tile)),
        )
    }

    pub fn cached_map_tile(&self, tile: TileCoord) -> Option<Vec<u8>> {
        let dir = self.cache_dir("map-tiles")?;
        let path = existing_map_tile_path(&dir, &tile_cache_relative_path(tile), false)?;
        let metadata = std::fs::metadata(&path).ok()?;
        if metadata.len() > MAX_TILE_BYTES as u64 {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        let bytes = std::fs::read(&path).ok()?;
        if !is_png(&bytes) {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        touch_map_tile_file(&path);
        Some(bytes)
    }

    pub async fn fetch_map_tile(&self, tile: TileCoord) -> Result<Vec<u8>, String> {
        if let Some(bytes) = self.cached_map_tile(tile) {
            return Ok(bytes);
        }

        // Separate panes may request the same tile concurrently. A small striped lock table
        // coalesces those misses without retaining one lock per coordinate forever.
        let _fetch_guard = map_tile_fetch_lock(tile).lock().await;
        if let Some(bytes) = self.cached_map_tile(tile) {
            return Ok(bytes);
        }

        let mut response = map_tile_http_client()?
            .get(osm_tile_url(tile))
            .header(reqwest::header::USER_AGENT, MAP_TILE_USER_AGENT)
            .send()
            .await
            .map_err(|error| format!("map tile request failed: {error}"))?
            .error_for_status()
            .map_err(|error| format!("map tile request failed: {error}"))?;
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !content_type.starts_with("image/png") {
            return Err(format!("map tile response is not png: {content_type}"));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_TILE_BYTES as u64)
        {
            return Err("map tile response exceeds size limit".to_string());
        }

        let mut bytes = Vec::with_capacity(
            response
                .content_length()
                .unwrap_or(32 * 1024)
                .min(MAX_TILE_BYTES as u64) as usize,
        );
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| format!("map tile read failed: {error}"))?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_TILE_BYTES {
                return Err("map tile response exceeds size limit".to_string());
            }
            bytes.extend_from_slice(&chunk);
        }
        if !is_png(&bytes) {
            return Err("map tile response has an invalid PNG signature".to_string());
        }
        self.write_map_tile(tile, &bytes)?;
        Ok(bytes)
    }

    fn write_map_tile(&self, tile: TileCoord, bytes: &[u8]) -> Result<(), String> {
        let Some(dir) = self.cache_dir("map-tiles") else {
            return Ok(());
        };
        let path = prepare_map_tile_path(&dir, &tile_cache_relative_path(tile))?;
        let parent = path
            .parent()
            .ok_or_else(|| "map tile has no cache directory".to_string())?;
        use std::io::Write;
        let mut temp =
            tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
        temp.write_all(bytes).map_err(|error| error.to_string())?;
        temp.persist(&path)
            .map_err(|error| error.error.to_string())?;
        let writes = self.map_tile_cache_writes.fetch_add(1, Ordering::Relaxed);
        if writes == 0 || (writes + 1).is_multiple_of(MAP_TILE_CACHE_MAINTENANCE_INTERVAL) {
            evict_map_tile_cache_dir(&dir, DEFAULT_TILE_CACHE_LIMIT_BYTES)?;
        }
        Ok(())
    }
}

fn map_tile_fetch_lock(tile: TileCoord) -> &'static tokio::sync::Mutex<()> {
    let locks = MAP_TILE_FETCH_LOCKS.get_or_init(|| {
        (0..MAP_TILE_FETCH_LOCK_COUNT)
            .map(|_| tokio::sync::Mutex::new(()))
            .collect()
    });
    let hash = usize::from(tile.z)
        .wrapping_mul(31)
        .wrapping_add(tile.x as usize)
        .wrapping_mul(31)
        .wrapping_add(tile.y as usize);
    &locks[hash % locks.len()]
}

fn is_png(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
}

fn canonical_map_tile_root(dir: &Path) -> Result<Option<PathBuf>, String> {
    match std::fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            std::fs::canonicalize(dir)
                .map(Some)
                .map_err(|error| error.to_string())
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn existing_map_tile_path(dir: &Path, relative: &Path, directory: bool) -> Option<PathBuf> {
    let root = canonical_map_tile_root(dir).ok()??;
    let components = relative.components().collect::<Vec<_>>();
    if components.is_empty() {
        return None;
    }
    let mut path = root.clone();
    for (index, component) in components.iter().enumerate() {
        let std::path::Component::Normal(name) = component else {
            return None;
        };
        path.push(name);
        let metadata = std::fs::symlink_metadata(&path).ok()?;
        if metadata.file_type().is_symlink() {
            return None;
        }
        let last = index + 1 == components.len();
        if last {
            if directory != metadata.is_dir() || (!directory && !metadata.is_file()) {
                return None;
            }
        } else if !metadata.is_dir() {
            return None;
        }
    }
    let canonical = std::fs::canonicalize(path).ok()?;
    canonical.starts_with(&root).then_some(canonical)
}

fn create_map_tile_directory(path: &Path) -> Result<(), String> {
    match std::fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            match std::fs::symlink_metadata(path) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
                Ok(_) => Err("map tile path component is not a real directory".to_string()),
                Err(error) => Err(error.to_string()),
            }
        }
        Err(error) => Err(error.to_string()),
    }
}

fn prepare_map_tile_path(dir: &Path, relative: &Path) -> Result<PathBuf, String> {
    match std::fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Err("map tile cache root is not a real directory".to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            create_map_tile_directory(dir)?;
        }
        Err(error) => return Err(error.to_string()),
    }
    let root = std::fs::canonicalize(dir).map_err(|error| error.to_string())?;
    let components = relative.components().collect::<Vec<_>>();
    if components.is_empty() {
        return Err("map tile path is empty".to_string());
    }
    let mut parent = root.clone();
    for (index, component) in components.iter().enumerate() {
        let std::path::Component::Normal(name) = component else {
            return Err("map tile path is not relative".to_string());
        };
        let path = parent.join(name);
        let last = index + 1 == components.len();
        if last {
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {}
                Ok(_) => return Err("map tile path is not a regular file".to_string()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
            return Ok(path);
        }
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(_) => return Err("map tile path contains a non-directory component".to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                create_map_tile_directory(&path)?;
            }
            Err(error) => return Err(error.to_string()),
        }
        parent = std::fs::canonicalize(path).map_err(|error| error.to_string())?;
        if !parent.starts_with(&root) {
            return Err("map tile path escapes the owned cache".to_string());
        }
    }
    Err("map tile path has no file name".to_string())
}

fn evict_map_tile_cache_dir(dir: &Path, max_bytes: u64) -> Result<(), String> {
    let Some(root) = canonical_map_tile_root(dir)? else {
        return Ok(());
    };
    let mut files = Vec::new();
    collect_map_tile_files(&root, &root, &mut files)?;
    let mut total = files.iter().map(|file| file.bytes).sum::<u64>();
    if total <= max_bytes {
        return Ok(());
    }

    files.sort_by_key(|file| file.modified);
    for file in files {
        if total <= max_bytes {
            break;
        }
        let Some(relative) = file.path.strip_prefix(&root).ok() else {
            continue;
        };
        let Some(path) = existing_map_tile_path(&root, relative, false) else {
            continue;
        };
        match std::fs::remove_file(path) {
            Ok(()) => total = total.saturating_sub(file.bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                total = total.saturating_sub(file.bytes);
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}

fn touch_map_tile_file(path: &Path) {
    if path
        .metadata()
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < MAP_TILE_TOUCH_INTERVAL)
    {
        return;
    }
    let Ok(file) = std::fs::File::options().write(true).open(path) else {
        return;
    };
    let _ = file.set_times(std::fs::FileTimes::new().set_modified(SystemTime::now()));
}

#[derive(Debug)]
struct MapTileFile {
    path: PathBuf,
    bytes: u64,
    modified: SystemTime,
}

fn collect_map_tile_files(
    root: &Path,
    dir: &Path,
    files: &mut Vec<MapTileFile>,
) -> Result<(), String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.to_string()),
        };
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.to_string()),
        };
        if file_type.is_symlink() {
            continue;
        }
        let Some(relative) = path.strip_prefix(root).ok() else {
            continue;
        };
        if file_type.is_dir() {
            if let Some(path) = existing_map_tile_path(root, relative, true) {
                collect_map_tile_files(root, &path, files)?;
            }
        } else if file_type.is_file()
            && path.extension().and_then(|value| value.to_str()) == Some("png")
        {
            if let Some(path) = existing_map_tile_path(root, relative, false) {
                let metadata = match std::fs::metadata(&path) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.to_string()),
                };
                files.push(MapTileFile {
                    path,
                    bytes: metadata.len(),
                    modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_signature_validation_rejects_truncated_or_foreign_data() {
        assert!(is_png(b"\x89PNG\r\n\x1a\nrest"));
        assert!(!is_png(b"\x89PNG"));
        assert!(!is_png(b"<html>error</html>"));
    }

    #[test]
    fn identical_tiles_share_the_same_fetch_lock() {
        let tile = TileCoord {
            z: 8,
            x: 227,
            y: 100,
        };
        assert!(std::ptr::eq(
            map_tile_fetch_lock(tile),
            map_tile_fetch_lock(tile)
        ));
    }

    #[test]
    fn map_tile_cache_path_uses_slippy_layout() {
        let runtime = AppRuntime::initialize();
        let path = runtime
            .map_tile_cache_path(TileCoord {
                z: 8,
                x: 227,
                y: 100,
            })
            .unwrap();
        assert!(path.ends_with(Path::new("map-tiles").join("8").join("227").join("100.png")));
    }

    #[test]
    fn map_tile_directory_creation_revalidates_existing_directories() {
        let temp = tempfile::tempdir().expect("temp dir");
        let existing = temp.path().join("shared");
        std::fs::create_dir(&existing).expect("create shared directory");

        create_map_tile_directory(&existing).expect("accept concurrent directory creator");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let linked = temp.path().join("linked");
            symlink(&existing, &linked).expect("create directory symlink");
            assert!(create_map_tile_directory(&linked).is_err());
        }
    }

    #[test]
    fn writes_and_reads_owned_map_tiles() {
        let temp = tempfile::tempdir().expect("temp dir");
        let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        let tile = TileCoord {
            z: 8,
            x: 227,
            y: 100,
        };
        let bytes = b"\x89PNG\r\n\x1a\nfixture";

        runtime.write_map_tile(tile, bytes).expect("write tile");

        assert_eq!(
            runtime.cached_map_tile(tile).as_deref(),
            Some(bytes.as_slice())
        );
    }

    #[cfg(unix)]
    #[test]
    fn map_tile_cache_does_not_follow_symlinked_files_or_directories() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("temp dir");
        let runtime = AppRuntime::initialize_in(&temp.path().join("runtime"));
        let cache_dir = runtime.cache_dir("map-tiles").unwrap();
        let tile = TileCoord {
            z: 8,
            x: 227,
            y: 100,
        };
        let png = b"\x89PNG\r\n\x1a\nfixture";
        let outside_file = temp.path().join("outside.png");
        std::fs::write(&outside_file, png).expect("write outside tile");
        let tile_path = cache_dir.join(tile_cache_relative_path(tile));
        std::fs::create_dir_all(tile_path.parent().unwrap()).expect("create tile parent");
        symlink(&outside_file, &tile_path).expect("create tile symlink");

        assert!(runtime.cached_map_tile(tile).is_none());
        evict_map_tile_cache_dir(&cache_dir, 0).expect("evict cache");
        assert!(tile_path.exists());
        assert!(outside_file.exists());

        let linked_tile = TileCoord {
            z: 9,
            x: 227,
            y: 100,
        };
        let outside_dir = temp.path().join("outside-dir");
        let outside_tile = outside_dir.join(tile_cache_relative_path(linked_tile));
        std::fs::create_dir_all(outside_tile.parent().unwrap()).expect("create outside parent");
        let outside_bytes = b"outside-owned-data";
        std::fs::write(&outside_tile, outside_bytes).expect("write outside directory tile");
        let linked_root = cache_dir.join("9");
        symlink(&outside_dir, &linked_root).expect("create cache directory symlink");

        assert!(runtime.cached_map_tile(linked_tile).is_none());
        assert!(runtime.write_map_tile(linked_tile, png).is_err());
        evict_map_tile_cache_dir(&cache_dir, 0).expect("evict cache");
        assert!(linked_root.exists());
        assert_eq!(std::fs::read(&outside_tile).unwrap(), outside_bytes);
    }

    #[test]
    fn concurrent_sibling_tiles_create_shared_cache_directories() {
        use std::sync::{Arc, Barrier};

        let temp = tempfile::tempdir().expect("temp dir");
        let runtime = Arc::new(AppRuntime::initialize_in(&temp.path().join("runtime")));
        let barrier = Arc::new(Barrier::new(8));
        let bytes = b"\x89PNG\r\n\x1a\nfixture";
        let writers = (0..8)
            .map(|y| {
                let runtime = Arc::clone(&runtime);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    runtime.write_map_tile(TileCoord { z: 8, x: 227, y }, bytes)
                })
            })
            .collect::<Vec<_>>();

        for writer in writers {
            writer
                .join()
                .expect("join tile writer")
                .expect("write tile");
        }
        for y in 0..8 {
            assert_eq!(
                runtime
                    .cached_map_tile(TileCoord { z: 8, x: 227, y })
                    .as_deref(),
                Some(bytes.as_slice())
            );
        }
    }

    #[test]
    fn tile_cache_eviction_removes_oldest_files() {
        let temp = tempfile::tempdir().expect("temp dir");
        let old = temp.path().join("8/1/1.png");
        let new = temp.path().join("8/1/2.png");
        std::fs::create_dir_all(old.parent().unwrap()).expect("create old parent");
        std::fs::create_dir_all(new.parent().unwrap()).expect("create new parent");
        std::fs::write(&old, vec![1; 8]).expect("write old");
        std::fs::write(&new, vec![2; 8]).expect("write new");
        // Explicit times: file systems stamp writes with a coarse clock, so back-to-back writes
        // can share an mtime and make the eviction order depend on directory order.
        for (path, secs) in [(&old, 1_000), (&new, 2_000)] {
            std::fs::File::options()
                .write(true)
                .open(path)
                .expect("open tile")
                .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs))
                .expect("set tile time");
        }

        evict_map_tile_cache_dir(temp.path(), 8).expect("evict");

        assert!(!old.exists());
        assert!(new.exists());
    }

    #[test]
    fn touch_map_tile_file_refreshes_lru_timestamp() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("8/227/100.png");
        std::fs::create_dir_all(path.parent().unwrap()).expect("create parent");
        std::fs::write(&path, [1, 2, 3]).expect("write tile");
        let old_time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .expect("open tile")
            .set_times(std::fs::FileTimes::new().set_modified(old_time))
            .expect("set old time");

        touch_map_tile_file(&path);

        let refreshed = path
            .metadata()
            .expect("metadata")
            .modified()
            .expect("mtime");
        assert!(refreshed > old_time);
    }
}
