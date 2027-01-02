use super::cache::touch_thumbnail_cache_entry;
use super::candidates::{
    collect_desired_paths, collect_missing_candidates, pane_is_scrolling_fast,
};
use super::support::{
    backend_type_from_backend_id, generate_one_thumbnail, is_remote_backend_type,
    preview_throttled_thumbnail_backend,
};
use super::*;
use iris_thumb_preview::scheduler::recommended_workers_for_backend;

pub fn generate_thumbnails(state: &mut AppState) -> Task<Message> {
    if state.thumbnail_generation_queue.is_empty() {
        return Task::none();
    }
    let blocked = preview_throttled_thumbnail_backend(state);
    let desired = collect_desired_paths(state);
    let mut slots = std::collections::HashMap::new();
    let mut tasks = Vec::new();
    // Resolve against the current viewport, never a saved row number or the
    // whole listing. Hard links are separate requests with their own paths.
    let mut queue = std::mem::take(&mut state.thumbnail_generation_queue);
    queue.retain(|key| {
        let Some((current, &(pane, index))) = desired.get_key_value(key) else {
            return false;
        };
        if state.thumbnail_cache.contains_key(key) {
            touch_thumbnail_cache_entry(state, key);
            return false;
        }
        if state.thumbnail_inflight.contains_key(key) || state.thumbnail_unsupported.contains(key) {
            return false;
        }
        let backend = backend_type_from_backend_id(&current.object_key.backend_id);
        let remaining = slots.entry(backend).or_insert_with(|| {
            let mut limit = recommended_workers_for_backend(backend);
            if blocked.as_deref() == Some(backend) {
                limit = (limit / 2).max(1);
            }
            limit.saturating_sub(
                state
                    .thumbnail_inflight
                    .values()
                    .filter(|job| job.backend == backend)
                    .count(),
            )
        });
        if *remaining == 0 {
            return true;
        }
        let Some(entry) = state.pane(pane).entry(index) else {
            return false;
        };
        let object = entry.object_ref.clone();
        let content_type = mime_guess::from_path(key.path())
            .first()
            .map(|mime| mime.to_string());
        let job = crate::state::ThumbnailJob::new(backend.to_owned());
        let token = job.token.clone();
        let key = key.clone();
        state.thumbnail_inflight.insert(key.clone(), job);
        *remaining -= 1;
        tasks.push(Task::perform(
            generate_one_thumbnail(object, content_type, token.clone()),
            move |result| Message::ThumbnailFinished(key, token, result),
        ));
        false
    });
    state.thumbnail_generation_queue = queue;
    Task::batch(tasks)
}

/// The viewport plus prefetch margin bounds pending work. Replacing this
/// sorted list also promotes nearby requests that have become visible.
pub fn seed_thumbnail_generation_queue(state: &mut AppState) {
    state.thumbnail_generation_queue = collect_missing_candidates(state);
}

pub fn sync_thumbnail_generation_queue(state: &mut AppState) {
    let desired = collect_desired_paths(state);
    let fast_scrolling = (0..2).any(|pane| pane_is_scrolling_fast(state, pane));
    // Finish remote requests across ordinary scroll changes to populate cache,
    // but free their slots for the new viewport during a fast scroll.
    state.thumbnail_inflight.retain(|key, job| {
        desired.contains_key(key) || (!fast_scrolling && is_remote_backend_type(&job.backend))
    });
    seed_thumbnail_generation_queue(state);
}

#[cfg(test)]
mod tests {
    use super::*;
    use iris_core_domain::types::metadata::MetadataLevel;
    use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};

    fn image_entry(path: &str) -> ListEntry {
        let name = Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(path)
            .to_string();
        ListEntry {
            metadata_level: MetadataLevel::L1,
            size: Some(1),
            ..ListEntry::new(
                ObjectRef {
                    context: None,
                    local_path_is_lossy: false,
                    key: ObjectKey {
                        backend_id: BackendId("local".to_string()),
                        stable_id: StableId(path.to_string()),
                    },
                    parent_stable_id: None,
                    display_path: path.to_string(),
                },
                name,
                false,
            )
        }
    }

    fn remote_image_entry(path: &str) -> ListEntry {
        let mut entry = image_entry(path);
        entry.object_ref.key.backend_id = BackendId("smb".to_string());
        entry
    }

    #[test]
    fn sync_drops_filtered_requests() {
        let mut state = AppState::default();
        state.window_height = 400.0;
        {
            let pane = state.pane_mut(0);
            pane.view_mode = ViewMode::Grid;
            pane.entries = vec![image_entry("/tmp/keep-photo.jpg")];
            pane.rebuild_visible_indices();
        }
        seed_thumbnail_generation_queue(&mut state);
        assert_eq!(state.thumbnail_generation_queue.len(), 1);

        state.pane_mut(0).set_filter_query("missing".to_string());
        sync_thumbnail_generation_queue(&mut state);

        assert!(state.thumbnail_generation_queue.is_empty());
    }

    #[test]
    fn generate_thumbnails_creates_one_task_per_visible_hard_link() {
        let mut state = AppState::default();
        state.window_height = 400.0;
        let first = image_entry("/tmp/first-photo.jpg");
        let mut second = image_entry("/tmp/second-photo.jpg");
        second.object_ref.key = first.object_ref.key.clone();
        for index in 0..2 {
            let pane = state.pane_mut(index);
            pane.view_mode = ViewMode::Grid;
            pane.entries = vec![first.clone(), second.clone()];
            pane.rebuild_visible_indices();
        }

        seed_thumbnail_generation_queue(&mut state);
        let first_key = ThumbnailCacheKey::from_entry(&first);
        let second_key = ThumbnailCacheKey::from_entry(&second);
        assert_eq!(state.thumbnail_generation_queue.len(), 2);
        let _tasks = generate_thumbnails(&mut state);

        assert!(state.thumbnail_inflight.contains_key(&first_key));
        assert!(state.thumbnail_inflight.contains_key(&second_key));
        assert!(!state.thumbnail_generation_queue.contains(&first_key));
        assert!(!state.thumbnail_generation_queue.contains(&second_key));
    }

    #[test]
    fn generate_thumbnails_skips_filtered_out_hard_links() {
        let mut state = AppState::default();
        state.window_height = 400.0;
        let shown = image_entry("/tmp/shown-photo.jpg");
        let mut hidden = image_entry("/tmp/hidden-photo.jpg");
        hidden.object_ref.key = shown.object_ref.key.clone();
        {
            let pane = state.pane_mut(0);
            pane.view_mode = ViewMode::Grid;
            pane.entries = vec![hidden.clone(), shown.clone()];
            pane.rebuild_visible_indices();
            pane.set_filter_query("shown".to_string());
        }

        seed_thumbnail_generation_queue(&mut state);
        let shown_key = ThumbnailCacheKey::from_entry(&shown);
        let hidden_key = ThumbnailCacheKey::from_entry(&hidden);
        assert!(state.thumbnail_generation_queue.contains(&shown_key));
        assert!(!state.thumbnail_generation_queue.contains(&hidden_key));

        let _tasks = generate_thumbnails(&mut state);

        assert!(state.thumbnail_inflight.contains_key(&shown_key));
        assert!(!state.thumbnail_inflight.contains_key(&hidden_key));
    }

    #[test]
    fn fast_scroll_cancels_stale_remote_jobs_and_releases_visible_slots() {
        let mut state = AppState::default();
        state.window_width = 800.0;
        state.window_height = 400.0;
        let entries = (0..100)
            .map(|index| remote_image_entry(&format!("/share/photo-{index:03}.jpg")))
            .collect::<Vec<_>>();
        {
            let pane = state.pane_mut(0);
            pane.view_mode = ViewMode::Grid;
            pane.entries = entries.clone();
            pane.rebuild_visible_indices();
            pane.focused_index = Some(80);
        }
        prepare_grid_view(&mut state, 0);

        let stale_keys = entries
            .iter()
            .take(16)
            .map(ThumbnailCacheKey::from_entry)
            .collect::<Vec<_>>();
        let desired = collect_desired_paths(&state);
        assert!(stale_keys.iter().all(|key| !desired.contains_key(key)));

        let mut stale_tokens = Vec::new();
        for key in &stale_keys {
            let job = crate::state::ThumbnailJob::new("smb".into());
            stale_tokens.push(job.token.clone());
            state.thumbnail_inflight.insert(key.clone(), job);
        }
        let local_entry = image_entry("/share/local-stale.jpg");
        let local_key = ThumbnailCacheKey::from_entry(&local_entry);
        let local_job = crate::state::ThumbnailJob::new("local".into());
        let local_token = local_job.token.clone();
        state.thumbnail_inflight.insert(local_key, local_job);

        // Ordinary scrolling preserves remote work for reuse, while the
        // existing policy already cancels stale local jobs.
        sync_thumbnail_generation_queue(&mut state);
        assert!(stale_tokens.iter().all(|token| !token.is_cancelled()));
        assert!(local_token.is_cancelled());

        {
            let pane = state.pane_mut(0);
            pane.scroll_velocity_y = 3_000.0;
            pane.last_scroll_at = Some(std::time::Instant::now());
        }
        sync_thumbnail_generation_queue(&mut state);
        assert!(stale_tokens.iter().all(|token| token.is_cancelled()));
        assert!(stale_keys
            .iter()
            .all(|key| !state.thumbnail_inflight.contains_key(key)));

        let desired = collect_desired_paths(&state);
        assert!(!desired.is_empty(), "fast viewport has no image candidates");
        let _tasks = generate_thumbnails(&mut state);
        assert!(state
            .thumbnail_inflight
            .keys()
            .any(|key| desired.contains_key(key)));
    }

    #[test]
    fn remote_backend_types_cover_sftp_and_cloud_providers() {
        for backend in [
            "sftp",
            "webdav",
            "google-drive",
            "smb",
            "nfs",
            "s3",
            "pcloud",
        ] {
            assert!(is_remote_backend_type(backend), "{backend}");
        }
        assert!(!is_remote_backend_type("local"));
    }

    #[test]
    fn failed_thumbnail_does_not_retry_before_queued_alias() {
        use crate::messages::Message;
        use crate::update::update;

        let mut state = AppState::default();
        state.window_height = 400.0;
        let first = image_entry("/tmp/first-photo.jpg");
        let mut second = image_entry("/tmp/second-photo.jpg");
        second.object_ref.key = first.object_ref.key.clone();
        {
            let pane = state.pane_mut(0);
            pane.view_mode = ViewMode::Grid;
            pane.entries = vec![first.clone(), second.clone()];
            pane.rebuild_visible_indices();
        }

        seed_thumbnail_generation_queue(&mut state);
        // Leave one worker slot for the two aliases.
        for i in 1..recommended_workers_for_backend("local") {
            let other = image_entry(&format!("/tmp/running-{i}.jpg"));
            state.thumbnail_inflight.insert(
                ThumbnailCacheKey::from_entry(&other),
                crate::state::ThumbnailJob::new("local".into()),
            );
        }
        let _ = generate_thumbnails(&mut state);
        let first_key = ThumbnailCacheKey::from_entry(&first);
        let second_key = ThumbnailCacheKey::from_entry(&second);
        assert_eq!(state.thumbnail_generation_queue.len(), 1);
        let failed = if state.thumbnail_inflight.contains_key(&first_key) {
            first_key.clone()
        } else {
            second_key.clone()
        };
        let other = if failed == first_key {
            second_key.clone()
        } else {
            first_key.clone()
        };
        assert!(state.thumbnail_inflight.contains_key(&failed));

        let token = state.thumbnail_inflight[&failed].token.clone();
        let _ = update(
            &mut state,
            Message::ThumbnailFinished(
                failed.clone(),
                token,
                crate::messages::ThumbnailTaskOutcome::Failed,
            ),
        );

        assert!(!state.thumbnail_inflight.contains_key(&failed));
        assert!(state.thumbnail_inflight.contains_key(&other));
    }
}
