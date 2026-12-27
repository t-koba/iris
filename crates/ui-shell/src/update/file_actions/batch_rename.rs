//! Batch rename dialog operations used by the file actions dispatcher.

use super::*;

#[derive(Clone, Debug)]
pub(super) struct BatchRenameOperation {
    target: ObjectRef,
    new_name: String,
    original_path: PathBuf,
    pub(super) renamed_path: PathBuf,
}

#[derive(Clone, Debug)]
pub(super) struct BatchRenameRunResult {
    pub(super) items: Vec<UndoItem>,
    pub(super) failures: Vec<String>,
    pub(super) failure_title: String,
    pub(super) failure_message: String,
}

pub(super) fn begin_batch_rename(state: &mut AppState) {
    let pane_idx = state.active_pane;
    let pane = state.pane(pane_idx);
    let mut indices = pane.selected_indices.iter().copied().collect::<Vec<_>>();
    indices.sort_by_key(|index| pane.visible_position(*index).unwrap_or(*index as usize));

    let items = indices
        .into_iter()
        .filter_map(|index| pane.entry(index))
        .map(|entry| BatchRenameEntry {
            target: entry.object_ref.clone(),
            original_name: entry.name.clone(),
            original_path: PathBuf::from(&entry.object_ref.display_path),
            mtime: entry.mtime,
        })
        .collect::<Vec<_>>();
    if items.len() < 2 {
        return;
    }

    let existing_paths = pane
        .entries
        .iter()
        .map(|entry| PathBuf::from(&entry.object_ref.display_path))
        .collect::<Vec<_>>();
    let mut dialog = BatchRenameDialogState {
        pane: pane_idx,
        items,
        existing_paths,
        mode: BatchRenameMode::NumberSequence,
        pattern_input: String::new(),
        replacement_input: String::new(),
        start_input: "1".to_string(),
        number_first: false,
        separator_input: String::new(),
        padding_input: "2".to_string(),
        max_padding: state.batch_rename_max_padding,
        date_request: None,
        date_format_input: "%Y%m%d".to_string(),
        preview: Vec::new(),
        error_message: None,
    };
    refresh_batch_rename_preview(&mut dialog);
    state.active_dialog = Some(DialogState::BatchRename { state: dialog });
}

pub(super) fn active_batch_rename_dialog(state: &AppState) -> Option<&BatchRenameDialogState> {
    match &state.active_dialog {
        Some(DialogState::BatchRename { state }) => Some(state),
        _ => None,
    }
}

fn active_batch_rename_dialog_mut(state: &mut AppState) -> Option<&mut BatchRenameDialogState> {
    match &mut state.active_dialog {
        Some(DialogState::BatchRename { state }) => Some(state),
        _ => None,
    }
}

pub(super) fn change_mode(state: &mut AppState, mode: BatchRenameMode) -> Task<Message> {
    let Some(dialog) = active_batch_rename_dialog_mut(state) else {
        return Task::none();
    };
    if dialog.date_request.is_some() && mode == BatchRenameMode::Date {
        return Task::none();
    }
    dialog.mode = mode;
    dialog.date_request = None;
    let mut task = Task::none();
    if mode == BatchRenameMode::Date {
        let targets: Vec<_> = dialog
            .items
            .iter()
            .filter(|item| item.mtime.is_none())
            .map(|item| item.target.clone())
            .collect();
        if !targets.is_empty() {
            let request = Arc::new(());
            let id = request.clone();
            let guidance = app_runtime().backend_error_guidance();
            let (load, handle) = Task::perform(
                async move {
                    app_runtime()
                        .stat_objects(targets, &guidance)
                        .await
                        .into_iter()
                        .filter_map(|(target, metadata)| Some((target.key, metadata.ok()?.mtime?)))
                        .collect()
                },
                move |dates| Message::BatchRenameDates(id, dates),
            )
            .abortable();
            dialog.date_request = Some((request, handle.abort_on_drop()));
            task = load;
        }
    }
    refresh_batch_rename_preview(dialog);
    task
}

pub(super) fn apply_dates(
    state: &mut AppState,
    request: Arc<()>,
    dates: HashMap<iris_core_domain::types::object::ObjectKey, SystemTime>,
) {
    let Some(dialog) = active_batch_rename_dialog_mut(state) else {
        return;
    };
    if !dialog
        .date_request
        .as_ref()
        .is_some_and(|(id, _)| Arc::ptr_eq(id, &request))
    {
        return;
    }
    dialog.date_request = None;
    for item in &mut dialog.items {
        if item.mtime.is_none() {
            item.mtime = dates.get(&item.target.key).copied();
        }
    }
    refresh_batch_rename_preview(dialog);
}

pub(super) fn update_batch_rename_dialog(
    state: &mut AppState,
    update: impl FnOnce(&mut BatchRenameDialogState),
) {
    let Some(dialog) = active_batch_rename_dialog_mut(state) else {
        return;
    };
    update(dialog);
    refresh_batch_rename_preview(dialog);
}

pub(super) fn refresh_batch_rename_preview(dialog: &mut BatchRenameDialogState) {
    if dialog.date_request.is_some() {
        dialog.preview.clear();
        dialog.error_message = None;
        return;
    }
    let (preview, error_message) = build_batch_rename_preview(dialog);
    dialog.preview = preview;
    dialog.error_message = error_message;
}

fn build_batch_rename_preview(
    dialog: &BatchRenameDialogState,
) -> (Vec<BatchRenamePreviewItem>, Option<String>) {
    match try_batch_rename_preview(dialog) {
        Ok(preview) => (preview, None),
        Err(error) => (
            dialog
                .items
                .iter()
                .map(|item| BatchRenamePreviewItem {
                    original_name: item.original_name.clone(),
                    new_name: item.original_name.clone(),
                    status: Some(error.clone()),
                    blocking: true,
                })
                .collect(),
            Some(error),
        ),
    }
}

fn try_batch_rename_preview(
    dialog: &BatchRenameDialogState,
) -> Result<Vec<BatchRenamePreviewItem>, String> {
    let generator = BatchRenameGenerator::new(dialog)?;
    let existing_paths = dialog
        .existing_paths
        .iter()
        .cloned()
        .collect::<HashSet<_>>();
    let mut preview = dialog
        .items
        .iter()
        .enumerate()
        .map(|(position, item)| {
            let new_name = generator.new_name(item, position)?;
            let mut status = None;
            let mut blocking = false;
            if let Some(error) = crate::format::file_name_error(&new_name) {
                status = Some(error);
                blocking = true;
            } else if new_name == item.original_name {
                status = Some(tr("batch-rename-status-unchanged"));
            }
            Ok(BatchRenamePreviewItem {
                original_name: item.original_name.clone(),
                new_name,
                status,
                blocking,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;

    let mut destinations: HashMap<PathBuf, Vec<usize>> = HashMap::new();
    for (index, (item, preview_item)) in dialog.items.iter().zip(preview.iter()).enumerate() {
        if preview_item.blocking {
            continue;
        }
        destinations
            .entry(item.original_path.with_file_name(&preview_item.new_name))
            .or_default()
            .push(index);
    }

    for (path, indices) in &destinations {
        if indices.len() > 1 {
            for index in indices {
                preview[*index].status = Some(tr("batch-rename-status-duplicate"));
                preview[*index].blocking = true;
            }
            continue;
        }

        let index = indices[0];
        if existing_paths.contains(path) && path != &dialog.items[index].original_path {
            preview[index].status = Some(tr("batch-rename-status-conflict"));
            preview[index].blocking = true;
        }
    }

    Ok(preview)
}

enum BatchRenameGenerator {
    NumberSequence {
        base: String,
        start: i64,
        number_first: bool,
        separator: String,
        padding: usize,
    },
    Replace {
        find: String,
        replacement: String,
    },
    Regex {
        regex: Regex,
        replacement: String,
    },
    Date {
        base: String,
        format: String,
    },
}

impl BatchRenameGenerator {
    fn new(dialog: &BatchRenameDialogState) -> Result<Self, String> {
        match dialog.mode {
            BatchRenameMode::NumberSequence => Ok(Self::NumberSequence {
                base: dialog.replacement_input.clone(),
                start: parse_batch_rename_i64(
                    &dialog.start_input,
                    "batch-rename-error-invalid-start",
                )?,
                number_first: dialog.number_first,
                separator: dialog.separator_input.clone(),
                padding: parse_batch_rename_padding(&dialog.padding_input, dialog.max_padding)?,
            }),
            BatchRenameMode::Replace => {
                if dialog.pattern_input.is_empty() {
                    return Err(tr("batch-rename-error-empty-find"));
                }
                Ok(Self::Replace {
                    find: dialog.pattern_input.clone(),
                    replacement: dialog.replacement_input.clone(),
                })
            }
            BatchRenameMode::Regex => {
                if dialog.pattern_input.is_empty() {
                    return Err(tr("batch-rename-error-empty-regex"));
                }
                let regex = Regex::new(&dialog.pattern_input)
                    .map_err(|error| format!("{}: {error}", tr("batch-rename-error-regex")))?;
                Ok(Self::Regex {
                    regex,
                    replacement: dialog.replacement_input.clone(),
                })
            }
            BatchRenameMode::Date => {
                if dialog.date_format_input.trim().is_empty() {
                    return Err(tr("batch-rename-error-empty-date-format"));
                }
                Ok(Self::Date {
                    base: dialog.replacement_input.clone(),
                    format: dialog.date_format_input.clone(),
                })
            }
        }
    }

    fn new_name(&self, item: &BatchRenameEntry, position: usize) -> Result<String, String> {
        Ok(match self {
            Self::NumberSequence {
                base,
                start,
                padding,
                number_first,
                separator,
            } => {
                let (stem, ext) = split_file_name(&item.original_name);
                let name = if base.is_empty() { &stem } else { base };
                let value = start
                    .checked_add_unsigned(position as u64)
                    .ok_or_else(|| tr("batch-rename-error-invalid-start"))?;
                let number = format_padded_number(value, *padding);
                if *number_first {
                    format!("{number}{separator}{name}{ext}")
                } else {
                    format!("{name}{separator}{number}{ext}")
                }
            }
            Self::Replace { find, replacement } => item.original_name.replace(find, replacement),
            Self::Regex { regex, replacement } => regex
                .replace_all(&item.original_name, replacement.as_str())
                .to_string(),
            Self::Date { base, format } => {
                let (stem, ext) = split_file_name(&item.original_name);
                let mut name = if base.is_empty() { stem } else { base.clone() };
                let timestamp = item
                    .mtime
                    .ok_or_else(|| tr("batch-rename-error-missing-date"))?;
                let date: DateTime<Local> = DateTime::from(timestamp);
                date.format(format)
                    .write_to(&mut name)
                    .map_err(|_| tr("batch-rename-error-invalid-date-format"))?;
                name.push_str(&ext);
                name
            }
        })
    }
}

fn parse_batch_rename_i64(value: &str, error_key: &str) -> Result<i64, String> {
    value.trim().parse::<i64>().map_err(|_| tr(error_key))
}

fn parse_batch_rename_padding(value: &str, max: u16) -> Result<usize, String> {
    value
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|&width| width <= max)
        .map(usize::from)
        .ok_or_else(|| {
            tr_with(
                "batch-rename-error-invalid-padding",
                &[("max", max.to_string().into())],
            )
        })
}

fn split_file_name(name: &str) -> (String, String) {
    let path = Path::new(name);
    let stem = path
        .file_stem()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| name.to_string());
    let ext = path
        .extension()
        .map(|value| format!(".{}", value.to_string_lossy()))
        .unwrap_or_default();
    (stem, ext)
}

fn format_padded_number(number: i64, padding: usize) -> String {
    if padding == 0 {
        number.to_string()
    } else if number < 0 {
        format!("-{:0width$}", number.unsigned_abs(), width = padding)
    } else {
        format!("{number:0width$}", width = padding)
    }
}

pub(super) fn batch_rename_operations(
    dialog: &BatchRenameDialogState,
) -> Vec<BatchRenameOperation> {
    dialog
        .items
        .iter()
        .zip(&dialog.preview)
        .filter(|(item, preview)| !preview.blocking && preview.new_name != item.original_name)
        .map(|(item, preview)| BatchRenameOperation {
            target: item.target.clone(),
            new_name: preview.new_name.clone(),
            original_path: item.original_path.clone(),
            renamed_path: item.original_path.with_file_name(&preview.new_name),
        })
        .collect()
}

pub(super) async fn run_batch_rename(
    operations: Vec<BatchRenameOperation>,
    guidance: Arc<BackendErrorGuidance>,
    locale: LocaleSnapshot,
) -> BatchRenameRunResult {
    let mut items = Vec::new();
    let mut failures = Vec::new();
    for operation in operations {
        match app_runtime()
            .rename_object(&operation.target, &operation.new_name, &guidance)
            .await
        {
            Ok(receipt) => items.push(UndoItem::installed(
                operation.original_path,
                operation.renamed_path,
                receipt,
            )),
            Err(error) => failures.push(format!(
                "{}: {error}",
                operation
                    .original_path
                    .file_name()
                    .map(|value| value.to_string_lossy().to_string())
                    .unwrap_or_else(|| operation.original_path.display().to_string())
            )),
        }
    }
    let failure_title = tr_with_locale(locale, "notification-batch-rename-failed-title", &[]);
    let failure_message = if failures.is_empty() {
        String::new()
    } else {
        batch_rename_failure_message(failures.len(), failures.first(), locale)
    };
    BatchRenameRunResult {
        items,
        failures,
        failure_title,
        failure_message,
    }
}

fn batch_rename_failure_message(
    count: usize,
    first_failure: Option<&String>,
    locale: LocaleSnapshot,
) -> String {
    if count == 1 {
        first_failure
            .cloned()
            .unwrap_or_else(|| tr_with_locale(locale, "notification-batch-rename-failed-body", &[]))
    } else {
        tr_with_locale(
            locale,
            "notification-batch-rename-failed-many",
            &[("count", FluentValue::from(count as i64))],
        )
    }
}
