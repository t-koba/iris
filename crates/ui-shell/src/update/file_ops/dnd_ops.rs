use super::*;
use crate::i18n::tr;

// The internal selection is frozen at press; external paths can only be
// appended until the drag ends. Neither view nor hint authorizes a drop.
pub(in crate::update) fn refresh_dnd_hint(state: &mut AppState) -> Option<Task<Message>> {
    let count = match &state.dnd_state {
        DndState::Dragging { sources, .. } => sources.len(),
        DndState::ExternalDragging { source_paths, .. } => source_paths.len(),
        _ => {
            state.dnd_hint.destination = None;
            state.dnd_hint.operation = None;
            return None;
        }
    };
    let directory = state
        .dnd_state
        .target()
        .filter(|_| count != 0)
        .and_then(|target| dnd_target_directory(state, target).ok().flatten());
    let hint = &mut state.dnd_hint;
    let key = directory.map(|dir| (dir, count));
    let forced = crate::runtime::forced_dnd_operation(state.keyboard_modifiers);
    if forced.is_none() && hint.destination == key && key.is_some() {
        return None;
    }
    hint.destination = None;
    hint.operation = None;
    let key = key?;
    hint.operation = forced;
    if hint.operation.is_some() || hint.pending {
        return None;
    }
    let paths: Vec<PathBuf> = match &state.dnd_state {
        DndState::Dragging { sources, .. } => sources
            .iter()
            .map(|e| PathBuf::from(&e.object_ref.display_path))
            .collect(),
        DndState::ExternalDragging { source_paths, .. } => source_paths.clone(),
        _ => return None,
    };
    let directory = key.0.clone();
    hint.destination = Some(key);
    hint.pending = true;
    Some(Task::perform(
        async move {
            tokio::task::spawn_blocking(move || {
                app_runtime().dnd_operation_for_paths(paths, &directory, Default::default())
            })
            .await
            .ok()
        },
        Message::DragDefault,
    ))
}

pub fn perform_dnd_drop(state: &mut AppState) -> Task<Message> {
    let DndState::Dragging {
        sources: source_entries,
        target: Some(target),
    } = std::mem::take(&mut state.dnd_state)
    else {
        return Task::none();
    };

    let target_dir = match dnd_target_directory(state, &target) {
        Ok(Some(path)) => path,
        Ok(None) => return Task::none(),
        Err(error) => return Task::done(Message::OpenObjectCompleted(Err(error))),
    };

    if source_entries.is_empty() {
        return Task::none();
    }
    let operation = app_runtime().dnd_operation_for_paths(
        source_entries
            .iter()
            .map(|entry| &entry.object_ref.display_path),
        &target_dir,
        state.keyboard_modifiers,
    );

    if matches!(operation, DndOperation::Link) {
        warn(state, "dnd-link-unsupported");
        return Task::none();
    }

    let is_move = matches!(operation, DndOperation::Move);

    let mut items = Vec::new();
    let mut skipped = 0usize;

    for entry in source_entries {
        let source_path = Path::new(&entry.object_ref.display_path);

        if is_pointless_drop(source_path, entry.is_dir, &target_dir, is_move) {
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
    drop: crate::input::dnd::ExternalDrop,
) -> Task<Message> {
    let target_dir = match drop.directory {
        Ok(Some(path)) => path,
        Ok(None) => return Task::none(),
        Err(error) => return Task::done(Message::OpenObjectCompleted(Err(error))),
    };
    // A refresh can remove a folder or navigation can replace a pane.
    if !matches!(dnd_target_directory(state, &drop.target), Ok(Some(path)) if path == target_dir) {
        return Task::none();
    }
    let mut seen = std::collections::HashSet::new();
    let source_paths: Vec<_> = drop
        .paths
        .iter()
        .filter(|path| seen.insert(*path))
        .collect();
    let operation =
        app_runtime().dnd_operation_for_paths(&source_paths, &target_dir, drop.modifiers);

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
                &app_runtime().backend_id_for_path(source_path),
            )
        {
            failed += 1;
            continue;
        }
        let is_dir = source_path.is_dir();
        if is_pointless_drop(source_path, is_dir, &target_dir, is_move) {
            skipped += 1;
            continue;
        }

        let source = match app_runtime().object_ref_for_drop_path(source_path) {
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

pub(in crate::update) fn dnd_target_directory(
    state: &AppState,
    target: &DndTarget,
) -> Result<Option<PathBuf>, String> {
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

#[cfg(test)]
#[test]
fn external_drop_keeps_copy_modifier_and_exact_target_until_commit() {
    use crate::update::interactions::handle;
    use iced::{keyboard::Modifiers, window};
    let temp = tempfile::tempdir().unwrap();
    let name = if cfg!(unix) { "photo\\" } else { "photo" };
    let source = temp.path().join(name);
    let folder = temp
        .path()
        .join(if cfg!(unix) { "album " } else { "album" });
    std::fs::write(&source, b"image").unwrap();
    std::fs::create_dir(&folder).unwrap();
    let mut state = AppState::default();
    state.pane_mut(0).current_path = folder.to_str().unwrap().to_owned();
    let copy = if cfg!(target_os = "macos") {
        Modifiers::ALT
    } else {
        Modifiers::CTRL
    };
    let window = window::Id::unique();
    let dropped = || Message::WindowEvent(window, window::Event::FileDropped(source.clone()));
    let _ = handle(&mut state, Message::ModifiersChanged(copy));
    let _ = handle(&mut state, dropped());
    let first = state.pending_external_drop_token;
    let _ = handle(&mut state, Message::ModifiersChanged(Modifiers::default()));
    state.active_pane = 1;
    let _ = handle(&mut state, dropped());
    let _ = handle(&mut state, Message::CommitExternalDrop(first));
    assert!(state.pending_operation.is_none());
    let last = state.pending_external_drop_token;
    let _ = handle(&mut state, Message::CommitExternalDrop(last));
    let pending = state.pending_operation.unwrap();
    assert!(!pending.is_move);
    assert_eq!(pending.items.len(), 1);
    assert_eq!(
        Path::new(&pending.items[0].destination_path),
        folder.join(name)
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
    let folder = listed_entry(&dest, true);
    let target = DndTarget::Entry {
        pane: 0,
        key: folder.object_ref.key.clone(),
    };
    state.pane_mut(0).entries = vec![alpha_entry, beta_entry, folder];
    state.pane_mut(0).current_path = temp.path().to_string_lossy().into_owned();
    use crate::update::interactions::handle;
    let press = Message::DragStart { pane: 0, index: 0 };
    let release = Message::EntryReleased { pane: 0, index: 0 };
    let _ = handle(&mut state, press.clone());
    let _ = handle(&mut state, release.clone());
    assert!(state.pane(0).selected_indices.contains(&0));
    let _ = handle(&mut state, press);
    let _ = handle(&mut state, Message::DragHover(target));
    let _ = handle(
        &mut state,
        Message::DragHover(DndTarget::PaneDirectory { pane: 0 }),
    );
    // A refresh reorders the rows before the pointer crosses the drag threshold.
    state.pane_mut(0).entries.reverse();
    let _ = handle(&mut state, Message::MouseMoved(iced::Point::new(24., 24.)));
    let _ = handle(
        &mut state,
        Message::DragLeave(DndTarget::PaneDirectory { pane: 1 }),
    );
    let _ = handle(&mut state, release);
    let _ = handle(&mut state, Message::ResizeEnd);
    assert!(matches!(state.dnd_state, DndState::Idle));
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
fn late_move_hint_cannot_follow_the_pointer_to_another_folder() {
    use crate::update::update;
    let mut state = AppState::default();
    state.pane_mut(0).current_path = "first".into();
    state.pane_mut(1).current_path = "second".into();
    state.dnd_state = DndState::ExternalDragging {
        source_paths: vec!["photo".into()],
        target: None,
    };
    for pane in [0, 1] {
        let _ = update(
            &mut state,
            Message::DragHover(DndTarget::PaneDirectory { pane }),
        );
    }
    let _ = update(&mut state, Message::DragDefault(Some(DndOperation::Move)));
    assert_eq!(state.dnd_hint.operation, None);
    let _ = update(&mut state, Message::DragDefault(Some(DndOperation::Copy)));
    assert_eq!(state.dnd_hint.operation, Some(DndOperation::Copy));
}
