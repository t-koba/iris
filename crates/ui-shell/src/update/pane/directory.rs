//! Directory loading and metadata hydration for a pane.

use crate::messages::{Message, PaneMessage};
use crate::state::{AppState, DirectoryTarget, PaneLoadState};
use crate::update::metadata_hydration::apply_metadata_hydration;
use iced::Task;
use std::sync::Arc;

use super::helpers::{apply_directory_entries, apply_directory_entry_batch};
use super::refresh_preview_and_reveal;

pub(super) fn handle(state: &mut AppState, pane_idx: usize, msg: PaneMessage) -> Task<Message> {
    match msg {
        PaneMessage::DirectoryHeadLoaded {
            target,
            request,
            entries,
        } => {
            if state.pane(pane_idx).directory_target() != target
                || !state
                    .pane(pane_idx)
                    .directory_load_request
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &request))
            {
                return Task::none();
            }
            apply_directory_entries(state, pane_idx, target, entries, true)
        }

        PaneMessage::DirectoryLoaded {
            target,
            request,
            entries,
        } => {
            if state.pane(pane_idx).directory_target() != target
                || !state
                    .pane(pane_idx)
                    .directory_load_request
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &request))
            {
                return Task::none();
            }
            let task = apply_directory_entries(state, pane_idx, target, entries, false);
            state.pane_mut(pane_idx).directory_load_request = None;
            task
        }

        PaneMessage::DirectoryBatchLoaded {
            target,
            request,
            entries,
            done,
        } => {
            if state.pane(pane_idx).directory_target() != target
                || !state
                    .pane(pane_idx)
                    .directory_load_request
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &request))
            {
                return Task::none();
            }
            let task = apply_directory_entry_batch(state, pane_idx, target, entries, done);
            if done {
                state.pane_mut(pane_idx).directory_load_request = None;
            }
            task
        }

        PaneMessage::MetadataHydrated(updates) => {
            apply_metadata_hydration(state, pane_idx, updates)
        }

        PaneMessage::DirectoryLoadFailed {
            target,
            request,
            error,
            preserve_entries,
        } => {
            if state.pane(pane_idx).directory_target() != target
                || !state
                    .pane(pane_idx)
                    .directory_load_request
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &request))
            {
                return Task::none();
            }
            let pane = state.pane_mut(pane_idx);
            let has_partial_remote_results = preserve_entries
                && matches!(&target, DirectoryTarget::Object(_))
                && matches!(&pane.load_state, PaneLoadState::LoadingMore)
                && !pane.entries.is_empty();
            if !preserve_entries {
                pane.clear_entries();
                pane.metadata_hydration_inflight.clear();
                pane.selected_indices.clear();
                pane.focused_index = None;
            }
            pane.directory_load_request = None;
            pane.load_state = if has_partial_remote_results {
                PaneLoadState::PartialFailure { message: error }
            } else {
                PaneLoadState::Failed { message: error }
            };
            if pane_idx == state.active_pane {
                return refresh_preview_and_reveal(state, pane_idx);
            }
            Task::none()
        }
        _ => {
            debug_assert!(false, "message routed to the wrong pane handler");
            Task::none()
        }
    }
}
