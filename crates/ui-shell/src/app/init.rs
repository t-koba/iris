use crate::i18n::tr;
use crate::messages::{DirectoryMessage, Message};
use crate::runtime::{app_runtime, home_or_root, navigation_path};
use crate::state::{AppState, SidebarGroup, SidebarGroupKind, SidebarItem};
use crate::update::helpers::navigate_to_target;
use iced::Task;
use std::path::PathBuf;

pub fn init() -> (AppState, Task<Message>) {
    let _ = app_runtime();
    let mut state = AppState::default();
    // Job ids depend on the incomplete transfers in this window’s journal slots.
    state.restoring_jobs = true;
    let launch = std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .find(|path| path.is_dir());
    state.launched_with_path = launch.is_some();
    let path_str = match launch {
        None => home_or_root(),
        Some(path) => path
            .canonicalize()
            .ok()
            .and_then(navigation_path)
            .unwrap_or_else(|| {
                state.add_notification(
                    crate::state::NotificationSeverity::Error,
                    tr("launch-folder-failed"),
                    tr("launch-folder-fallback"),
                    vec![crate::state::NotificationAction::Dismiss],
                );
                home_or_root()
            }),
    };
    state.sidebar_visible = true;
    state.sidebar_groups = init_sidebar_groups();

    let dir_task = navigate_to_target(&mut state, 0, path_str.into());
    let config_task = Task::perform(crate::config::load_config(), Message::LayoutConfigLoaded);
    let restore_jobs_task = Task::perform(async move { app_runtime().restore_jobs() }, |jobs| {
        DirectoryMessage::RestoredJobsLoaded(jobs).into()
    });
    let restore_cloud_task = Task::perform(
        async move { app_runtime().restore_cloud_backends().await },
        |items| DirectoryMessage::CloudBackendsLoaded(items).into(),
    );
    let system_theme_task = iced::system::theme().map(Message::SystemThemeChanged);

    (
        state,
        Task::batch([
            dir_task,
            config_task,
            restore_jobs_task,
            restore_cloud_task,
            system_theme_task,
        ]),
    )
}

fn init_sidebar_groups() -> Vec<SidebarGroup> {
    let mut groups = Vec::new();
    let iris_theme = crate::views::theme::iris_dark();
    let palette = iris_theme.extended_palette();
    let places = [
        (
            dirs_next::home_dir(),
            "sidebar-place-home",
            "~",
            palette.primary.base.color,
        ),
        (
            dirs_next::desktop_dir(),
            "sidebar-place-desktop",
            "Dt",
            palette.secondary.base.color,
        ),
        (
            dirs_next::document_dir(),
            "sidebar-place-documents",
            "Dc",
            palette.primary.weak.color,
        ),
        (
            dirs_next::download_dir(),
            "sidebar-place-downloads",
            "Dl",
            iced::Color::from_rgb(0.3, 0.7, 0.4),
        ),
        (
            dirs_next::picture_dir(),
            "sidebar-place-pictures",
            "Px",
            palette.secondary.weak.color,
        ),
        (
            dirs_next::video_dir(),
            "sidebar-place-movies",
            "Vd",
            palette.danger.weak.color,
        ),
    ]
    .into_iter()
    .filter_map(|(dir, label, badge, color)| {
        Some(SidebarItem {
            path: navigation_path(dir?)?,
            name: tr(label),
            badge: badge.into(),
            badge_color: color_to_array(color),
            ejectable: false,
        })
    })
    .collect();

    groups.push(SidebarGroup {
        items: places,
        ..SidebarGroup::new(SidebarGroupKind::Places)
    });
    // The mounted-volumes subscription fills this right after start-up; listing volumes here
    // would block the first frame (a stale network mount can hang `stat`).
    groups.push(SidebarGroup::new(SidebarGroupKind::Volumes));

    groups
}

fn color_to_array(color: iced::Color) -> [f32; 4] {
    [color.r, color.g, color.b, color.a]
}
