//! GPS bounds and date-range filter pickers with their map canvas.

use super::*;
use iced::widget::column;

pub(super) fn gps_bounds_picker_row(pane_idx: usize, pane: &PaneState) -> Element<'_, Message> {
    let preview = parse_gps_bounds_inputs(pane);
    let points = gps_canvas_points(pane);
    let tiles = gps_canvas_tiles(pane);
    let selected_bounds = preview.as_ref().map(|(bounds, _)| *bounds);
    let viewport_bounds = selected_bounds
        .or_else(|| fit_gps_points(&points))
        .unwrap_or_else(world_gps_bounds);
    let input_row = row![
        text(tr("filter-gps-bounds-label")).size(10),
        text_input("min lat", &pane.filter_gps_min_lat_input)
            .size(10)
            .padding([2, 6])
            .width(Length::Fixed(76.0))
            .on_input(move |value| Message::Pane(pane_idx, PaneMessage::SetGpsMinLat(value))),
        text_input("max lat", &pane.filter_gps_max_lat_input)
            .size(10)
            .padding([2, 6])
            .width(Length::Fixed(76.0))
            .on_input(move |value| Message::Pane(pane_idx, PaneMessage::SetGpsMaxLat(value))),
        text_input("min lon", &pane.filter_gps_min_lon_input)
            .size(10)
            .padding([2, 6])
            .width(Length::Fixed(76.0))
            .on_input(move |value| Message::Pane(pane_idx, PaneMessage::SetGpsMinLon(value))),
        text_input("max lon", &pane.filter_gps_max_lon_input)
            .size(10)
            .padding([2, 6])
            .width(Length::Fixed(76.0))
            .on_input(move |value| Message::Pane(pane_idx, PaneMessage::SetGpsMaxLon(value))),
        button(text(tr("common-apply")).size(10))
            .padding([1, 6])
            .on_press(Message::Pane(pane_idx, PaneMessage::ApplyGpsBounds)),
        button(text(tr("common-clear")).size(10))
            .padding([1, 6])
            .style(button::text)
            .on_press(Message::Pane(pane_idx, PaneMessage::ClearGpsBounds)),
    ]
    .spacing(6)
    .align_y(iced::Alignment::Center);

    let mut content = column![input_row].spacing(2);
    if let Some((_, summary)) = &preview {
        content = content.push(
            text(summary.clone())
                .size(10)
                .style(crate::views::theme::muted_text_style),
        );
    }
    content = content.push(
        canvas::Canvas::new(GpsBoundsCanvas {
            pane_idx,
            viewport_bounds,
            selected_bounds,
            points,
            tiles,
        })
        .width(Length::Fill)
        .height(Length::Fixed(140.0)),
    );
    content.into()
}

pub(super) fn date_range_picker_row(pane_idx: usize, pane: &PaneState) -> Element<'_, Message> {
    let anchor = pane
        .filter_date_anchor
        .or_else(|| parse_date_input(&pane.filter_date_start_input))
        .unwrap_or_else(|| chrono::Local::now().date_naive());
    let selection = DateRangeSelection {
        start: parse_date_input(&pane.filter_date_start_input),
        end: parse_date_input(&pane.filter_date_end_input),
    }
    .normalized();
    let marked_dates = marked_entry_dates(pane);
    let [first, second] = two_month_grids(anchor, selection, &marked_dates);
    let label = match (selection.start, selection.end) {
        (Some(start), Some(end)) => {
            format!("{} - {}", start.format("%Y-%m-%d"), end.format("%Y-%m-%d"))
        }
        (Some(start), None) => start.format("%Y-%m-%d").to_string(),
        _ => tr("filter-date-range-empty"),
    };

    let header = row![
        button(text("<").size(10))
            .padding([1, 6])
            .style(button::text)
            .on_press(Message::Pane(pane_idx, PaneMessage::PreviousDateRangeMonth)),
        text(label).size(10).width(Length::Fill),
        button(text(tr("filter-date-preset-today")).size(10))
            .padding([1, 6])
            .style(button::text)
            .on_press(Message::Pane(pane_idx, PaneMessage::PresetDateToday)),
        button(text(tr("filter-date-preset-month")).size(10))
            .padding([1, 6])
            .style(button::text)
            .on_press(Message::Pane(pane_idx, PaneMessage::PresetDateMonth)),
        button(text(tr("filter-date-preset-year")).size(10))
            .padding([1, 6])
            .style(button::text)
            .on_press(Message::Pane(pane_idx, PaneMessage::PresetDateYear)),
        button(text(tr("common-apply")).size(10))
            .padding([1, 6])
            .on_press(Message::Pane(pane_idx, PaneMessage::ApplyDateRange)),
        button(text(tr("common-clear")).size(10))
            .padding([1, 6])
            .style(button::text)
            .on_press(Message::Pane(pane_idx, PaneMessage::ClearDateRange)),
        button(text(">").size(10))
            .padding([1, 6])
            .style(button::text)
            .on_press(Message::Pane(pane_idx, PaneMessage::NextDateRangeMonth)),
    ]
    .spacing(4)
    .align_y(iced::Alignment::Center);

    column![
        header,
        row![
            month_grid_view(pane_idx, first),
            month_grid_view(pane_idx, second),
        ]
        .spacing(10)
    ]
    .spacing(4)
    .into()
}

fn month_grid_view(pane_idx: usize, grid: MonthGrid) -> Element<'static, Message> {
    let mut content = column![text(format!("{}-{:02}", grid.year, grid.month)).size(10)]
        .spacing(2)
        .width(Length::Shrink);
    let mut weekdays = iced::widget::Row::new().spacing(2);
    for label in ["M", "T", "W", "T", "F", "S", "S"] {
        weekdays = weekdays.push(
            container(
                text(label)
                    .size(9)
                    .style(crate::views::theme::muted_text_style),
            )
            .width(Length::Fixed(24.0))
            .center_x(Length::Fixed(24.0)),
        );
    }
    content = content.push(weekdays);

    for week in grid.cells.chunks(7) {
        let mut row = iced::widget::Row::new().spacing(2);
        for cell in week {
            let label = if cell.has_data {
                format!("{}*", cell.date.day())
            } else {
                cell.date.day().to_string()
            };
            let mut day = button(text(label).size(9))
                .padding([1, 0])
                .width(Length::Fixed(24.0))
                .on_press(Message::Pane(
                    pane_idx,
                    PaneMessage::SelectDateRangeDay(cell.date.format("%Y-%m-%d").to_string()),
                ));
            day = if cell.in_range {
                day.style(button::primary)
            } else {
                day.style(button::text)
            };
            let element: Element<'_, Message> = if cell.in_month {
                day.into()
            } else {
                container(day)
                    .style(|theme| container::Style {
                        text_color: Some(crate::views::theme::muted_color(theme)),
                        ..container::Style::default()
                    })
                    .into()
            };
            row = row.push(element);
        }
        content = content.push(row);
    }

    content.into()
}

fn marked_entry_dates(pane: &PaneState) -> std::collections::BTreeSet<NaiveDate> {
    pane.entries
        .iter()
        .filter_map(|entry| entry.mtime)
        .map(|mtime| {
            let datetime: chrono::DateTime<chrono::Local> = mtime.into();
            datetime.date_naive()
        })
        .collect()
}

fn parse_date_input(value: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d").ok()
}

fn parse_gps_bounds_inputs(pane: &PaneState) -> Option<(MapGpsBounds, String)> {
    let bounds = pane.gps_map_bounds()?;
    let center = LatLon {
        lat: (bounds.min_lat + bounds.max_lat) / 2.0,
        lon: (bounds.min_lon + bounds.max_lon) / 2.0,
    };
    let tile = tile_coord(center, 8);
    let summary = tr_with(
        "filter-gps-bounds-summary",
        &[
            (
                "center",
                format!("{:.5}, {:.5}", center.lat, center.lon).into(),
            ),
            ("tile", format!("{}/{}/{}", tile.z, tile.x, tile.y).into()),
        ],
    );
    Some((bounds, summary))
}

#[derive(Clone)]
struct GpsBoundsCanvas {
    pane_idx: usize,
    viewport_bounds: MapGpsBounds,
    selected_bounds: Option<MapGpsBounds>,
    points: Vec<LatLon>,
    tiles: Vec<MapTileImage>,
}

#[derive(Clone)]
struct MapTileImage {
    tile: TileCoord,
    handle: image::Handle,
}

#[derive(Default)]
struct GpsBoundsCanvasState {
    viewport_bounds: Option<MapGpsBounds>,
    viewport: Option<MapViewport>,
    select_start: Option<Point>,
    select_current: Option<Point>,
    pan_last: Option<Point>,
}

impl canvas::Program<Message> for GpsBoundsCanvas {
    type State = GpsBoundsCanvasState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &iced::Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<iced::widget::Action<Message>> {
        ensure_gps_viewport(state, self.viewport_bounds, bounds.size());
        let visible_tiles_message = state.viewport.map(|viewport| {
            Message::Pane(
                self.pane_idx,
                PaneMessage::GpsMapVisibleTiles(visible_tiles(
                    viewport,
                    bounds.width.max(1.0),
                    bounds.height.max(1.0),
                )),
            )
        });
        let position = cursor.position_in(bounds)?;

        match event {
            canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                state.select_start = Some(position);
                state.select_current = Some(position);
                Some(canvas_capture(visible_tiles_message))
            }
            canvas::Event::Mouse(mouse::Event::ButtonPressed(
                mouse::Button::Middle | mouse::Button::Right,
            )) => {
                state.pan_last = Some(position);
                Some(canvas_capture(visible_tiles_message))
            }
            canvas::Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                if state.select_start.is_some() {
                    state.select_current = Some(position);
                    return Some(canvas_capture(None));
                }
                if let (Some(last), Some(viewport)) = (state.pan_last, state.viewport.as_mut()) {
                    let delta: Vector = position - last;
                    viewport.pan_by_pixels(delta.x, delta.y);
                    state.pan_last = Some(position);
                    let message = Some(Message::Pane(
                        self.pane_idx,
                        PaneMessage::GpsMapVisibleTiles(visible_tiles(
                            *viewport,
                            bounds.width.max(1.0),
                            bounds.height.max(1.0),
                        )),
                    ));
                    return Some(canvas_capture(message));
                }
                None
            }
            canvas::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                let message = if let (Some(start), Some(current), Some(viewport)) =
                    (state.select_start, state.select_current, state.viewport)
                {
                    let width = bounds.width.max(1.0);
                    let height = bounds.height.max(1.0);
                    let delta = current - start;
                    if delta.x.abs() >= 4.0 && delta.y.abs() >= 4.0 {
                        let selected = viewport.bounds_from_screen_rect(
                            (start.x, start.y),
                            (current.x, current.y),
                            width,
                            height,
                        );
                        Some(Message::Pane(
                            self.pane_idx,
                            PaneMessage::ApplyGpsBoundsFromMap {
                                min_lat: selected.min_lat as f32,
                                max_lat: selected.max_lat as f32,
                                min_lon: selected.min_lon as f32,
                                max_lon: selected.max_lon as f32,
                            },
                        ))
                    } else {
                        None
                    }
                } else {
                    None
                };
                state.select_start = None;
                state.select_current = None;
                Some(canvas_capture(message))
            }
            canvas::Event::Mouse(mouse::Event::ButtonReleased(
                mouse::Button::Middle | mouse::Button::Right,
            )) => {
                state.pan_last = None;
                Some(canvas_capture(None))
            }
            canvas::Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                if let Some(viewport) = state.viewport.as_mut() {
                    let steps = match delta {
                        mouse::ScrollDelta::Lines { y, .. } => y.signum() as i8,
                        mouse::ScrollDelta::Pixels { y, .. } => (y / 64.0).signum() as i8,
                    };
                    if steps != 0 {
                        viewport.zoom_by_steps(steps);
                        let message = Some(Message::Pane(
                            self.pane_idx,
                            PaneMessage::GpsMapVisibleTiles(visible_tiles(
                                *viewport,
                                bounds.width.max(1.0),
                                bounds.height.max(1.0),
                            )),
                        ));
                        return Some(canvas_capture(message));
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let area = Rectangle {
            x: 0.0,
            y: 0.0,
            width: frame.width(),
            height: frame.height(),
        };
        frame.fill_rectangle(Point::ORIGIN, frame.size(), Color::from_rgb8(22, 26, 30));
        let viewport = state.viewport.unwrap_or_else(|| {
            MapViewport::fit_bounds(self.viewport_bounds, frame.width(), frame.height(), 18.0)
        });
        draw_map_tiles(&mut frame, area, viewport, &self.tiles);
        draw_gps_grid(&mut frame, area, viewport);
        draw_gps_points(&mut frame, area, viewport, &self.points);
        if let Some(bounds) = self.selected_bounds {
            draw_gps_bounds(&mut frame, area, viewport, bounds);
        }
        if let (Some(start), Some(current)) = (state.select_start, state.select_current) {
            draw_gps_selection(&mut frame, start, current);
        }
        frame.fill_text(canvas::Text {
            content: "© OpenStreetMap contributors".to_string(),
            position: Point::new(8.0, frame.height() - 16.0),
            color: Color::from_rgba8(220, 224, 228, 0.75),
            size: iced::Pixels(10.0),
            ..canvas::Text::default()
        });
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(
        &self,
        state: &Self::State,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if state.pan_last.is_some() {
            mouse::Interaction::Grabbing
        } else if state.select_start.is_some() || cursor.is_over(bounds) {
            mouse::Interaction::Crosshair
        } else {
            mouse::Interaction::None
        }
    }
}

fn canvas_capture(message: Option<Message>) -> iced::widget::Action<Message> {
    match message {
        Some(message) => iced::widget::Action::publish(message).and_capture(),
        None => iced::widget::Action::capture(),
    }
}

fn ensure_gps_viewport(state: &mut GpsBoundsCanvasState, bounds: MapGpsBounds, size: Size) {
    if state.viewport_bounds != Some(bounds) {
        state.viewport_bounds = Some(bounds);
        state.viewport = None;
        state.select_start = None;
        state.select_current = None;
        state.pan_last = None;
    }
    state
        .viewport
        .get_or_insert_with(|| MapViewport::fit_bounds(bounds, size.width, size.height, 18.0));
}

fn gps_canvas_points(pane: &PaneState) -> Vec<LatLon> {
    pane.filter_gps_points
        .iter()
        .map(|(lat, lon)| LatLon {
            lat: f64::from(*lat),
            lon: f64::from(*lon),
        })
        .collect()
}

fn gps_canvas_tiles(pane: &PaneState) -> Vec<MapTileImage> {
    pane.filter_map_tiles
        .iter()
        .map(|(tile, handle)| MapTileImage {
            tile: *tile,
            handle: handle.clone(),
        })
        .collect()
}

fn world_gps_bounds() -> MapGpsBounds {
    MapGpsBounds {
        min_lat: -85.0,
        max_lat: 85.0,
        min_lon: -180.0,
        max_lon: 180.0,
    }
}

fn draw_gps_grid(frame: &mut canvas::Frame, area: Rectangle, viewport: MapViewport) {
    let stroke = canvas::Stroke::default()
        .with_color(Color::from_rgba8(160, 170, 180, 0.25))
        .with_width(1.0);
    for rect in visible_tiles(viewport, area.width, area.height)
        .into_iter()
        .filter_map(|tile| tile_screen_rect(tile, area, viewport))
    {
        frame.stroke(
            &canvas::Path::rectangle(rect.position(), rect.size()),
            stroke,
        );
    }
}

fn draw_map_tiles(
    frame: &mut canvas::Frame,
    area: Rectangle,
    viewport: MapViewport,
    tiles: &[MapTileImage],
) {
    for tile in tiles {
        if tile.tile.z != viewport.zoom {
            continue;
        }
        let Some(rect) = tile_screen_rect(tile.tile, area, viewport) else {
            continue;
        };
        frame.draw_image(rect, image::Image::new(tile.handle.clone()));
    }
}

/// The screen rectangle covering `bounds`.
fn screen_rect(bounds: MapGpsBounds, area: Rectangle, viewport: MapViewport) -> Rectangle {
    let corner = |lat, lon| viewport.world_to_screen(LatLon { lat, lon }, area.width, area.height);
    let (left, top) = corner(bounds.max_lat, bounds.min_lon);
    let (right, bottom) = corner(bounds.min_lat, bounds.max_lon);
    Rectangle {
        x: left.min(right),
        y: top.min(bottom),
        width: (right - left).abs(),
        height: (bottom - top).abs(),
    }
}

fn tile_screen_rect(tile: TileCoord, area: Rectangle, viewport: MapViewport) -> Option<Rectangle> {
    let rect = screen_rect(tile_bounds(tile), area, viewport);
    (rect.width > 0.5 && rect.height > 0.5).then_some(rect)
}

fn draw_gps_bounds(
    frame: &mut canvas::Frame,
    area: Rectangle,
    viewport: MapViewport,
    bounds: MapGpsBounds,
) {
    let rect = screen_rect(bounds, area, viewport);
    let rect_pos = rect.position();
    let rect_size = Size::new(rect.width.max(3.0), rect.height.max(3.0));
    frame.fill_rectangle(rect_pos, rect_size, Color::from_rgba8(82, 139, 255, 0.22));
    frame.stroke_rectangle(
        rect_pos,
        rect_size,
        canvas::Stroke::default()
            .with_color(Color::from_rgb8(115, 166, 255))
            .with_width(1.5),
    );
    let center = Point::new(
        rect_pos.x + rect_size.width / 2.0,
        rect_pos.y + rect_size.height / 2.0,
    );
    frame.fill(
        &canvas::Path::circle(center, 3.5),
        Color::from_rgb8(240, 245, 255),
    );
}

fn draw_gps_points(
    frame: &mut canvas::Frame,
    area: Rectangle,
    viewport: MapViewport,
    points: &[LatLon],
) {
    let clusters = cluster_points(points, viewport.zoom, 44.0);
    for cluster in clusters {
        let (x, y) = viewport.world_to_screen(cluster.center, area.width, area.height);
        let center = Point::new(x, y);
        if !area.contains(center) {
            continue;
        }
        let radius = if cluster.count > 1 { 6.0 } else { 3.5 };
        frame.fill(
            &canvas::Path::circle(center, radius),
            Color::from_rgba8(255, 214, 102, 0.9),
        );
        frame.stroke(
            &canvas::Path::circle(center, radius),
            canvas::Stroke::default()
                .with_color(Color::from_rgb8(45, 34, 12))
                .with_width(1.0),
        );
    }
}

fn draw_gps_selection(frame: &mut canvas::Frame, start: Point, current: Point) {
    let rect_pos = Point::new(start.x.min(current.x), start.y.min(current.y));
    let rect_size = Size::new((current.x - start.x).abs(), (current.y - start.y).abs());
    frame.fill_rectangle(rect_pos, rect_size, Color::from_rgba8(255, 255, 255, 0.12));
    frame.stroke_rectangle(
        rect_pos,
        rect_size,
        canvas::Stroke::default()
            .with_color(Color::from_rgb8(245, 247, 250))
            .with_width(1.0),
    );
}
