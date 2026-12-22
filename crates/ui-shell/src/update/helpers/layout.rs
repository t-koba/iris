use super::*;

pub fn is_compact_layout(state: &AppState) -> bool {
    crate::app::resolved_layout::ResolvedLayout::resolve(state)
        .pane(state.active_pane)
        .width
        < 720.0
}

pub fn is_ultra_compact_layout(state: &AppState) -> bool {
    crate::app::resolved_layout::ResolvedLayout::resolve(state)
        .pane(state.active_pane)
        .width
        < 420.0
}

pub fn pane_available_width(state: &AppState, pane_idx: usize) -> f32 {
    crate::app::resolved_layout::ResolvedLayout::resolve(state)
        .pane(pane_idx)
        .content_width
}

pub fn grid_items_per_row_for_pane(state: &AppState, pane_idx: usize) -> usize {
    use crate::views::theme;
    let available = pane_available_width(state, pane_idx);
    let cell_with_spacing = theme::GRID_CELL_WIDTH + 8.0 + 4.0;
    let per_row = ((available + 4.0) / cell_with_spacing).floor() as usize;
    per_row.clamp(2, 20)
}

pub fn pane_under_cursor(state: &AppState, position: iced::Point) -> usize {
    if !state.dual_pane_enabled {
        return 0;
    }
    let layout = crate::app::resolved_layout::ResolvedLayout::resolve(state);
    let divider_x = layout.main_left + layout.pane(0).width;

    if position.x < divider_x {
        0
    } else {
        1
    }
}
