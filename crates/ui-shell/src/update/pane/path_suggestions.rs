//! Path completion suggestions for the path input.

use super::*;

pub(super) fn build_path_suggestions(
    state: &AppState,
    pane_idx: usize,
    limit: usize,
) -> Vec<PathSuggestion> {
    if limit == 0 {
        return Vec::new();
    }

    let pane = state.pane(pane_idx);
    let input = pane.path_input.trim();
    let current_path = pane.current_path.clone();
    let mut suggestions = Vec::new();
    let mut seen = HashSet::new();

    collect_entry_path_suggestions(
        input,
        &current_path,
        &pane.entries,
        &mut suggestions,
        &mut seen,
        limit,
    );
    collect_known_path_suggestions(
        input,
        &pane.navigation_history,
        &pane.breadcrumb_segments,
        &mut suggestions,
        &mut seen,
        limit,
    );
    if suggestions.len() < limit {
        for candidate in app_runtime().path_completion_candidates(input, &current_path, limit) {
            if push_path_suggestion(
                &mut suggestions,
                &mut seen,
                candidate.clone(),
                candidate,
                limit,
            ) {
                break;
            }
        }
    }

    suggestions
}

fn collect_entry_path_suggestions(
    input: &str,
    current_path: &str,
    entries: &[ListEntry],
    suggestions: &mut Vec<PathSuggestion>,
    seen: &mut HashSet<String>,
    limit: usize,
) {
    let (base, name_prefix) = split_path_completion_input(input);
    if !input_base_matches_current_path(&base, current_path) {
        return;
    }

    let query = name_prefix.to_lowercase();
    for entry in entries.iter().filter(|entry| entry.is_dir) {
        if !query.is_empty() && !entry.name.to_lowercase().starts_with(&query) {
            continue;
        }
        let value = join_path_completion_value(&base, &entry.name);
        if push_path_suggestion(suggestions, seen, value.clone(), value, limit) {
            return;
        }
    }
}

fn collect_known_path_suggestions(
    input: &str,
    history: &[DirectoryTarget],
    breadcrumbs: &[crate::state::BreadcrumbSegment],
    suggestions: &mut Vec<PathSuggestion>,
    seen: &mut HashSet<String>,
    limit: usize,
) {
    let query = input.to_lowercase();
    if query.is_empty() {
        return;
    }

    for path in history
        .iter()
        .rev()
        .chain(breadcrumbs.iter().rev().map(|segment| &segment.target))
        .map(DirectoryTarget::display_path)
    {
        let display_path = app_runtime().format_display_path(path);
        if display_path.to_lowercase().starts_with(&query)
            && push_path_suggestion(suggestions, seen, display_path.clone(), display_path, limit)
        {
            return;
        }
    }
}

fn push_path_suggestion(
    suggestions: &mut Vec<PathSuggestion>,
    seen: &mut HashSet<String>,
    label: String,
    value: String,
    limit: usize,
) -> bool {
    if value.trim().is_empty() || !seen.insert(value.clone()) {
        return suggestions.len() >= limit;
    }
    suggestions.push(PathSuggestion { label, value });
    suggestions.len() >= limit
}

fn split_path_completion_input(input: &str) -> (String, String) {
    let trimmed = input.trim();
    if let Some((base, name)) = trimmed.rsplit_once('/') {
        let base = if base.is_empty() {
            "/".to_string()
        } else {
            format!("{base}/")
        };
        (base, name.to_string())
    } else {
        (String::new(), trimmed.to_string())
    }
}

fn input_base_matches_current_path(base: &str, current_path: &str) -> bool {
    if base.is_empty() {
        return true;
    }
    let base_without_trailing = base.trim_end_matches('/');
    let base_input = if base_without_trailing.is_empty() {
        "/"
    } else {
        base_without_trailing
    };
    app_runtime()
        .resolve_navigation_input(base_input, current_path)
        .is_some_and(|path| path == current_path)
}

fn join_path_completion_value(base: &str, name: &str) -> String {
    if base.is_empty() {
        name.to_string()
    } else if base.ends_with('/') {
        format!("{base}{name}")
    } else {
        format!("{base}/{name}")
    }
}

pub(super) fn move_path_suggestion_selection(state: &mut AppState, pane_idx: usize, direction: i8) {
    let pane = state.pane_mut(pane_idx);
    let len = pane.path_suggestions.len();
    if len == 0 {
        pane.path_suggestion_selected = None;
        return;
    }

    pane.path_suggestion_selected = Some(match (pane.path_suggestion_selected, direction) {
        (Some(index), 1) => (index + 1) % len,
        (Some(0), -1) | (None, -1) => len - 1,
        (Some(index), -1) => index - 1,
        (Some(index), _) => index,
        (None, _) => 0,
    });
}

pub(super) fn accept_path_suggestion(state: &mut AppState, pane_idx: usize) {
    let value = {
        let pane = state.pane(pane_idx);
        pane.path_suggestion_selected
            .and_then(|index| pane.path_suggestions.get(index))
            .or_else(|| pane.path_suggestions.first())
            .map(|suggestion| suggestion.value.clone())
    };
    if let Some(value) = value {
        state.pane_mut(pane_idx).path_input = value;
        refresh_path_suggestions(state, pane_idx);
    }
}
