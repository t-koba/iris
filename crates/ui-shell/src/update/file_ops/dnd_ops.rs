use super::*;
use crate::i18n::tr;

pub fn current_dnd_operation(state: &AppState) -> Option<DndOperation> {
    let target = state.dnd_state.target()?;
    let target_dir = dnd_target_directory(state, target).ok().flatten()?;

    match &state.dnd_state {
        DndState::Dragging { sources, .. } => {
            let sources: Vec<ObjectRef> = sources
                .iter()
                .map(|entry| entry.object_ref.clone())
                .collect();

            if sources.is_empty() {
                None
            } else {
                Some(app_runtime().dnd_operation_for_drop(
                    &sources,
                    &target_dir,
                    state.keyboard_modifiers,
                ))
            }
        }
        DndState::ExternalDragging { source_paths, .. } => {
            if source_paths.is_empty() {
                None
            } else {
                Some(app_runtime().dnd_operation_for_paths(
                    source_paths,
                    &target_dir,
                    state.keyboard_modifiers,
                ))
            }
        }
        DndState::Pressed { .. } | DndState::Idle => None,
    }
}

pub fn perform_dnd_drop(state: &mut AppState) -> Task<Message> {
    let (source_entries, target) = match &state.dnd_state {
        DndState::Dragging {
            sources,
            target: Some(target),
        } => (sources.clone(), target.clone()),
        _ => {
            state.dnd_state = DndState::Idle;
            return Task::none();
        }
    };

    state.dnd_state = DndState::Idle;

    let target_dir = match dnd_target_directory(state, &target) {
        Ok(Some(path)) => path,
        Ok(None) => return Task::none(),
        Err(error) => return Task::done(Message::OpenObjectCompleted(Err(error))),
    };

    let source_refs: Vec<ObjectRef> = source_entries
        .iter()
        .map(|entry| entry.object_ref.clone())
        .collect();

    if source_refs.is_empty() {
        return Task::none();
    }

    let operation =
        app_runtime().dnd_operation_for_drop(&source_refs, &target_dir, state.keyboard_modifiers);

    if matches!(operation, DndOperation::Link) {
        warn(state, "dnd-link-unsupported");
        return Task::none();
    }

    let is_move = matches!(operation, DndOperation::Move);

    let mut items = Vec::new();
    let mut skipped = 0usize;

    for entry in source_entries {
        let source_path = PathBuf::from(&entry.object_ref.display_path);

        if is_pointless_drop(&source_path, entry.is_dir, &target_dir, is_move) {
            skipped += 1;
            continue;
        }

        let destination =
            match app_runtime().transfer_destination_for_source(&target_dir, &entry.object_ref) {
                Ok(path) => path,
                Err(error) => return Task::done(Message::OpenObjectCompleted(Err(error))),
            };
        items.push(pending_transfer_item(entry.object_ref, destination));
    }

    if skipped > 0 {
        warn(state, "dnd-skipped-items");
    }

    start_pending_file_operation(state, items, is_move)
}

pub fn perform_external_drop(
    state: &mut AppState,
    source_paths: Vec<PathBuf>,
    target: Option<DndTarget>,
) -> Task<Message> {
    let target = target.unwrap_or(DndTarget::PaneDirectory {
        pane: state.active_pane,
    });
    let target_dir = match dnd_target_directory(state, &target) {
        Ok(Some(path)) => path,
        Ok(None) => return Task::none(),
        Err(error) => return Task::done(Message::OpenObjectCompleted(Err(error))),
    };

    if source_paths.is_empty() {
        return Task::none();
    }

    let operation =
        app_runtime().dnd_operation_for_paths(&source_paths, &target_dir, state.keyboard_modifiers);

    if matches!(operation, DndOperation::Link) {
        warn(state, "dnd-link-unsupported");
        return Task::none();
    }

    let is_move = matches!(operation, DndOperation::Move);
    let mut items = Vec::new();
    let mut skipped = 0usize;
    let mut failed = 0usize;

    for source_path in source_paths {
        // External drags carry only paths, not the identity of a selected Drive item.
        if is_move
            && crate::runtime::is_google_drive_backend_id(
                &app_runtime().backend_id_for_path(&source_path),
            )
        {
            failed += 1;
            continue;
        }
        let is_dir = source_path.is_dir();
        if is_pointless_drop(&source_path, is_dir, &target_dir, is_move) {
            skipped += 1;
            continue;
        }

        let source = match app_runtime().object_ref_for_drop_path(&source_path) {
            Ok(source) => source,
            Err(_) => {
                failed += 1;
                continue;
            }
        };

        let destination = match app_runtime().transfer_destination_for_source(&target_dir, &source)
        {
            Ok(path) => path,
            Err(_) => {
                failed += 1;
                continue;
            }
        };
        items.push(pending_transfer_item(source, destination));
    }

    if skipped > 0 {
        warn(state, "dnd-skipped-items");
    }

    if failed > 0 {
        warn(state, "dnd-failed-items");
    }

    start_pending_file_operation(state, items, is_move)
}

fn dnd_target_directory(state: &AppState, target: &DndTarget) -> Result<Option<PathBuf>, String> {
    let directory = match target {
        DndTarget::PaneDirectory { pane } => state.pane_checked(*pane).and_then(|pane| {
            let current_path = pane.current_path.as_str();
            (!current_path.is_empty()).then(|| PathBuf::from(current_path))
        }),
        DndTarget::Entry { pane, key } => {
            let entry = state
                .pane_checked(*pane)
                .and_then(|pane| pane.entry_by_object_key(key));
            if let Some(entry) = entry {
                entry
                    .object_ref
                    .ensure_operable()
                    .map_err(|error| error.to_string())?;
                (entry.is_dir && !entry.is_inaccessible)
                    .then(|| PathBuf::from(&entry.object_ref.display_path))
            } else {
                None
            }
        }
    };
    Ok(directory)
}

/// A move into the folder the item is already in does nothing, and a folder cannot be copied
/// or moved into itself.
fn is_pointless_drop(source: &Path, is_dir: bool, target_dir: &Path, is_move: bool) -> bool {
    (is_move && source.parent() == Some(target_dir)) || (is_dir && target_dir.starts_with(source))
}

/// A warning notification whose title and body are `{key}-title` and `{key}-body`.
fn warn(state: &mut AppState, key: &str) {
    state.add_notification(
        NotificationSeverity::Warning,
        tr(&format!("{key}-title")),
        tr(&format!("{key}-body")),
        vec![NotificationAction::Dismiss],
    );
}

#[cfg(all(test, unix))]
#[test]
fn drop_preserves_the_exact_folder_and_filename() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("photo\\");
    let folder = temp.path().join("album ");
    std::fs::write(&source, b"image").unwrap();
    std::fs::create_dir(&folder).unwrap();
    let mut state = AppState::default();
    state.pane_mut(0).current_path = folder.to_str().unwrap().to_owned();
    let _ = perform_external_drop(
        &mut state,
        vec![source],
        Some(DndTarget::PaneDirectory { pane: 0 }),
    );
    let pending = state.pending_operation.unwrap();
    assert_eq!(
        Path::new(&pending.items[0].destination_path),
        folder.join("photo\\")
    );
}

#[cfg(test)]
fn listed_entry(path: &Path, is_dir: bool) -> iris_core_domain::types::list::ListEntry {
    let object_ref = app_runtime().object_ref_for_drop_path(path).unwrap();
    iris_core_domain::types::list::ListEntry::new(
        object_ref,
        path.file_name().unwrap().to_string_lossy().into_owned(),
        is_dir,
    )
}

#[cfg(test)]
#[test]
fn drop_acts_on_the_pressed_files_after_the_listing_reorders() {
    let temp = tempfile::tempdir().unwrap();
    let alpha = temp.path().join("alpha.txt");
    let beta = temp.path().join("beta.txt");
    let dest = temp.path().join("dest");
    std::fs::write(&alpha, b"a").unwrap();
    std::fs::write(&beta, b"b").unwrap();
    std::fs::create_dir(&dest).unwrap();
    let alpha_entry = listed_entry(&alpha, false);
    let beta_entry = listed_entry(&beta, false);

    let mut state = AppState::default();
    state.pane_mut(0).entries = vec![alpha_entry.clone(), beta_entry];
    state.pane_mut(0).current_path = dest.to_string_lossy().into_owned();
    state.dnd_state = DndState::Dragging {
        sources: vec![alpha_entry],
        target: Some(DndTarget::PaneDirectory { pane: 0 }),
    };
    // A refresh during the drag reorders the rows.
    state.pane_mut(0).entries.reverse();

    let _ = perform_dnd_drop(&mut state);
    let pending = state.pending_operation.expect("drop queues a transfer");
    assert_eq!(pending.items.len(), 1);
    assert_eq!(
        pending.items[0].source.display_path,
        alpha.to_string_lossy()
    );
    assert_eq!(
        Path::new(&pending.items[0].destination_path),
        dest.join("alpha.txt")
    );
}

#[cfg(test)]
#[test]
fn folder_drop_target_follows_identity_after_the_listing_reorders() {
    let temp = tempfile::tempdir().unwrap();
    let first_dir = temp.path().join("first");
    let second_dir = temp.path().join("second");
    std::fs::create_dir(&first_dir).unwrap();
    std::fs::create_dir(&second_dir).unwrap();
    let first = listed_entry(&first_dir, true);
    let second = listed_entry(&second_dir, true);

    let mut state = AppState::default();
    state.pane_mut(0).entries = vec![first.clone(), second];
    let target = DndTarget::Entry {
        pane: 0,
        key: first.object_ref.key.clone(),
    };
    state.pane_mut(0).entries.reverse();

    assert_eq!(
        dnd_target_directory(&state, &target).unwrap(),
        Some(first_dir)
    );
}
