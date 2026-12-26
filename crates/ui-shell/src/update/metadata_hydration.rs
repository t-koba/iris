use crate::messages::{EntryMetadataUpdate, Message, PaneMessage};
use crate::runtime::{app_runtime, BackendErrorGuidance};
use crate::state::{list_entry_kind, AppState, SortKey};
use crate::update::thumbnail::visible_index_range;
use iced::Task;
use iris_core_domain::types::list::ListEntry;
use iris_core_domain::types::metadata::{MetadataLevel, MetadataResult};
use iris_core_domain::types::object::ObjectRef;
use std::sync::Arc;

const METADATA_HYDRATION_OVERSCAN: usize = 64;
const METADATA_HYDRATION_BATCH_LIMIT: usize = 160;

pub(crate) fn schedule_visible_metadata_hydration(
    state: &mut AppState,
    pane_idx: usize,
) -> Task<Message> {
    let targets = reserve_metadata_targets(state, pane_idx);
    if targets.is_empty() {
        return Task::none();
    }

    let listing = state.pane(pane_idx).metadata_listing.clone();
    let guidance = app_runtime().backend_error_guidance();
    Task::perform(hydrate_metadata(targets, guidance), move |updates| {
        Message::Pane(pane_idx, PaneMessage::MetadataHydrated(listing, updates))
    })
}

pub(crate) fn apply_metadata_hydration(
    state: &mut AppState,
    pane_idx: usize,
    updates: Vec<EntryMetadataUpdate>,
) -> Task<Message> {
    let mut updated_indices = Vec::new();
    let mut has_updates = false;

    {
        let pane = state.pane_mut(pane_idx);
        let metadata_sort = metadata_affects_sort_order(pane.sort_key);
        let metadata_filter = metadata_affects_visible_projection(pane);
        for update in updates {
            pane.metadata_hydration_inflight
                .remove(&update.object_ref.key);
            let Some((index, entry)) = pane.entry_mut_by_object_key(&update.object_ref.key) else {
                continue;
            };
            has_updates = true;

            match update.result {
                Ok(metadata) => {
                    let old_kind = list_entry_kind(entry);
                    let old_is_dir = entry.is_dir || !entry.is_type_known;
                    let old_size = entry.size;
                    apply_metadata_to_entry(entry, metadata);
                    let new_kind = list_entry_kind(entry);
                    let new_is_dir = entry.is_dir || !entry.is_type_known;
                    let new_size = entry.size;
                    if metadata_sort
                        || metadata_filter
                        || old_is_dir != new_is_dir
                        || old_kind != new_kind
                    {
                        updated_indices.push(index);
                    }
                    app_runtime().cache_list_entry_metadata(
                        &entry.object_ref,
                        if entry.is_dir && entry.is_type_known {
                            None
                        } else {
                            entry.size
                        },
                        entry.mtime,
                        None,
                    );
                    pane.facet_counts
                        .remove_values(old_kind, old_is_dir, old_size);
                    pane.facet_counts.add_values(new_kind, new_is_dir, new_size);
                }
                Err(_) => {
                    entry.is_inaccessible = true;
                }
            }
        }

        pane.update_visible_entries(&updated_indices);
    }

    if has_updates {
        return schedule_visible_metadata_hydration(state, pane_idx);
    }

    Task::none()
}

fn metadata_affects_sort_order(sort_key: SortKey) -> bool {
    matches!(
        sort_key,
        SortKey::Date | SortKey::ModifiedDate | SortKey::CreatedDate | SortKey::Size
    )
}

fn metadata_affects_visible_projection(pane: &crate::state::PaneState) -> bool {
    pane.filter_model.size.is_some() || pane.filter_model.date.is_some()
}

fn reserve_metadata_targets(state: &mut AppState, pane_idx: usize) -> Vec<ObjectRef> {
    let pane = state.pane(pane_idx);
    let need_values =
        metadata_affects_sort_order(pane.sort_key) || metadata_affects_visible_projection(pane);
    let visible_len = pane.visible_indices().len();
    let (first, last) = visible_index_range(state, pane_idx, visible_len);
    let start = first.saturating_sub(METADATA_HYDRATION_OVERSCAN);
    let end = (last + METADATA_HYDRATION_OVERSCAN).min(visible_len);
    let pane = state.pane_mut(pane_idx);
    let mut targets = Vec::new();
    // Keep visible rows responsive even while sorting or filtering a large folder.
    let scan = need_values || !pane.filter_model.kinds.is_empty();
    let background_end = if scan { pane.entries.len() } else { 0 };
    for (pos, background) in (start..end)
        .map(|i| (i, false))
        .chain((pane.metadata_scan_start..background_end).map(|i| (i, true)))
    {
        if pane.metadata_hydration_inflight.len() >= METADATA_HYDRATION_BATCH_LIMIT {
            break;
        }
        // Rows missing filter values may not be visible until their stat arrives.
        // Storage is append-only for this listing; sorting changes only indices.
        let index = if background {
            pane.metadata_scan_start = pos + 1;
            pos
        } else {
            pane.visible_indices()[pos] as usize
        };
        let entry = &pane.entries[index];
        if !entry.metadata_pending()
            || (background
                && ((!need_values && entry.is_type_known) || !pane.metadata_candidate(entry)))
        {
            continue;
        }
        if pane
            .metadata_hydration_inflight
            .insert(entry.object_ref.key.clone())
        {
            targets.push(entry.object_ref.clone());
        }
    }
    targets
}

async fn hydrate_metadata(
    targets: Vec<ObjectRef>,
    guidance: Arc<BackendErrorGuidance>,
) -> Vec<EntryMetadataUpdate> {
    app_runtime()
        .stat_objects(targets, &guidance)
        .await
        .into_iter()
        .map(|(object_ref, result)| EntryMetadataUpdate { object_ref, result })
        .collect()
}

fn apply_metadata_to_entry(entry: &mut ListEntry, metadata: MetadataResult) {
    entry.metadata_level = metadata.level.max(MetadataLevel::L1);
    entry.is_dir = metadata.is_dir;
    entry.is_type_known = metadata.is_type_known;
    entry.size = if metadata.is_dir && metadata.is_type_known {
        None
    } else {
        metadata.size
    };
    entry.mtime = metadata.mtime;
    entry.ctime = metadata.ctime;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::synthetic_remote_entry;
    use iris_core_domain::types::object::{BackendId, ObjectKey, StableId};

    fn entry(path: &str, index: usize, level: MetadataLevel) -> ListEntry {
        let name = format!("file-{index}.txt");
        ListEntry {
            metadata_level: level,
            ..ListEntry::new(
                ObjectRef {
                    context: None,
                    local_path_is_lossy: false,
                    key: ObjectKey {
                        backend_id: BackendId("local".to_string()),
                        stable_id: StableId(format!("stable-{index}")),
                    },
                    parent_stable_id: None,
                    display_path: path.to_string(),
                },
                name,
                false,
            )
        }
    }

    #[test]
    fn metadata_projection_updates_match_full_rebuild() {
        fn state_with_filtered_sizes() -> AppState {
            let mut state = AppState::default();
            let pane = state.pane_mut(0);
            pane.sort_key = SortKey::Size;
            let mut entries = (0..4)
                .map(|index| entry("/remote", index, MetadataLevel::L0))
                .collect::<Vec<_>>();
            entries[0].metadata_level = MetadataLevel::L1;
            entries[0].size = Some(10);
            entries[2].metadata_level = MetadataLevel::L1;
            entries[2].size = Some(30);
            pane.replace_entries(entries);
            pane.set_filter_query("size:>20".to_string());
            pane.selected_indices.insert(2);
            pane.focused_index = Some(2);
            pane.selection_anchor_key = pane.entry_object_key(2).cloned();
            state
        }

        fn apply_size(pane: &mut crate::state::PaneState, index: usize, size: u64) {
            apply_metadata_to_entry(
                &mut pane.entries[index],
                MetadataResult {
                    level: MetadataLevel::L1,
                    is_dir: false,
                    is_type_known: true,
                    size: Some(size),
                    mtime: None,
                    ctime: None,
                    content_type: None,
                    etag: None,
                },
            );
        }

        let mut incremental = state_with_filtered_sizes();
        let mut reference = state_with_filtered_sizes();
        let changed_indices = [3, 1, 2, 1];
        for (size, index) in [(25, 1), (5, 2), (25, 3)] {
            apply_size(incremental.pane_mut(0), index, size);
            apply_size(reference.pane_mut(0), index, size);
        }

        incremental
            .pane_mut(0)
            .update_visible_entries(&changed_indices);
        reference.pane_mut(0).rebuild_visible_indices();

        let incremental = incremental.pane(0);
        let reference = reference.pane(0);
        assert_eq!(incremental.visible_indices(), reference.visible_indices());
        assert_eq!(incremental.visible_indices(), &[1, 3]);
        assert_eq!(incremental.selected_indices, reference.selected_indices);
        assert_eq!(incremental.focused_index, reference.focused_index);
        assert_eq!(
            incremental.selection_anchor_key,
            reference.selection_anchor_key
        );
        for index in 0..4 {
            assert_eq!(
                incremental.visible_position(index),
                reference.visible_position(index)
            );
        }
    }

    #[test]
    fn unknown_metadata_updates_keep_available_file_data_and_uncertainty() {
        let mut entry = entry("/remote/unknown.jpg", 0, MetadataLevel::L0);
        apply_metadata_to_entry(
            &mut entry,
            MetadataResult {
                level: MetadataLevel::L1,
                is_dir: false,
                is_type_known: false,
                size: Some(23),
                mtime: Some(std::time::SystemTime::UNIX_EPOCH),
                ctime: None,
                content_type: None,
                etag: None,
            },
        );

        assert!(!entry.is_type_known);
        assert!(!entry.is_inaccessible);
        assert_eq!(entry.size, Some(23));
        assert_eq!(entry.mtime, Some(std::time::SystemTime::UNIX_EPOCH));
        assert!(!entry.metadata_pending());
    }

    #[test]
    fn visible_pending_metadata_targets_skip_hydrated_and_inflight_entries() {
        let mut state = AppState::default();
        state.window_height = 200.0;
        state.pane_mut(0).entries = vec![
            entry("/tmp/a.txt", 0, MetadataLevel::L0),
            entry("/tmp/b.txt", 1, MetadataLevel::L1),
            entry("/tmp/c.txt", 2, MetadataLevel::L0),
        ];
        state.pane_mut(0).rebuild_visible_indices();
        let inflight_key = state.pane(0).entries[2].object_ref.key.clone();
        state
            .pane_mut(0)
            .metadata_hydration_inflight
            .insert(inflight_key);

        let targets = reserve_metadata_targets(&mut state, 0);

        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].display_path, "/tmp/a.txt");
    }

    #[test]
    fn metadata_hydration_tracks_and_updates_same_name_objects_independently() {
        let mut state = AppState::default();
        let path = "remote:/current/same.txt";
        let mut first = synthetic_remote_entry(path, "first");
        first.metadata_level = MetadataLevel::L0;
        let mut second = synthetic_remote_entry(path, "second");
        second.metadata_level = MetadataLevel::L0;
        let first_key = first.object_ref.key.clone();
        let second_ref = second.object_ref.clone();
        state.pane_mut(0).replace_entries(vec![first, second]);
        let _ = schedule_visible_metadata_hydration(&mut state, 0);
        assert_eq!(
            state.pane(0).metadata_hydration_inflight,
            [first_key.clone(), second_ref.key.clone()]
                .into_iter()
                .collect()
        );

        let mut stale_ref = second_ref.clone();
        stale_ref.key.backend_id = BackendId("synthetic:other".into());
        let updates =
            [(second_ref, 20), (stale_ref, 10)].map(|(object_ref, size)| EntryMetadataUpdate {
                object_ref,
                result: Ok(MetadataResult {
                    level: MetadataLevel::L1,
                    is_dir: false,
                    is_type_known: true,
                    size: Some(size),
                    mtime: None,
                    ctime: None,
                    content_type: None,
                    etag: None,
                }),
            });
        let _ = apply_metadata_hydration(&mut state, 0, Vec::from(updates));

        let pane = state.pane(0);
        assert_eq!(pane.entries[0].metadata_level, MetadataLevel::L0);
        assert_eq!(pane.entries[0].size, None);
        assert_eq!(pane.entries[1].metadata_level, MetadataLevel::L1);
        assert_eq!(pane.entries[1].size, Some(20));
        assert_eq!(
            pane.metadata_hydration_inflight,
            [first_key].into_iter().collect()
        );
    }

    #[test]
    fn late_stat_cannot_fail_a_reloaded_row_or_retire_its_new_request() {
        let mut state = AppState::default();
        let row = entry("same.txt", 0, MetadataLevel::L0);
        let pane = state.pane_mut(0);
        pane.replace_entries(vec![row.clone()]);
        let old = pane.metadata_listing.clone();
        pane.metadata_hydration_inflight
            .insert(row.object_ref.key.clone());
        pane.replace_entries(vec![row.clone()]);
        assert!(pane
            .metadata_hydration_inflight
            .insert(row.object_ref.key.clone()));
        let failure = EntryMetadataUpdate {
            object_ref: row.object_ref.clone(),
            result: Err("old stat failed".into()),
        };
        let _ = crate::update::pane::handle_pane_message(
            &mut state,
            0,
            PaneMessage::MetadataHydrated(old, vec![failure]),
        );
        assert!(state.pane(0).entries[0].metadata_pending());
        assert!(state
            .pane(0)
            .metadata_hydration_inflight
            .contains(&row.object_ref.key));
    }

    #[test]
    fn apply_metadata_hydration_rebuilds_projection_when_size_filter_changes() {
        let mut state = AppState::default();
        state
            .pane_mut(0)
            .replace_entries(vec![entry("/tmp/a.txt", 0, MetadataLevel::L0)]);
        state.pane_mut(0).set_filter_query("size:>10".to_string());
        assert!(state.pane(0).visible_indices().is_empty());

        let mut targets = reserve_metadata_targets(&mut state, 0);
        let object_ref = targets.pop().expect("size filter must stat hidden rows");
        let _ = apply_metadata_hydration(
            &mut state,
            0,
            vec![EntryMetadataUpdate {
                object_ref,
                result: Ok(MetadataResult {
                    level: MetadataLevel::L1,
                    is_dir: false,
                    is_type_known: true,
                    size: Some(20),
                    mtime: None,
                    ctime: None,
                    content_type: None,
                    etag: None,
                }),
            }],
        );

        assert_eq!(state.pane(0).visible_indices(), &[0]);
    }

    #[test]
    fn apply_metadata_hydration_updates_entry_kind_and_grid_projection() {
        let mut state = AppState::default();
        state
            .pane_mut(0)
            .replace_entries(vec![entry("/tmp/link-to-dir", 0, MetadataLevel::L0)]);

        let object_ref = state.pane(0).entries[0].object_ref.clone();
        let _ = apply_metadata_hydration(
            &mut state,
            0,
            vec![EntryMetadataUpdate {
                object_ref,
                result: Ok(MetadataResult {
                    level: MetadataLevel::L1,
                    is_dir: true,
                    is_type_known: true,
                    size: Some(20),
                    mtime: None,
                    ctime: None,
                    content_type: None,
                    etag: None,
                }),
            }],
        );

        let pane = state.pane(0);
        assert!(pane.entries[0].is_dir);
        assert_eq!(pane.entries[0].size, None);
        assert_eq!(pane.visible_folder_indices(), &[0]);
        assert!(pane.visible_file_indices().is_empty());
    }
}
