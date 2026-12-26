use super::*;

pub(super) fn sort_visible_indices_by(
    entries: &[ListEntry],
    indices: &mut [EntryIndex],
    sort_key: SortKey,
    sort_order: SortOrder,
) {
    match (sort_key, sort_order) {
        (SortKey::Name, SortOrder::Ascending) => {
            indices
                .sort_by(|left, right| compare_entries(entries, *left, *right, compare_name_asc));
        }
        (SortKey::Name, SortOrder::Descending) => {
            indices
                .sort_by(|left, right| compare_entries(entries, *left, *right, compare_name_desc));
        }
        (SortKey::Date | SortKey::ModifiedDate, SortOrder::Ascending) => {
            indices.sort_by_cached_key(|index| {
                entries
                    .get(entry_offset(*index))
                    .map(|entry| (file_group_key(entry), entry.mtime, *index))
            });
        }
        (SortKey::Date | SortKey::ModifiedDate, SortOrder::Descending) => {
            indices.sort_by_cached_key(|index| {
                entries
                    .get(entry_offset(*index))
                    .map(|entry| (file_group_key(entry), Reverse(entry.mtime), *index))
            });
        }
        (SortKey::CreatedDate, SortOrder::Ascending) => {
            indices.sort_by_cached_key(|index| {
                entries
                    .get(entry_offset(*index))
                    .map(|entry| (file_group_key(entry), entry.ctime, *index))
            });
        }
        (SortKey::CreatedDate, SortOrder::Descending) => {
            indices.sort_by_cached_key(|index| {
                entries
                    .get(entry_offset(*index))
                    .map(|entry| (file_group_key(entry), Reverse(entry.ctime), *index))
            });
        }
        (SortKey::Size, SortOrder::Ascending) => {
            indices.sort_by_cached_key(|index| {
                entries
                    .get(entry_offset(*index))
                    .map(|entry| (file_group_key(entry), entry.size, *index))
            });
        }
        (SortKey::Size, SortOrder::Descending) => {
            indices.sort_by_cached_key(|index| {
                entries
                    .get(entry_offset(*index))
                    .map(|entry| (file_group_key(entry), Reverse(entry.size), *index))
            });
        }
        (SortKey::FileType, SortOrder::Ascending) => {
            indices
                .sort_by(|left, right| compare_entries(entries, *left, *right, compare_type_asc));
        }
        (SortKey::FileType, SortOrder::Descending) => {
            indices
                .sort_by(|left, right| compare_entries(entries, *left, *right, compare_type_desc));
        }
    }
}

pub(super) fn merge_visible_indices_by(
    entries: &[ListEntry],
    visible_indices: &mut Vec<EntryIndex>,
    incoming_indices: Vec<EntryIndex>,
    sort_key: SortKey,
    sort_order: SortOrder,
) {
    if visible_indices.is_empty() {
        *visible_indices = incoming_indices;
        return;
    }
    if incoming_indices.is_empty() {
        return;
    }

    let existing_indices = std::mem::take(visible_indices);
    let mut merged = Vec::with_capacity(existing_indices.len() + incoming_indices.len());
    let mut existing_position = 0;
    let mut incoming_position = 0;

    while existing_position < existing_indices.len() && incoming_position < incoming_indices.len() {
        let existing_index = existing_indices[existing_position];
        let incoming_index = incoming_indices[incoming_position];
        if compare_visible_indices(
            entries,
            existing_index,
            incoming_index,
            sort_key,
            sort_order,
        ) != Ordering::Greater
        {
            merged.push(existing_index);
            existing_position += 1;
        } else {
            merged.push(incoming_index);
            incoming_position += 1;
        }
    }

    merged.extend_from_slice(&existing_indices[existing_position..]);
    merged.extend_from_slice(&incoming_indices[incoming_position..]);
    *visible_indices = merged;
}

pub(super) fn compare_visible_indices(
    entries: &[ListEntry],
    left_index: EntryIndex,
    right_index: EntryIndex,
    sort_key: SortKey,
    sort_order: SortOrder,
) -> Ordering {
    match (
        entries.get(entry_offset(left_index)),
        entries.get(entry_offset(right_index)),
    ) {
        (Some(left), Some(right)) => compare_entry_order(left, right, sort_key, sort_order)
            .then_with(|| left_index.cmp(&right_index)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => left_index.cmp(&right_index),
    }
}

pub(super) fn compare_entry_order(
    left: &ListEntry,
    right: &ListEntry,
    sort_key: SortKey,
    sort_order: SortOrder,
) -> Ordering {
    match (sort_key, sort_order) {
        (SortKey::Name, SortOrder::Ascending) => compare_name_asc(left, right),
        (SortKey::Name, SortOrder::Descending) => compare_name_desc(left, right),
        (SortKey::Date | SortKey::ModifiedDate, SortOrder::Ascending) => {
            compare_grouped_entries(left, right).then_with(|| left.mtime.cmp(&right.mtime))
        }
        (SortKey::Date | SortKey::ModifiedDate, SortOrder::Descending) => {
            compare_grouped_entries(left, right).then_with(|| right.mtime.cmp(&left.mtime))
        }
        (SortKey::CreatedDate, SortOrder::Ascending) => {
            compare_grouped_entries(left, right).then_with(|| left.ctime.cmp(&right.ctime))
        }
        (SortKey::CreatedDate, SortOrder::Descending) => {
            compare_grouped_entries(left, right).then_with(|| right.ctime.cmp(&left.ctime))
        }
        (SortKey::Size, SortOrder::Ascending) => {
            compare_grouped_entries(left, right).then_with(|| left.size.cmp(&right.size))
        }
        (SortKey::Size, SortOrder::Descending) => {
            compare_grouped_entries(left, right).then_with(|| right.size.cmp(&left.size))
        }
        (SortKey::FileType, SortOrder::Ascending) => compare_type_asc(left, right),
        (SortKey::FileType, SortOrder::Descending) => compare_type_desc(left, right),
    }
}

pub(super) fn compare_entries(
    entries: &[ListEntry],
    left_index: EntryIndex,
    right_index: EntryIndex,
    compare: fn(&ListEntry, &ListEntry) -> Ordering,
) -> Ordering {
    match (
        entries.get(entry_offset(left_index)),
        entries.get(entry_offset(right_index)),
    ) {
        (Some(left), Some(right)) => compare(left, right),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => left_index.cmp(&right_index),
    }
}

pub(super) fn compare_name_asc(left: &ListEntry, right: &ListEntry) -> Ordering {
    compare_grouped_entries(left, right)
        .then_with(|| left.sort_name_key.cmp(&right.sort_name_key))
        .then_with(|| left.name.cmp(&right.name))
        .then_with(|| {
            left.object_ref
                .display_path
                .cmp(&right.object_ref.display_path)
        })
}

pub(super) fn compare_name_desc(left: &ListEntry, right: &ListEntry) -> Ordering {
    compare_grouped_entries(left, right)
        .then_with(|| right.sort_name_key.cmp(&left.sort_name_key))
        .then_with(|| right.name.cmp(&left.name))
        .then_with(|| {
            right
                .object_ref
                .display_path
                .cmp(&left.object_ref.display_path)
        })
}

pub(super) fn compare_type_asc(left: &ListEntry, right: &ListEntry) -> Ordering {
    compare_grouped_entries(left, right)
        .then_with(|| left.sort_extension_key.cmp(&right.sort_extension_key))
        .then_with(|| left.sort_name_key.cmp(&right.sort_name_key))
        .then_with(|| {
            left.object_ref
                .display_path
                .cmp(&right.object_ref.display_path)
        })
}

pub(super) fn compare_type_desc(left: &ListEntry, right: &ListEntry) -> Ordering {
    compare_grouped_entries(left, right)
        .then_with(|| right.sort_extension_key.cmp(&left.sort_extension_key))
        .then_with(|| right.sort_name_key.cmp(&left.sort_name_key))
        .then_with(|| {
            right
                .object_ref
                .display_path
                .cmp(&left.object_ref.display_path)
        })
}

pub(super) fn compare_grouped_entries(left: &ListEntry, right: &ListEntry) -> Ordering {
    file_group_key(left).cmp(&file_group_key(right))
}

pub(super) fn file_group_key(entry: &ListEntry) -> u8 {
    u8::from(!entry.is_dir)
}

pub(super) fn matches_name(entry: &ListEntry, model: &FilterModel) -> bool {
    model.text.trim().is_empty()
        || iris_search::filter::fuzzy_name_score(&entry.name, &model.text).is_some()
}

pub(super) fn entry_matches_model(entry: &ListEntry, model: &FilterModel) -> bool {
    if !matches_name(entry, model) {
        return false;
    }
    if !model.kinds.is_empty() && !model.kinds.contains(&list_entry_kind(entry)) {
        return false;
    }
    if let Some(range) = &model.size {
        let Some(size) = entry.size else {
            return false;
        };
        if !range.contains(size) {
            return false;
        }
    }
    if let Some(range) = &model.date {
        let Some(mtime) = entry.mtime.map(iris_search::walker::system_time_to_secs) else {
            return false;
        };
        if !range.contains(mtime) {
            return false;
        }
    }
    match model.gps {
        GpsFilter::Any | GpsFilter::Absent => {}
        GpsFilter::Present | GpsFilter::Bounds(_) => return false,
    }
    model.camera.is_none() && model.lens.is_none()
}

pub(crate) fn list_entry_kind(entry: &ListEntry) -> IndexedKind {
    if entry.is_type_known {
        IndexedKind::for_path(&entry.name, entry.is_dir)
    } else {
        IndexedKind::Other
    }
}
