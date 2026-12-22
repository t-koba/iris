use super::*;

async fn send_directory_batch(
    output: &mut iced::futures::channel::mpsc::Sender<Message>,
    pane_idx: usize,
    target: &DirectoryTarget,
    request: &Arc<()>,
    entries: Vec<ListEntry>,
) -> bool {
    output
        .send(Message::Pane(
            pane_idx,
            PaneMessage::DirectoryBatchLoaded {
                target: target.clone(),
                request: request.clone(),
                entries,
                done: false,
            },
        ))
        .await
        .is_ok()
}

type DirectorySignatureRow = (
    String,
    String,
    String,
    MetadataLevel,
    Option<u64>,
    Option<SystemTime>,
);

pub fn reset_directory_state(state: &mut AppState) {
    reset_pane_directory_state(state, 0);
    clear_thumbnail_cache(state);
    clear_preview_state(state);
    state.thumbnail_generation_queue.clear();
    state.thumbnail_generation_queued.clear();
    state.thumbnail_generation_requests.clear();
}

pub fn reset_pane_directory_state(state: &mut AppState, pane_idx: usize) {
    let pane = state.pane_mut(pane_idx);
    pane.remote_path_request = None;
    pane.directory_load_request = None;
    pane.clear_entries();
    pane.metadata_hydration_inflight.clear();
    pane.selected_indices.clear();
    pane.selection_anchor_key = None;
    pane.focused_index = None;
    pane.last_click_index = None;
    pane.last_click_at = None;
    pane.stop_recursive_filter();
    pane.load_state = PaneLoadState::Idle;
    pane.set_filter_query(String::new());
}

pub fn directory_signature(entries: &[ListEntry]) -> Vec<DirectorySignatureRow> {
    let mut signature: Vec<DirectorySignatureRow> = entries
        .iter()
        .map(|entry| {
            (
                entry.object_ref.display_path.clone(),
                entry.object_ref.key.backend_id.0.clone(),
                entry.object_ref.key.stable_id.0.clone(),
                entry.metadata_level,
                entry.size,
                entry.mtime,
            )
        })
        .collect();
    signature.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
    signature
}

/// The path a pane shows for `path`: `.` and `..` resolved lexically.
///
/// No file system access: this runs on the UI thread, and a dead network mount would block
/// `canonicalize` indefinitely. Symlinked folders keep the path they were opened through, so
/// Up returns to where the user came from.
pub fn pane_display_path(path: String) -> String {
    if app_runtime().is_virtual_display_path(&path) {
        path
    } else {
        iris_path_service::normalize_local_path(std::path::Path::new(&path))
    }
}

pub fn navigate_to_path(state: &mut AppState, path: String) -> Task<Message> {
    navigate_pane_to_path(state, 0, path)
}

pub(crate) fn navigate_pane_to_path(
    state: &mut AppState,
    pane_idx: usize,
    path: String,
) -> Task<Message> {
    navigate_to_target(state, pane_idx, pane_display_path(path).into())
}

pub(crate) fn navigate_to_target(
    state: &mut AppState,
    pane_idx: usize,
    target: DirectoryTarget,
) -> Task<Message> {
    state.pane_mut(pane_idx).push_to_history(target.clone());
    load_history_target(state, pane_idx, target)
}

pub(crate) fn load_history_target(
    state: &mut AppState,
    pane_idx: usize,
    target: DirectoryTarget,
) -> Task<Message> {
    if pane_idx == 0 {
        reset_directory_state(state);
    } else {
        reset_pane_directory_state(state, pane_idx);
    }
    let pane = state.pane_mut(pane_idx);
    pane.set_directory_target(target);
    pane.scroll_y = 0.0;
    load_current_directory(state, pane_idx)
}

pub(crate) fn load_current_directory(state: &mut AppState, pane_idx: usize) -> Task<Message> {
    let pane = state.pane_mut(pane_idx);
    let target = pane.directory_target();
    if target.display_path().is_empty() {
        return Task::none();
    }
    pane.load_state = PaneLoadState::LoadingInitial;
    let request = Arc::new(());
    pane.directory_load_request = Some(request.clone());
    let runtime = app_runtime();
    pane.breadcrumb_segments = runtime.breadcrumbs_for_directory(&target);
    if let DirectoryTarget::Path(path) = &target {
        if runtime.is_virtual_display_path(path) {
            let remote_request = Arc::new(());
            pane.remote_path_request = Some(remote_request.clone());
            let path = path.clone();
            let guidance = runtime.backend_error_guidance();
            return Task::perform(
                async move {
                    runtime
                        .resolve_typed_remote_directory(&path, &guidance)
                        .await
                },
                move |result| {
                    Message::Pane(
                        pane_idx,
                        PaneMessage::RemotePathResolved {
                            target,
                            request: remote_request,
                            result,
                        },
                    )
                },
            );
        }
    }
    load_pane_directory(pane_idx, target, state.show_hidden_files, request)
}

pub(crate) fn read_directory_task(
    target: DirectoryTarget,
    show_hidden: bool,
) -> impl std::future::Future<Output = Result<Vec<ListEntry>, String>> + Send + 'static {
    let guidance = FolderOpenGuidance::localized();
    let backend_guidance = app_runtime().backend_error_guidance();
    async move { read_directory_with_guidance(&target, show_hidden, &guidance, &backend_guidance).await }
}

async fn read_directory_with_guidance(
    target: &DirectoryTarget,
    show_hidden: bool,
    guidance: &FolderOpenGuidance,
    backend_guidance: &BackendErrorGuidance,
) -> Result<Vec<ListEntry>, String> {
    if let DirectoryTarget::Object(object) = target {
        return app_runtime()
            .read_directory_object(object, show_hidden, None, backend_guidance)
            .await;
    }

    let path = PathBuf::from(target.display_path());
    let mut rd = tokio::fs::read_dir(&path)
        .await
        .map_err(|error| folder_open_error(&error, guidance))?;

    let mut entries = Vec::new();
    let backend_id = app_runtime().backend_id_for_path(&path);
    let parent_stable_id = app_runtime().stable_id_for_path(&path);
    let mut snapshot_write =
        app_runtime().begin_directory_snapshot_for_path(path.to_string_lossy().as_ref());
    let mut snapshot_batch = Vec::with_capacity(DIRECTORY_BATCH_LIMIT);
    while let Some(de) = rd.next_entry().await.map_err(|e| e.to_string())? {
        let name = de.file_name().to_string_lossy().to_string();
        let hidden = name.starts_with('.');
        let entry = build_local_l0_entry_safe(de, name, &backend_id, &parent_stable_id).await;
        snapshot_batch.push(entry.clone());
        if snapshot_batch.len() >= DIRECTORY_BATCH_LIMIT {
            if snapshot_write.as_ref().is_some_and(|write| {
                !app_runtime().append_directory_snapshot_entries(write, &snapshot_batch)
            }) {
                snapshot_write = None;
            }
            snapshot_batch.clear();
        }
        if !show_hidden && hidden {
            continue;
        }

        entries.push(entry);
    }

    if !snapshot_batch.is_empty()
        && snapshot_write.as_ref().is_some_and(|write| {
            !app_runtime().append_directory_snapshot_entries(write, &snapshot_batch)
        })
    {
        snapshot_write = None;
    }
    if let Some(write) = snapshot_write {
        let _ = app_runtime().complete_directory_snapshot(write);
    }

    Ok(entries)
}

/// What the pane shows when a local folder cannot be listed. The pane already shows the path,
/// so the common causes get a plain sentence; anything else keeps the OS message.
pub(super) fn folder_open_error(error: &std::io::Error, guidance: &FolderOpenGuidance) -> String {
    tracing::debug!("failed to open folder: {error}");
    match error.kind() {
        std::io::ErrorKind::NotFound => guidance.not_found.clone(),
        std::io::ErrorKind::PermissionDenied => guidance.permission.clone(),
        std::io::ErrorKind::NotADirectory => guidance.not_a_folder.clone(),
        _ => error.to_string(),
    }
}

pub(super) async fn build_local_l0_entry_safe(
    entry: tokio::fs::DirEntry,
    name: String,
    backend_id: &BackendId,
    parent_stable_id: &StableId,
) -> ListEntry {
    let path = entry.path();
    let display_path = path.to_string_lossy().to_string();
    let stable_id = StableId(iris_platform_integration::staging::encode_path(&path));
    let object_ref = ObjectRef {
        context: None,
        local_path_is_lossy: path.to_str().is_none(),
        key: ObjectKey {
            backend_id: backend_id.clone(),
            stable_id,
        },
        parent_stable_id: Some(parent_stable_id.clone()),
        display_path,
    };
    match entry.file_type().await {
        Ok(file_type) => ListEntry {
            is_symlink: file_type.is_symlink(),
            ..ListEntry::new(object_ref, name, file_type.is_dir())
        },
        Err(_) => ListEntry {
            is_inaccessible: true,
            ..ListEntry::new(object_ref, name, false)
        },
    }
}

fn load_pane_directory(
    pane_idx: usize,
    target: DirectoryTarget,
    show_hidden: bool,
    request: Arc<()>,
) -> Task<Message> {
    let folder_open_guidance = FolderOpenGuidance::localized();
    let backend_guidance = app_runtime().backend_error_guidance();
    Task::run(
        stream::channel::<Message>(
            2,
            move |mut output: iced::futures::channel::mpsc::Sender<Message>| async move {
                let runtime = app_runtime();
                let path = target.display_path();
                let (cached_entries, recent_complete_snapshot) = match &target {
                    DirectoryTarget::Object(object) => (
                        runtime.cached_entries_for_object(object, show_hidden),
                        runtime.has_recent_complete_directory_snapshot_for_object(object),
                    ),
                    DirectoryTarget::Path(path) => {
                        (runtime.cached_directory_entries(path, show_hidden), false)
                    }
                };
                if !recent_complete_snapshot
                    && !cached_entries.is_empty()
                    && output
                        .send(Message::Pane(
                            pane_idx,
                            PaneMessage::DirectoryHeadLoaded {
                                target: target.clone(),
                                request: request.clone(),
                                entries: cached_entries.clone(),
                            },
                        ))
                        .await
                        .is_err()
                {
                    return;
                }

                if let DirectoryTarget::Object(object) = &target {
                    if recent_complete_snapshot {
                        let _ = output
                            .send(directory_result_message(
                                pane_idx,
                                target,
                                request,
                                Ok(cached_entries),
                            ))
                            .await;
                        return;
                    }

                    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
                    let object = object.as_ref().clone();
                    let listing = tokio::spawn(async move {
                        runtime
                            .stream_directory_object(
                                &object,
                                show_hidden,
                                &backend_guidance,
                                sender,
                                DIRECTORY_HEAD_LIMIT,
                                DIRECTORY_BATCH_LIMIT,
                            )
                            .await
                    });
                    let mut head_sent = false;
                    let mut pending = ProjectionBatch::default();
                    loop {
                        let deadline = pending.deadline();
                        let entries = tokio::select! {
                            entries = receiver.recv() => match entries {
                                Some(entries) => entries,
                                None => break,
                            },
                            _ = tokio::time::sleep_until(
                                deadline.unwrap_or_else(tokio::time::Instant::now)
                            ), if deadline.is_some() => {
                                if !send_directory_batch(
                                    &mut output,
                                    pane_idx,
                                    &target,
                                    &request,
                                    pending.take(),
                                ).await {
                                    listing.abort();
                                    return;
                                }
                                continue;
                            }
                        };
                        if head_sent {
                            pending.extend(entries);
                            if pending.is_due()
                                && !send_directory_batch(
                                    &mut output,
                                    pane_idx,
                                    &target,
                                    &request,
                                    pending.take(),
                                )
                                .await
                            {
                                listing.abort();
                                return;
                            }
                            continue;
                        }
                        head_sent = true;
                        if output
                            .send(Message::Pane(
                                pane_idx,
                                PaneMessage::DirectoryHeadLoaded {
                                    target: target.clone(),
                                    request: request.clone(),
                                    entries,
                                },
                            ))
                            .await
                            .is_err()
                        {
                            listing.abort();
                            return;
                        }
                    }

                    if !pending.is_empty()
                        && !send_directory_batch(
                            &mut output,
                            pane_idx,
                            &target,
                            &request,
                            pending.take(),
                        )
                        .await
                    {
                        listing.abort();
                        return;
                    }
                    let result = listing.await.unwrap_or_else(|error| Err(error.to_string()));
                    match result {
                        Ok(()) => {
                            if !head_sent
                                && output
                                    .send(Message::Pane(
                                        pane_idx,
                                        PaneMessage::DirectoryHeadLoaded {
                                            target: target.clone(),
                                            request: request.clone(),
                                            entries: Vec::new(),
                                        },
                                    ))
                                    .await
                                    .is_err()
                            {
                                return;
                            }
                            let _ = output
                                .send(Message::Pane(
                                    pane_idx,
                                    PaneMessage::DirectoryBatchLoaded {
                                        target,
                                        request,
                                        entries: Vec::new(),
                                        done: true,
                                    },
                                ))
                                .await;
                        }
                        Err(error) => {
                            let _ = output
                                .send(Message::Pane(
                                    pane_idx,
                                    PaneMessage::DirectoryLoadFailed {
                                        target,
                                        request,
                                        error,
                                        preserve_entries: head_sent,
                                    },
                                ))
                                .await;
                        }
                    }
                    return;
                }

                let local_path = PathBuf::from(path);
                let mut rd = match tokio::fs::read_dir(&local_path).await {
                    Ok(rd) => rd,
                    Err(error) => {
                        let message = folder_open_error(&error, &folder_open_guidance);
                        let _ = output
                            .send(Message::Pane(
                                pane_idx,
                                PaneMessage::DirectoryLoadFailed {
                                    target: target.clone(),
                                    request: request.clone(),
                                    error: message,
                                    preserve_entries: false,
                                },
                            ))
                            .await;
                        return;
                    }
                };

                let backend_id = app_runtime().backend_id_for_path(&local_path);
                let parent_stable_id = app_runtime().stable_id_for_path(&local_path);
                let mut snapshot_write = app_runtime().begin_directory_snapshot_for_path(path);
                let mut snapshot_batch = Vec::with_capacity(DIRECTORY_BATCH_LIMIT);
                let mut batch = Vec::with_capacity(DIRECTORY_HEAD_LIMIT);
                let mut pending = ProjectionBatch::default();
                let mut head_sent = false;
                loop {
                    let deadline = pending.deadline();
                    let next_entry = tokio::select! {
                        entry = rd.next_entry() => entry,
                        _ = tokio::time::sleep_until(
                            deadline.unwrap_or_else(tokio::time::Instant::now)
                        ), if deadline.is_some() => {
                            if !send_directory_batch(
                                &mut output,
                                pane_idx,
                                &target,
                                &request,
                                pending.take(),
                            ).await {
                                return;
                            }
                            continue;
                        }
                    };
                    let entry = match next_entry {
                        Ok(entry) => entry,
                        Err(error) => {
                            if !pending.is_empty()
                                && !send_directory_batch(
                                    &mut output,
                                    pane_idx,
                                    &target,
                                    &request,
                                    pending.take(),
                                )
                                .await
                            {
                                return;
                            }
                            let _ = output
                                .send(Message::Pane(
                                    pane_idx,
                                    PaneMessage::DirectoryLoadFailed {
                                        target: target.clone(),
                                        request: request.clone(),
                                        error: error.to_string(),
                                        preserve_entries: head_sent,
                                    },
                                ))
                                .await;
                            return;
                        }
                    };
                    let Some(de) = entry else {
                        break;
                    };

                    let name = de.file_name().to_string_lossy().to_string();
                    let hidden = name.starts_with('.');
                    let entry =
                        build_local_l0_entry_safe(de, name, &backend_id, &parent_stable_id).await;
                    snapshot_batch.push(entry.clone());
                    if snapshot_batch.len() >= DIRECTORY_BATCH_LIMIT {
                        if snapshot_write.as_ref().is_some_and(|write| {
                            !app_runtime().append_directory_snapshot_entries(write, &snapshot_batch)
                        }) {
                            snapshot_write = None;
                        }
                        snapshot_batch.clear();
                    }
                    if !show_hidden && hidden {
                        continue;
                    }

                    if head_sent {
                        pending.push(entry);
                        if pending.is_due()
                            && !send_directory_batch(
                                &mut output,
                                pane_idx,
                                &target,
                                &request,
                                pending.take(),
                            )
                            .await
                        {
                            return;
                        }
                    } else {
                        batch.push(entry);
                        if batch.len() >= DIRECTORY_HEAD_LIMIT {
                            head_sent = true;
                            let entries = std::mem::take(&mut batch);
                            if output
                                .send(Message::Pane(
                                    pane_idx,
                                    PaneMessage::DirectoryHeadLoaded {
                                        target: target.clone(),
                                        request: request.clone(),
                                        entries,
                                    },
                                ))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                }

                if !snapshot_batch.is_empty()
                    && snapshot_write.as_ref().is_some_and(|write| {
                        !app_runtime().append_directory_snapshot_entries(write, &snapshot_batch)
                    })
                {
                    snapshot_write = None;
                }
                if let Some(write) = snapshot_write {
                    let _ = app_runtime().complete_directory_snapshot(write);
                }

                if !head_sent {
                    if output
                        .send(Message::Pane(
                            pane_idx,
                            PaneMessage::DirectoryHeadLoaded {
                                target: target.clone(),
                                request: request.clone(),
                                entries: std::mem::take(&mut batch),
                            },
                        ))
                        .await
                        .is_err()
                    {
                        return;
                    }
                } else if !pending.is_empty()
                    && !send_directory_batch(
                        &mut output,
                        pane_idx,
                        &target,
                        &request,
                        pending.take(),
                    )
                    .await
                {
                    return;
                }

                let _ = output
                    .send(Message::Pane(
                        pane_idx,
                        PaneMessage::DirectoryBatchLoaded {
                            target,
                            request,
                            entries: Vec::new(),
                            done: true,
                        },
                    ))
                    .await;
            },
        ),
        |message| message,
    )
}

fn directory_result_message(
    pane_idx: usize,
    target: DirectoryTarget,
    request: Arc<()>,
    result: Result<Vec<ListEntry>, String>,
) -> Message {
    match result {
        Ok(entries) if pane_idx == 0 => DirectoryMessage::Polled {
            target,
            request: Some(request),
            entries,
        }
        .into(),
        Ok(entries) => Message::Pane(
            pane_idx,
            PaneMessage::DirectoryLoaded {
                target,
                request,
                entries,
            },
        ),
        Err(error) => Message::Pane(
            pane_idx,
            PaneMessage::DirectoryLoadFailed {
                target,
                request,
                error,
                preserve_entries: pane_idx == 0,
            },
        ),
    }
}

pub(crate) fn refresh_directory_task(state: &mut AppState, pane_idx: usize) -> Task<Message> {
    let target = state.pane(pane_idx).directory_target();
    // A failed virtual path has no exact object yet. Retry resolution (including the
    // ambiguity check) instead of sending its display path to the native loader.
    if matches!(&target, DirectoryTarget::Path(path) if app_runtime().is_virtual_display_path(path))
    {
        return load_current_directory(state, pane_idx);
    }
    let request = Arc::new(());
    state.pane_mut(pane_idx).directory_load_request = Some(request.clone());
    let show_hidden = state.show_hidden_files;
    let runtime = app_runtime();
    let backend_guidance = runtime.backend_error_guidance();
    let read_target = target.clone();
    let read_task = async move {
        match read_target {
            DirectoryTarget::Object(object) => {
                runtime
                    .refresh_directory_object(&object, show_hidden, &backend_guidance)
                    .await
            }
            DirectoryTarget::Path(path) => {
                read_directory_task(DirectoryTarget::Path(path), show_hidden).await
            }
        }
    };
    Task::perform(read_task, move |result| {
        directory_result_message(pane_idx, target, request, result)
    })
}
