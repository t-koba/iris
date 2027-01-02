use super::*;
use std::collections::HashSet;

fn remove_thumbnail_cache_entry(state: &mut AppState, key: &ThumbnailCacheKey) {
    if let Some(entry) = state.thumbnail_cache.remove(key) {
        state.thumbnail_cache_bytes = state.thumbnail_cache_bytes.saturating_sub(entry.memory_len);
        state.thumbnail_cache_lru.remove(key);
    }
}

fn remove_oldest_thumbnail_cache_entry(state: &mut AppState) -> bool {
    let Some(oldest) = state.thumbnail_cache_lru.pop_front() else {
        return false;
    };
    remove_thumbnail_cache_entry(state, &oldest);
    true
}

fn enforce_thumbnail_cache_limits(state: &mut AppState) {
    while (state.thumbnail_cache.len() > MAX_THUMBNAIL_CACHE_ITEMS
        || state.thumbnail_cache_bytes > state.thumbnail_cache_limit_bytes)
        && remove_oldest_thumbnail_cache_entry(state)
    {}
}

pub fn trim_thumbnail_cache_to_limits(state: &mut AppState) {
    enforce_thumbnail_cache_limits(state);
}

pub fn trim_thumbnail_cache_to_memory_budget(state: &mut AppState) {
    trim_thumbnail_cache_for_memory_request(state, 0);
}

pub fn trim_thumbnail_cache_for_memory_request(state: &mut AppState, bytes: usize) {
    let budget = iris_core_domain::memory_budget::MemoryBudget::global();
    trim_thumbnail_cache_for_memory_request_with_budget(state, bytes, &budget);
}

fn trim_thumbnail_cache_for_memory_request_with_budget(
    state: &mut AppState,
    bytes: usize,
    budget: &iris_core_domain::memory_budget::MemoryBudget,
) {
    while budget.allocated_bytes().saturating_add(bytes) > budget.cap_bytes()
        && remove_oldest_thumbnail_cache_entry(state)
    {}
}

pub fn clear_thumbnail_cache(state: &mut AppState) {
    stop_thumbnail_work(state);
    state.thumbnail_cache.clear();
    state.thumbnail_cache_lru.clear();
    state.thumbnail_cache_bytes = 0;
    state.thumbnail_unsupported.clear();
}

pub fn invalidate_changed_thumbnail_entries(
    state: &mut AppState,
    pane_idx: usize,
    new_entries: &[ListEntry],
) {
    let previous = &state.pane(pane_idx).entries;
    if previous.is_empty() || new_entries.is_empty() {
        return;
    }
    // Path equality is byte exact, including on normalization-sensitive shares.
    let revisions = new_entries
        .iter()
        .map(|entry| {
            (
                (&entry.object_ref.key, &entry.object_ref.display_path),
                (entry.size, entry.mtime, entry.is_dir, entry.is_symlink),
            )
        })
        .collect::<std::collections::HashMap<_, _>>();
    let stale_keys = previous
        .iter()
        .filter(|entry| {
            revisions
                .get(&(&entry.object_ref.key, &entry.object_ref.display_path))
                .is_some_and(|&stamp| {
                    stamp != (entry.size, entry.mtime, entry.is_dir, entry.is_symlink)
                })
        })
        .map(ThumbnailCacheKey::from_entry)
        .collect();
    discard_thumbnails(state, stale_keys);
}

fn discard_thumbnails(state: &mut AppState, stale_keys: HashSet<ThumbnailCacheKey>) {
    if stale_keys.is_empty() {
        return;
    }

    for key in &stale_keys {
        remove_thumbnail_cache_entry(state, key);
    }
    state
        .thumbnail_inflight
        .retain(|key, _| !stale_keys.contains(key));
    state
        .thumbnail_unsupported
        .retain(|key| !stale_keys.contains(key));
    state
        .thumbnail_generation_queue
        .retain(|key| !stale_keys.contains(key));
}

pub fn stop_thumbnail_work(state: &mut AppState) {
    state.thumbnail_generation_queue.clear();
    state.thumbnail_inflight.clear();
}

pub fn insert_thumbnail_cache(
    state: &mut AppState,
    key: ThumbnailCacheKey,
    thumbnail: ThumbnailData,
) {
    insert_thumbnail_cache_with_budget(
        state,
        key,
        thumbnail,
        iris_core_domain::memory_budget::MemoryBudget::global(),
    );
}

fn insert_thumbnail_cache_with_budget(
    state: &mut AppState,
    key: ThumbnailCacheKey,
    thumbnail: ThumbnailData,
    budget: std::sync::Arc<iris_core_domain::memory_budget::MemoryBudget>,
) {
    state.thumbnail_unsupported.remove(&key);
    let ThumbnailData { handle, memory_len } = thumbnail;
    remove_thumbnail_cache_entry(state, &key);
    let memory_permit = loop {
        if let Some(permit) = budget.try_acquire(memory_len) {
            break permit;
        }
        let Some(oldest) = state.thumbnail_cache_lru.pop_front() else {
            return;
        };
        if let Some(entry) = state.thumbnail_cache.remove(&oldest) {
            state.thumbnail_cache_bytes =
                state.thumbnail_cache_bytes.saturating_sub(entry.memory_len);
        }
    };
    let entry = CachedThumbnail {
        handle,
        memory_len,
        _memory_permit: memory_permit,
    };
    state.thumbnail_cache.insert(key.clone(), entry);
    state.thumbnail_cache_lru.touch(key);
    state.thumbnail_cache_bytes += memory_len;
    enforce_thumbnail_cache_limits(state);
}

pub fn touch_thumbnail_cache_entry(state: &mut AppState, key: &ThumbnailCacheKey) {
    if state.thumbnail_cache.contains_key(key) {
        state.thumbnail_cache_lru.touch(key.clone());
    }
}

pub fn thumbnail_cache_key_is_current(state: &AppState, key: &ThumbnailCacheKey) -> bool {
    // An object key is not necessarily unique: hard links share one object
    // identity while appearing under different paths. The pane index lists
    // every alias; the exact full key (path and revision stamp) still decides.
    state.active_panes().into_iter().any(|pane| {
        pane.any_entry_for_object_key(&key.object_key, |entry| {
            ThumbnailCacheKey::from_entry(entry) == *key
        })
    })
}

/// Prunes the cache to the entries shown in any pane. Borrow listing keys;
/// only stale work and cache entries need owned keys across the mutation.
pub fn prune_thumbnail_cache(state: &mut AppState) {
    let candidates = state
        .thumbnail_cache
        .keys()
        .chain(state.thumbnail_inflight.keys())
        .chain(&state.thumbnail_unsupported)
        .chain(&state.thumbnail_generation_queue)
        .map(|key| ((&key.object_key, &key.path, key.size, key.mtime), key))
        .collect::<std::collections::HashMap<_, _>>();
    // Each candidate is checked against the rows for its own object identity
    // instead of scanning both listings once per prune.
    let stale: std::collections::HashSet<ThumbnailCacheKey> = candidates
        .values()
        .filter(|key| {
            let key = **key;
            !state.active_panes().into_iter().any(|pane| {
                pane.any_entry_for_object_key(&key.object_key, |entry| {
                    ThumbnailCacheKey::from_entry(entry) == *key
                })
            })
        })
        .map(|key| (*key).clone())
        .collect();
    discard_thumbnails(state, stale);
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::widget::image as iced_image;

    use iris_core_domain::types::object::{BackendId, ObjectKey, StableId};
    use std::time::{Duration, SystemTime};

    fn thumbnail(memory_len: usize) -> ThumbnailData {
        ThumbnailData {
            handle: iced_image::Handle::from_bytes(Vec::new()),
            memory_len,
        }
    }

    fn key(path: &str, size: u64) -> ThumbnailCacheKey {
        ThumbnailCacheKey {
            object_key: ObjectKey {
                backend_id: BackendId("local".into()),
                stable_id: StableId(path.to_string()),
            },
            path: path.to_string(),
            size: Some(size),
            mtime: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(size)),
        }
    }

    fn entry(path: &str, size: u64) -> ListEntry {
        ListEntry {
            size: Some(size),
            mtime: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(size)),
            ..crate::test_support::local_entry(path, false)
        }
    }

    #[test]
    fn thumbnail_cache_touch_preserves_recent_entry_during_eviction() {
        let mut state = AppState::default();
        state.thumbnail_cache_limit_bytes = 2;

        let a = key("/tmp/a.jpg", 1);
        let b = key("/tmp/b.jpg", 1);
        let c = key("/tmp/c.jpg", 1);

        insert_thumbnail_cache(&mut state, a.clone(), thumbnail(1));
        insert_thumbnail_cache(&mut state, b.clone(), thumbnail(1));
        touch_thumbnail_cache_entry(&mut state, &a);
        insert_thumbnail_cache(&mut state, c.clone(), thumbnail(1));

        assert!(state.thumbnail_cache.contains_key(&a));
        assert!(!state.thumbnail_cache.contains_key(&b));
        assert!(state.thumbnail_cache.contains_key(&c));
        assert_eq!(state.thumbnail_cache_bytes, 2);
    }

    #[test]
    fn thumbnail_cache_evicts_against_shared_memory_budget() {
        let budget = std::sync::Arc::new(iris_core_domain::memory_budget::MemoryBudget::new(
            128 * 1024,
        ));
        let mut state = AppState::default();
        state.thumbnail_cache_limit_bytes = usize::MAX;
        let first = key("/tmp/first.jpg", 1);
        let second = key("/tmp/second.jpg", 2);

        insert_thumbnail_cache_with_budget(
            &mut state,
            first.clone(),
            thumbnail(96 * 1024),
            std::sync::Arc::clone(&budget),
        );
        insert_thumbnail_cache_with_budget(
            &mut state,
            second.clone(),
            thumbnail(96 * 1024),
            std::sync::Arc::clone(&budget),
        );

        assert!(!state.thumbnail_cache.contains_key(&first));
        assert!(state.thumbnail_cache.contains_key(&second));
        assert_eq!(budget.allocated_bytes(), 96 * 1024);
        clear_thumbnail_cache(&mut state);
        assert_eq!(budget.allocated_bytes(), 0);
    }

    #[test]
    fn memory_pressure_evicts_only_the_lru_bytes_needed_for_a_request() {
        let budget = std::sync::Arc::new(iris_core_domain::memory_budget::MemoryBudget::new(64));
        let mut state = AppState::default();
        state.thumbnail_cache_limit_bytes = usize::MAX;
        let old = key("/tmp/old.jpg", 1);
        let recent = key("/tmp/recent.jpg", 1);
        insert_thumbnail_cache_with_budget(
            &mut state,
            old.clone(),
            thumbnail(16),
            std::sync::Arc::clone(&budget),
        );
        insert_thumbnail_cache_with_budget(
            &mut state,
            recent.clone(),
            thumbnail(16),
            std::sync::Arc::clone(&budget),
        );
        let unrelated = budget.try_acquire(8).expect("other active allocation");

        trim_thumbnail_cache_for_memory_request_with_budget(&mut state, 32, &budget);

        assert!(!state.thumbnail_cache.contains_key(&old));
        assert!(state.thumbnail_cache.contains_key(&recent));
        assert_eq!(state.thumbnail_cache_bytes, 16);
        assert_eq!(budget.allocated_bytes(), 24);
        let requested = budget
            .try_acquire(32)
            .expect("requested allocation now fits");
        drop(requested);
        drop(unrelated);
        clear_thumbnail_cache(&mut state);
        assert_eq!(budget.allocated_bytes(), 0);
    }

    #[tokio::test]
    async fn blocked_decode_budget_request_reclaims_lru_cache_and_resumes() {
        let budget = std::sync::Arc::new(iris_core_domain::memory_budget::MemoryBudget::new(64));
        let mut state = AppState::default();
        state.thumbnail_cache_limit_bytes = usize::MAX;
        let old = key("/tmp/old.jpg", 1);
        let recent = key("/tmp/recent.jpg", 1);
        insert_thumbnail_cache_with_budget(
            &mut state,
            old.clone(),
            thumbnail(16),
            std::sync::Arc::clone(&budget),
        );
        insert_thumbnail_cache_with_budget(
            &mut state,
            recent.clone(),
            thumbnail(16),
            std::sync::Arc::clone(&budget),
        );

        let waiter = tokio::spawn({
            let budget = std::sync::Arc::clone(&budget);
            async move { budget.acquire(40).await }
        });
        let requested = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            budget.wait_for_reclaim_request(),
        )
        .await
        .expect("blocked decode should request cache reclamation");
        assert_eq!(requested, 40);
        trim_thumbnail_cache_for_memory_request_with_budget(&mut state, requested, &budget);

        assert!(!state.thumbnail_cache.contains_key(&old));
        assert!(state.thumbnail_cache.contains_key(&recent));
        let permit = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("decode should resume after cache eviction")
            .expect("decode waiter")
            .expect("memory permit");
        assert_eq!(budget.allocated_bytes(), 56);
        drop(permit);
        clear_thumbnail_cache(&mut state);
        assert_eq!(budget.allocated_bytes(), 0);
    }

    #[test]
    fn clear_thumbnail_cache_resets_lru() {
        let mut state = AppState::default();
        insert_thumbnail_cache(&mut state, key("/tmp/a.jpg", 1), thumbnail(1));
        assert!(!state.thumbnail_cache_lru.is_empty());

        clear_thumbnail_cache(&mut state);

        assert!(state.thumbnail_cache_lru.is_empty());
    }

    #[test]
    fn thumbnail_cache_touch_reuses_existing_lru_node() {
        let mut state = AppState::default();
        let cache_key = key("/tmp/a.jpg", 1);
        insert_thumbnail_cache(&mut state, cache_key.clone(), thumbnail(1));

        for _ in 0..900 {
            touch_thumbnail_cache_entry(&mut state, &cache_key);
        }

        assert!(state.thumbnail_cache.contains_key(&cache_key));
        assert_eq!(state.thumbnail_cache_lru.len(), 1);
    }

    #[test]
    fn thumbnail_cache_key_separates_reused_paths_by_stamp() {
        let mut state = AppState::default();
        let old_key = key("/tmp/a.jpg", 1);
        let new_key = key("/tmp/a.jpg", 2);

        insert_thumbnail_cache(&mut state, old_key.clone(), thumbnail(1));
        insert_thumbnail_cache(&mut state, new_key.clone(), thumbnail(1));

        assert!(state.thumbnail_cache.contains_key(&old_key));
        assert!(state.thumbnail_cache.contains_key(&new_key));
    }

    #[test]
    fn thumbnail_cache_key_current_requires_matching_stamp() {
        let mut state = AppState::default();
        state.pane_mut(0).entries = vec![entry("/tmp/a.jpg", 2)];

        assert!(!thumbnail_cache_key_is_current(
            &state,
            &key("/tmp/a.jpg", 1)
        ));
        assert!(thumbnail_cache_key_is_current(
            &state,
            &key("/tmp/a.jpg", 2)
        ));
    }

    #[test]
    fn prune_thumbnail_cache_removes_stale_tracked_keys() {
        let mut state = AppState::default();
        let current_entry = entry("/tmp/a.jpg", 1);
        let current_key = ThumbnailCacheKey::from_entry(&current_entry);
        let stale_key = key("/tmp/b.jpg", 2);
        state.pane_mut(0).replace_entries(vec![current_entry]);

        insert_thumbnail_cache(&mut state, current_key.clone(), thumbnail(1));
        insert_thumbnail_cache(&mut state, stale_key.clone(), thumbnail(1));
        state.thumbnail_inflight.insert(
            stale_key.clone(),
            crate::state::ThumbnailJob::new("local".into()),
        );
        state.thumbnail_unsupported.insert(stale_key.clone());
        state.thumbnail_generation_queue.push(stale_key.clone());

        prune_thumbnail_cache(&mut state);

        assert!(state.thumbnail_cache.contains_key(&current_key));
        assert!(!state.thumbnail_cache.contains_key(&stale_key));
        assert!(!state.thumbnail_inflight.contains_key(&stale_key));
        assert!(!state.thumbnail_unsupported.contains(&stale_key));
        assert!(!state.thumbnail_generation_queue.contains(&stale_key));
    }

    #[test]
    fn invalidation_removes_only_previous_keys_with_matching_identity() {
        // The NFC respelling changes bytes and must invalidate the previous key;
        // the canonically equivalent NFD respelling must not.
        for new_path in ["Café.jpg", "Cafe\u{301}.jpg"] {
            let mut state = AppState::default();
            let mut previous = entry("Café.jpg", 5);
            previous.object_ref.key.backend_id = BackendId("s3:bucket".into());
            let mut changed = previous.clone();
            changed.object_ref.display_path = new_path.into();
            changed.size = Some(6);
            let mut distinct = previous.clone();
            distinct.object_ref.key.stable_id = StableId("other-object".into());
            distinct.object_ref.display_path = new_path.into();
            let mut other_path = previous.clone();
            other_path.object_ref.display_path = "other.jpg".into();
            let old_key = ThumbnailCacheKey::from_entry(&previous);
            let new_key = ThumbnailCacheKey::from_entry(&changed);
            let distinct_key = ThumbnailCacheKey::from_entry(&distinct);
            let other_path_key = ThumbnailCacheKey::from_entry(&other_path);
            let keys = [&old_key, &new_key, &distinct_key, &other_path_key];
            for key in keys {
                insert_thumbnail_cache(&mut state, key.clone(), thumbnail(1));
                state
                    .thumbnail_inflight
                    .insert(key.clone(), crate::state::ThumbnailJob::new("s3".into()));
                state.thumbnail_unsupported.insert(key.clone());
                state.thumbnail_generation_queue.push(key.clone());
            }

            let should_invalidate = new_path == "Café.jpg";
            state
                .pane_mut(0)
                .replace_entries(vec![previous, distinct.clone(), other_path.clone()]);
            invalidate_changed_thumbnail_entries(&mut state, 0, &[changed, distinct, other_path]);

            for key in keys {
                let retained = key != &old_key || !should_invalidate;
                assert_eq!(state.thumbnail_cache.contains_key(key), retained);
                assert_eq!(state.thumbnail_inflight.contains_key(key), retained);
                assert_eq!(state.thumbnail_unsupported.contains(key), retained);
                assert_eq!(state.thumbnail_generation_queue.contains(key), retained);
            }
            let expected_keys = keys
                .into_iter()
                .filter(|key| *key != &old_key || !should_invalidate)
                .cloned()
                .collect::<Vec<_>>();
            assert_eq!(state.thumbnail_cache_bytes, expected_keys.len());
            assert_eq!(state.thumbnail_cache_lru.len(), expected_keys.len());
            for key in expected_keys {
                assert_eq!(state.thumbnail_cache_lru.pop_front(), Some(key));
            }
        }
    }

    #[test]
    fn current_key_accepts_every_path_of_a_shared_object() {
        let mut state = AppState::default();
        let first = entry("/tmp/first.jpg", 5);
        let mut second = entry("/tmp/second.jpg", 5);
        second.object_ref.key = first.object_ref.key.clone();
        let first_key = ThumbnailCacheKey::from_entry(&first);
        let second_key = ThumbnailCacheKey::from_entry(&second);
        assert_ne!(first_key, second_key);
        state.pane_mut(0).replace_entries(vec![first, second]);

        assert!(thumbnail_cache_key_is_current(&state, &first_key));
        assert!(thumbnail_cache_key_is_current(&state, &second_key));

        insert_thumbnail_cache(&mut state, first_key.clone(), thumbnail(1));
        insert_thumbnail_cache(&mut state, second_key.clone(), thumbnail(1));
        prune_thumbnail_cache(&mut state);
        assert!(state.thumbnail_cache.contains_key(&first_key));
        assert!(state.thumbnail_cache.contains_key(&second_key));
    }

    #[test]
    fn current_key_uses_object_identity_and_path_equality() {
        let mut state = AppState::default();
        let original = entry("Café.jpg", 5);
        let original_key = ThumbnailCacheKey::from_entry(&original);
        let mut respelled = original.clone();
        respelled.object_ref.display_path = "Cafe\u{301}.jpg".into();
        let respelled_key = ThumbnailCacheKey::from_entry(&respelled);
        let mut distinct = original.clone();
        distinct.object_ref.key.backend_id = BackendId("s3:bucket".into());
        distinct.object_ref.display_path = respelled.object_ref.display_path.clone();
        // A display-path lookup would find the distinct object instead, or miss
        // the original object entirely after a normalization-only spelling change.
        state.pane_mut(0).replace_entries(vec![distinct, respelled]);

        assert!(thumbnail_cache_key_is_current(&state, &respelled_key));
        assert!(!thumbnail_cache_key_is_current(&state, &original_key));
        let mut stale = respelled_key;
        stale.size = Some(6);
        assert!(!thumbnail_cache_key_is_current(&state, &stale));
    }
}
