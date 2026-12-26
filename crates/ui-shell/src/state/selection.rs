use super::navigation::{entry_offset, EntryIndex, PaneState};
use iris_core_domain::types::object::{ObjectKey, ObjectRef};

/// File bytes exclude directories and are only available for complete totals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SelectionSummary {
    pub files: usize,
    pub folders: usize,
    pub file_bytes: Option<u64>,
}

impl PaneState {
    pub fn selection_summary(&self) -> SelectionSummary {
        let mut summary = SelectionSummary::default();
        let mut bytes = Some(0u64);
        for &index in &self.selected_indices {
            let Some(entry) = self.entry(index) else {
                bytes = None;
                continue;
            };
            if entry.is_dir {
                summary.folders += 1;
            } else {
                summary.files += 1;
                bytes = bytes.and_then(|sum| sum.checked_add(entry.size?));
            }
        }
        if summary.files > 0 {
            summary.file_bytes = bytes;
        }
        summary
    }

    pub(crate) fn single_selected_index(&self) -> Option<EntryIndex> {
        if self.selected_indices.len() != 1 {
            return None;
        }
        self.selected_indices.iter().next().copied()
    }

    pub fn toggle_selection(&mut self, index: EntryIndex) {
        if self.selected_indices.contains(&index) {
            self.selected_indices.remove(&index);
        } else {
            self.selected_indices.insert(index);
        }
        self.focused_index = Some(index);
        self.set_selection_anchor(index);
    }

    pub fn select_all(&mut self) {
        self.replace_selection(
            self.visible_indices().iter().copied().collect(),
            self.first_visible_index(),
        );
    }

    pub(crate) fn select_by_pattern(&mut self, pattern: &str) -> Result<(), &'static str> {
        if pattern.is_empty() {
            return Err("pattern-invalid");
        }
        let body = regex::escape(pattern)
            .replace(r"\*", ".*")
            .replace(r"\?", ".");
        let matcher =
            regex::Regex::new(&format!(r"(?s)\A{body}\z")).map_err(|_| "pattern-invalid")?;
        let mut matches = self
            .visible_indices()
            .iter()
            .copied()
            .filter(|&index| self.entry(index).is_some_and(|e| matcher.is_match(&e.name)))
            .peekable();
        let first = matches.peek().copied().ok_or("pattern-no-match")?;
        self.replace_selection(matches.collect(), Some(first));
        Ok(())
    }

    fn replace_selection(
        &mut self,
        indices: std::collections::HashSet<EntryIndex>,
        first: Option<EntryIndex>,
    ) {
        self.selected_indices = indices;
        self.focused_index = first;
        self.selection_anchor_key = self
            .focused_index
            .and_then(|index| self.entry_object_key(index).cloned());
    }

    pub fn clear_selection(&mut self) {
        self.selected_indices.clear();
        self.selection_anchor_key = None;
    }

    pub fn select_single(&mut self, index: EntryIndex) {
        self.selected_indices.clear();
        self.selected_indices.insert(index);
        self.focused_index = Some(index);
        self.set_selection_anchor(index);
    }

    pub fn select_range_to(&mut self, index: EntryIndex, additive: bool) {
        if self.visible_indices().is_empty() {
            return;
        }

        let anchor_index = self
            .visible_selection_anchor_index()
            .or(self.focused_index)
            .or_else(|| self.selected_indices.iter().copied().min())
            .unwrap_or(index);

        self.select_range_from(anchor_index, index, additive);
    }

    pub fn select_range_from(
        &mut self,
        anchor_index: EntryIndex,
        index: EntryIndex,
        additive: bool,
    ) {
        let visible = self.visible_indices();
        if visible.is_empty() {
            return;
        }

        let Some(anchor_position) = self.visible_position(anchor_index) else {
            self.select_single(index);
            return;
        };
        let Some(index_position) = self.visible_position(index) else {
            self.select_single(anchor_index);
            return;
        };

        let (start, end) = if anchor_position <= index_position {
            (anchor_position, index_position)
        } else {
            (index_position, anchor_position)
        };
        let selected_range: Vec<EntryIndex> = visible[start..=end].to_vec();

        if !additive {
            self.selected_indices.clear();
        }

        self.selected_indices.extend(selected_range);
        self.focused_index = Some(index);
        self.set_selection_anchor(anchor_index);
    }

    pub(crate) fn entry_object_key(&self, index: EntryIndex) -> Option<&ObjectKey> {
        self.entry(index).map(|entry| &entry.object_ref.key)
    }

    pub(crate) fn selection_anchor_index(&self) -> Option<EntryIndex> {
        self.entry_index_by_object_key(self.selection_anchor_key.as_ref()?)
    }

    /// The stored anchor is deliberately retained while hidden so it can reappear when a
    /// filter is cleared, but range selection must fall back to a visible starting point.
    pub(crate) fn visible_selection_anchor_index(&self) -> Option<EntryIndex> {
        self.selection_anchor_index()
            .filter(|index| self.visible_position(*index).is_some())
    }

    fn set_selection_anchor(&mut self, index: EntryIndex) {
        self.selection_anchor_key = self.entry_object_key(index).cloned();
    }

    /// Moves focus `delta` visible entries (one row is `items_per_row`), stopping at the ends.
    /// Without focus, the first entry gets it.
    pub fn move_focus_by(&mut self, delta: isize) {
        let visible = self.visible_indices();
        let Some(&first) = visible.first() else {
            return;
        };
        self.focused_index = Some(
            match self
                .focused_index
                .and_then(|index| self.visible_position(index))
            {
                Some(position) => {
                    visible[position.saturating_add_signed(delta).min(visible.len() - 1)]
                }
                None => first,
            },
        );
    }

    pub fn select_focused(&mut self) {
        if let Some(index) = self.focused_index {
            self.select_single(index);
        }
    }

    /// Selected entries in list order.
    fn selected_entries(&self) -> impl Iterator<Item = &iris_core_domain::types::list::ListEntry> {
        let mut indices: Vec<EntryIndex> = self.selected_indices.iter().copied().collect();
        indices.sort_unstable();
        indices
            .into_iter()
            .filter_map(|index| self.entries.get(entry_offset(index)))
    }

    pub fn selected_object_refs(&self) -> Vec<ObjectRef> {
        self.selected_entries()
            .map(|entry| entry.object_ref.clone())
            .collect()
    }

    pub fn selected_names(&self) -> Vec<String> {
        self.selected_entries()
            .map(|entry| entry.name.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::local_entry;
    use std::collections::HashSet;

    #[test]
    fn selection_totals_exclude_folders_and_distinguish_empty_from_unknown() {
        let mut pane = PaneState::default();
        let mut folder = local_entry("/folder", true);
        folder.size = Some(4096);
        let mut empty = local_entry("/empty", false);
        empty.size = Some(0);
        let mut photo = local_entry("/photo", false);
        photo.size = Some(200);
        pane.replace_entries(vec![folder, empty, photo, local_entry("/unknown", false)]);
        pane.select_single(0);
        assert_eq!(pane.selection_summary().file_bytes, None);
        pane.toggle_selection(1);
        assert_eq!(pane.selection_summary().file_bytes, Some(0));
        pane.toggle_selection(2);
        assert_eq!(
            pane.selection_summary(),
            SelectionSummary {
                files: 2,
                folders: 1,
                file_bytes: Some(200)
            }
        );
        pane.select_all();
        assert_eq!(pane.selection_summary().file_bytes, None);
    }

    #[test]
    fn shift_selection_uses_visible_focus_when_filter_hides_anchor() {
        let mut pane = PaneState::default();
        pane.replace_entries(vec![
            local_entry("/tmp/file.txt", false),
            local_entry("/tmp/a", true),
            local_entry("/tmp/b", true),
            local_entry("/tmp/c", true),
        ]);
        pane.select_single(0);
        pane.set_filter_query("kind:folder".into());
        assert_eq!(pane.visible_indices(), &[1, 2, 3]);
        assert_eq!(pane.focused_index, Some(1));

        pane.select_range_to(3, false);
        assert_eq!(pane.selected_indices, HashSet::from([1, 2, 3]));
    }
}
