use crate::{
    NewFile, Open, OpenMode, PathList, RecentWorkspace, SerializedWorkspaceLocation,
    ToggleWorkspaceSidebar, Workspace, WorkspaceSettings,
    item::{Item, ItemEvent},
    persistence::WorkspaceDb,
};
use agent_settings::AgentSettings;
use collections::HashMap;
use fs::Fs;
use git::Clone as GitClone;
use gpui::{
    Action, App, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    ParentElement, PromptLevel, Render, Styled, Task, TaskExt, Window, actions,
};
use gpui::{WeakEntity, linear_color_stop, linear_gradient};
use menu::{SelectNext, SelectPrevious};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::{DefaultOpenBehavior, Settings};
use std::path::{Path, PathBuf};
use time::{OffsetDateTime, UtcOffset};
use time_format::TimestampFormat;
use ui::{ButtonLike, Divider, DividerColor, KeyBinding, Vector, VectorName, prelude::*};
use util::ResultExt;
use util::paths::PathExt as _;
use zed_actions::{
    Extensions, OpenKeymap, OpenOnboarding, OpenSettings, assistant::ToggleFocus, command_palette,
};

const MOST_RECENT_PROJECTS: usize = 5;

#[derive(PartialEq, Clone, Debug, Deserialize, Serialize, JsonSchema, Action)]
#[action(namespace = welcome)]
#[serde(transparent)]
pub struct OpenRecentProject {
    pub index: usize,
}

actions!(
    zed,
    [
        /// Show the Zed welcome screen
        ShowWelcome
    ]
);

#[derive(IntoElement)]
struct SectionHeader {
    title: SharedString,
}

impl SectionHeader {
    fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
        }
    }
}

impl RenderOnce for SectionHeader {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        h_flex()
            .px_1()
            .mb_2()
            .gap_2()
            .child(
                Label::new(self.title.to_ascii_uppercase())
                    .buffer_font(cx)
                    .color(Color::Muted)
                    .size(LabelSize::XSmall),
            )
            .child(Divider::horizontal().color(DividerColor::BorderVariant))
    }
}

/// What tells a project from the others in the list.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ProjectDetails {
    path: SharedString,
    branch: Option<SharedString>,
    opened: Option<SharedString>,
}

#[derive(IntoElement)]
struct SectionButton {
    label: SharedString,
    details: Option<ProjectDetails>,
    icon: IconName,
    action: Box<dyn Action>,
    tab_index: usize,
    focus_handle: FocusHandle,
}

impl SectionButton {
    fn new(
        label: impl Into<SharedString>,
        icon: IconName,
        action: &dyn Action,
        tab_index: usize,
        focus_handle: FocusHandle,
    ) -> Self {
        Self {
            label: label.into(),
            details: None,
            icon,
            action: action.boxed_clone(),
            tab_index,
            focus_handle,
        }
    }

    fn details(mut self, details: ProjectDetails) -> Self {
        self.details = Some(details);
        self
    }
}

impl RenderOnce for SectionButton {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id = format!("onb-button-{}-{}", self.label, self.tab_index);
        let action_ref: &dyn Action = &*self.action;
        let muted =
            |text: SharedString| Label::new(text).size(LabelSize::Small).color(Color::Muted);
        let named = |part: &'static str| {
            let tab_index = self.tab_index;
            move || format!("WELCOME-{tab_index}-{part}")
        };
        let details = self.details.map(|details| {
            let path = h_flex().flex_1().min_w_0().justify_start().child(
                div()
                    .min_w_0()
                    .debug_selector(named("PATH"))
                    .child(muted(details.path).truncate_start()),
            );
            let branch = details.branch.map(|branch| {
                h_flex()
                    .min_w_0()
                    .max_w(relative(0.3))
                    .flex_shrink_1()
                    .gap_1()
                    .debug_selector(named("BRANCH"))
                    .child(
                        Icon::new(IconName::GitBranch)
                            .color(Color::Muted)
                            .size(IconSize::XSmall),
                    )
                    .child(muted(branch).truncate())
            });
            let opened = details.opened.map(|opened| {
                div()
                    .flex_none()
                    .debug_selector(named("OPENED"))
                    .child(muted(opened))
            });
            (path, branch, opened)
        });

        ButtonLike::new(id)
            .tab_index(self.tab_index as isize)
            .full_width()
            .size(ButtonSize::Medium)
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .justify_between()
                    .debug_selector(named("ROW"))
                    .child(
                        h_flex()
                            .min_w_0()
                            .when(details.is_some(), |name| {
                                name.flex_none().max_w(relative(0.45))
                            })
                            .gap_2()
                            .debug_selector(named("NAME"))
                            .child(
                                Icon::new(self.icon)
                                    .color(Color::Muted)
                                    .size(IconSize::Small),
                            )
                            .child(Label::new(self.label).truncate()),
                    )
                    .when_some(details, |row, (path, branch, opened)| {
                        row.child(path).children(branch).children(opened)
                    })
                    .child(
                        div().flex_none().debug_selector(named("KEYS")).child(
                            KeyBinding::for_action_in(action_ref, &self.focus_handle, cx)
                                .size(rems_from_px(12_f32)),
                        ),
                    ),
            )
            .on_click(move |_, window, cx| {
                self.focus_handle.dispatch_action(&*self.action, window, cx)
            })
    }
}

enum SectionVisibility {
    Always,
}

impl SectionVisibility {
    fn is_visible(&self) -> bool {
        match self {
            SectionVisibility::Always => true,
        }
    }
}

struct SectionEntry {
    icon: IconName,
    title: &'static str,
    action: &'static dyn Action,
    visibility_guard: SectionVisibility,
}

impl SectionEntry {
    fn render(&self, button_index: usize, focus: &FocusHandle) -> Option<impl IntoElement> {
        self.visibility_guard.is_visible().then(|| {
            SectionButton::new(
                self.title,
                self.icon,
                self.action,
                button_index,
                focus.clone(),
            )
        })
    }
}

const CONTENT: (Section<4>, Section<3>) = (
    Section {
        title: "Get Started",
        entries: [
            SectionEntry {
                icon: IconName::Plus,
                title: "New File",
                action: &NewFile,
                visibility_guard: SectionVisibility::Always,
            },
            SectionEntry {
                icon: IconName::FolderOpen,
                title: "Open Project",
                action: &Open::DEFAULT,
                visibility_guard: SectionVisibility::Always,
            },
            SectionEntry {
                icon: IconName::CloudDownload,
                title: "Clone Repository",
                action: &GitClone,
                visibility_guard: SectionVisibility::Always,
            },
            SectionEntry {
                icon: IconName::ListCollapse,
                title: "Open Command Palette",
                action: &command_palette::Toggle,
                visibility_guard: SectionVisibility::Always,
            },
        ],
    },
    Section {
        title: "Configure",
        entries: [
            SectionEntry {
                icon: IconName::Settings,
                title: "Open Settings",
                action: &OpenSettings,
                visibility_guard: SectionVisibility::Always,
            },
            SectionEntry {
                icon: IconName::Keyboard,
                title: "Customize Keymaps",
                action: &OpenKeymap,
                visibility_guard: SectionVisibility::Always,
            },
            SectionEntry {
                icon: IconName::Blocks,
                title: "Explore Extensions",
                action: &Extensions {
                    category_filter: None,
                    id: None,
                },
                visibility_guard: SectionVisibility::Always,
            },
        ],
    },
);

struct Section<const COLS: usize> {
    title: &'static str,
    entries: [SectionEntry; COLS],
}

impl<const COLS: usize> Section<COLS> {
    fn render(self, index_offset: usize, focus: &FocusHandle) -> impl IntoElement {
        v_flex()
            .min_w_full()
            .child(SectionHeader::new(self.title))
            .children(
                self.entries
                    .iter()
                    .enumerate()
                    .filter_map(|(index, entry)| entry.render(index_offset + index, focus)),
            )
    }
}

pub struct WelcomePage {
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    fallback_to_recent_projects: bool,
    recent_workspaces: Option<Vec<RecentWorkspace>>,
    /// What is checked out in the projects of the list, by their directory.
    branches: HashMap<PathBuf, SharedString>,
}

impl WelcomePage {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        fallback_to_recent_projects: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        cx.on_focus(&focus_handle, window, |_, _, cx| cx.notify())
            .detach();

        if fallback_to_recent_projects {
            let fs = workspace
                .upgrade()
                .map(|ws| ws.read(cx).app_state().fs.clone());
            let db = WorkspaceDb::global(cx);
            cx.spawn_in(window, async move |this: WeakEntity<Self>, cx| {
                let Some(fs) = fs else { return };
                let workspaces = db
                    .recent_project_workspaces(fs.as_ref())
                    .await
                    .log_err()
                    .unwrap_or_default();

                let directories: Vec<PathBuf> = workspaces
                    .iter()
                    .take(MOST_RECENT_PROJECTS)
                    .filter(|one| matches!(one.location, SerializedWorkspaceLocation::Local))
                    .filter_map(|one| one.paths.paths().first().cloned())
                    .collect();
                let is_open = this.update(cx, |this, cx| {
                    this.recent_workspaces = Some(workspaces);
                    cx.notify();
                });
                if is_open.is_err() {
                    return;
                }

                let mut branches = HashMap::default();
                for directory in directories {
                    if let Some(branch) = branch_checked_out_in(fs.as_ref(), &directory).await {
                        branches.insert(directory, SharedString::from(branch));
                    }
                }
                this.update(cx, |this, cx| {
                    this.branches = branches;
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }

        WelcomePage {
            workspace,
            focus_handle,
            fallback_to_recent_projects,
            recent_workspaces: None,
            branches: HashMap::default(),
        }
    }

    fn details_of(&self, workspace: &RecentWorkspace) -> ProjectDetails {
        let directory = workspace.paths.paths().first();
        let is_local = matches!(workspace.location, SerializedWorkspaceLocation::Local);
        let path = directory.map(|directory| match is_local {
            true => directory.compact().to_string_lossy().into_owned(),
            false => directory.to_string_lossy().into_owned(),
        });
        let opened = OffsetDateTime::from_unix_timestamp(workspace.timestamp.timestamp())
            .log_err()
            .map(|opened| {
                time_format::format_localized_timestamp(
                    opened,
                    OffsetDateTime::now_utc(),
                    UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC),
                    TimestampFormat::Relative,
                )
            });
        ProjectDetails {
            path: path.unwrap_or_default().into(),
            branch: directory.and_then(|directory| self.branches.get(directory).cloned()),
            opened: opened.map(SharedString::from),
        }
    }

    fn select_next(&mut self, _: &SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        window.focus_next(cx);
        cx.notify();
    }

    fn select_previous(&mut self, _: &SelectPrevious, window: &mut Window, cx: &mut Context<Self>) {
        window.focus_prev(cx);
        cx.notify();
    }

    fn open_recent_project(
        &mut self,
        action: &OpenRecentProject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(recent_workspaces) = &self.recent_workspaces {
            if let Some(workspace) = recent_workspaces.get(action.index) {
                let is_local = matches!(workspace.location, SerializedWorkspaceLocation::Local);

                if is_local {
                    let paths = workspace.paths.paths().to_vec();
                    match WorkspaceSettings::get_global(cx).default_open_behavior {
                        DefaultOpenBehavior::ExistingWindow => {
                            self.open_recent_project_paths(OpenMode::Activate, paths, window, cx);
                        }
                        DefaultOpenBehavior::NewWindow => {
                            self.open_recent_project_paths(OpenMode::NewWindow, paths, window, cx);
                        }
                        DefaultOpenBehavior::Ask => {
                            let answer = window.prompt(
                                PromptLevel::Info,
                                "Open project in a new window or this one?",
                                None,
                                &["This Window", "New Window"],
                                cx,
                            );
                            cx.spawn_in(window, async move |this, cx| {
                                let open_mode = if answer.await.log_err() == Some(1) {
                                    OpenMode::NewWindow
                                } else {
                                    OpenMode::Activate
                                };
                                this.update_in(cx, |this, window, cx| {
                                    this.open_recent_project_paths(open_mode, paths, window, cx);
                                })
                                .ok();
                            })
                            .detach();
                        }
                    }
                } else {
                    use zed_actions::OpenRecent;
                    window.dispatch_action(OpenRecent::default().boxed_clone(), cx);
                }
            }
        }
    }

    fn open_recent_project_paths(
        &mut self,
        open_mode: OpenMode,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace
            .update(cx, |workspace, cx| {
                workspace
                    .open_workspace_for_paths(open_mode, paths, window, cx)
                    .detach_and_log_err(cx);
            })
            .log_err();
    }

    fn render_agent_card(&self, tab_index: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let focus = self.focus_handle.clone();
        let color = cx.theme().colors();

        let description = "Run multiple threads at once, mix and match any ACP-compatible agent, and keep work conflict-free with worktrees.";

        v_flex()
            .w_full()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(color.border_variant)
            .bg(linear_gradient(
                360.,
                linear_color_stop(color.editor_background, 0.45),
                linear_color_stop(color.panel_background, 1.0),
            ))
            .child(
                h_flex()
                    .gap_1p5()
                    .child(
                        Icon::new(IconName::ZedAssistant)
                            .color(Color::Muted)
                            .size(IconSize::Small),
                    )
                    .child(Label::new("Collaborate with Agents")),
            )
            .child(
                Label::new(description)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .mb_2(),
            )
            .child(
                Button::new("open-agent", "Open Agent Panel")
                    .full_width()
                    .tab_index(tab_index as isize)
                    .style(ButtonStyle::Outlined)
                    .key_binding(
                        KeyBinding::for_action_in(&ToggleFocus, &self.focus_handle, cx)
                            .size(rems_from_px(12_f32)),
                    )
                    .on_click(move |_, window, cx| {
                        focus.dispatch_action(&ToggleWorkspaceSidebar, window, cx);
                        focus.dispatch_action(&ToggleFocus, window, cx);
                    }),
            )
    }

    fn render_recent_project_section(
        &self,
        recent_projects: Vec<impl IntoElement>,
    ) -> impl IntoElement {
        v_flex()
            .w_full()
            .child(SectionHeader::new("Recent Projects"))
            .children(recent_projects)
    }

    fn render_recent_project(
        &self,
        project_index: usize,
        tab_index: usize,
        workspace: &RecentWorkspace,
    ) -> impl IntoElement + use<> {
        let name = project_name(&workspace.identity_paths);

        let (icon, title) = match &workspace.location {
            SerializedWorkspaceLocation::Local => (IconName::Folder, name),
            SerializedWorkspaceLocation::Remote(_) => (IconName::Server, name),
        };

        SectionButton::new(
            title,
            icon,
            &OpenRecentProject {
                index: project_index,
            },
            tab_index,
            self.focus_handle.clone(),
        )
        .details(self.details_of(workspace))
    }
}

impl Render for WelcomePage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (first_section, second_section) = CONTENT;
        let first_section_entries = first_section.entries.len();
        let mut next_tab_index = first_section_entries + second_section.entries.len();

        let ai_enabled = AgentSettings::get_global(cx).enabled(cx);

        let recent_projects = self
            .recent_workspaces
            .as_ref()
            .into_iter()
            .flatten()
            .take(MOST_RECENT_PROJECTS)
            .enumerate()
            .map(|(index, workspace)| {
                self.render_recent_project(index, first_section_entries + index, workspace)
            })
            .collect::<Vec<_>>();

        let showing_recent_projects =
            self.fallback_to_recent_projects && !recent_projects.is_empty();
        let second_section = if showing_recent_projects {
            self.render_recent_project_section(recent_projects)
                .into_any_element()
        } else {
            second_section
                .render(first_section_entries, &self.focus_handle)
                .into_any_element()
        };

        let welcome_label = if self.fallback_to_recent_projects {
            "Welcome back to Zed"
        } else {
            "Welcome to Zed"
        };

        h_flex()
            .key_context("Welcome")
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::open_recent_project))
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .justify_center()
            .child(
                v_flex()
                    .id("welcome-content")
                    .p_8()
                    .max_w_128()
                    .when(showing_recent_projects, |page| page.max_w(rems(48.)))
                    .size_full()
                    .gap_6()
                    .justify_center()
                    .overflow_y_scroll()
                    .child(
                        h_flex()
                            .w_full()
                            .justify_center()
                            .mb_4()
                            .gap_4()
                            .child(Vector::square(VectorName::ZedLogo, rems_from_px(45_f32)))
                            .child(
                                v_flex().child(Headline::new(welcome_label)).child(
                                    Label::new("The editor for what's next")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .italic(),
                                ),
                            ),
                    )
                    .child(first_section.render(Default::default(), &self.focus_handle))
                    .child(second_section)
                    .when(ai_enabled && !showing_recent_projects, |this| {
                        let agent_tab_index = next_tab_index;
                        next_tab_index += 1;
                        this.child(self.render_agent_card(agent_tab_index, cx))
                    })
                    .when(!self.fallback_to_recent_projects, |this| {
                        this.child(
                            v_flex().gap_4().child(Divider::horizontal()).child(
                                Button::new("welcome-exit", "Return to Onboarding")
                                    .tab_index(next_tab_index as isize)
                                    .full_width()
                                    .label_size(LabelSize::XSmall)
                                    .on_click(|_, window, cx| {
                                        window.dispatch_action(OpenOnboarding.boxed_clone(), cx);
                                    }),
                            ),
                        )
                    }),
            )
    }
}

impl EventEmitter<ItemEvent> for WelcomePage {}

impl Focusable for WelcomePage {
    fn focus_handle(&self, _: &App) -> gpui::FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for WelcomePage {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        "Welcome".into()
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("New Welcome Page Opened")
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(crate::item::ItemEvent)) {
        f(*event)
    }
}

impl crate::SerializableItem for WelcomePage {
    fn serialized_item_kind() -> &'static str {
        "WelcomePage"
    }

    fn cleanup(
        workspace_id: crate::WorkspaceId,
        alive_items: Vec<crate::ItemId>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<gpui::Result<()>> {
        crate::delete_unloaded_items(
            alive_items,
            workspace_id,
            "welcome_pages",
            &persistence::WelcomePagesDb::global(cx),
            cx,
        )
    }

    fn deserialize(
        _project: Entity<project::Project>,
        workspace: gpui::WeakEntity<Workspace>,
        workspace_id: crate::WorkspaceId,
        item_id: crate::ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<gpui::Result<Entity<Self>>> {
        if persistence::WelcomePagesDb::global(cx)
            .get_welcome_page(item_id, workspace_id)
            .ok()
            .is_some_and(|is_open| is_open)
        {
            Task::ready(Ok(
                cx.new(|cx| WelcomePage::new(workspace, false, window, cx))
            ))
        } else {
            Task::ready(Err(anyhow::anyhow!("No welcome page to deserialize")))
        }
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: crate::ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<gpui::Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let db = persistence::WelcomePagesDb::global(cx);
        Some(cx.background_spawn(
            async move { db.save_welcome_page(item_id, workspace_id, true).await },
        ))
    }

    fn should_serialize(&self, event: &Self::Event) -> bool {
        event == &ItemEvent::UpdateTab
    }
}

mod persistence {
    use crate::WorkspaceDb;
    use db::{
        query,
        sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
        sqlez_macros::sql,
    };

    pub struct WelcomePagesDb(ThreadSafeConnection);

    impl Domain for WelcomePagesDb {
        const NAME: &str = stringify!(WelcomePagesDb);

        const MIGRATIONS: &[&str] = (&[sql!(
                    CREATE TABLE welcome_pages (
                        workspace_id INTEGER,
                        item_id INTEGER UNIQUE,
                        is_open INTEGER DEFAULT FALSE,

                        PRIMARY KEY(workspace_id, item_id),
                        FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                        ON DELETE CASCADE
                    ) STRICT;
        )]);
    }

    db::static_connection!(WelcomePagesDb, [WorkspaceDb]);

    impl WelcomePagesDb {
        query! {
            pub async fn save_welcome_page(
                item_id: crate::ItemId,
                workspace_id: crate::WorkspaceId,
                is_open: bool
            ) -> Result<()> {
                INSERT OR REPLACE INTO welcome_pages(item_id, workspace_id, is_open)
                VALUES (?, ?, ?)
            }
        }

        query! {
            pub fn get_welcome_page(
                item_id: crate::ItemId,
                workspace_id: crate::WorkspaceId
            ) -> Result<bool> {
                SELECT is_open
                FROM welcome_pages
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}

/// The branch of the repository a directory is in, or the commit where there is none.
async fn branch_checked_out_in(fs: &dyn Fs, directory: &Path) -> Option<String> {
    for above in directory.ancestors() {
        let dot_git = above.join(".git");
        let Some(metadata) = fs.metadata(&dot_git).await.ok().flatten() else {
            continue;
        };
        let git_directory = match metadata.is_dir {
            true => dot_git,
            // A linked worktree and a submodule only say where theirs is.
            false => {
                let written = fs.load(&dot_git).await.ok()?;
                above.join(written.strip_prefix("gitdir:")?.trim())
            }
        };
        let head = fs.load(&git_directory.join("HEAD")).await.ok()?;
        let head = head.trim();
        return match head.strip_prefix("ref: refs/heads/") {
            Some(branch) => Some(branch.to_string()),
            None => head
                .get(..7)
                .filter(|commit| commit.chars().all(|letter| letter.is_ascii_hexdigit()))
                .map(str::to_string),
        };
    }
    None
}

fn project_name(paths: &PathList) -> String {
    let joined = paths
        .paths()
        .iter()
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .collect::<Vec<_>>()
        .join(", ");
    if joined.is_empty() {
        "Untitled".to_string()
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::model::{SerializedPaneGroup, SerializedWorkspace};
    use fs::FakeFs;
    use gpui::{TestAppContext, VisualTestContext};
    use project::Project;

    async fn project_opened_at(
        db: &WorkspaceDb,
        id: i64,
        path: &str,
        timestamp: chrono::DateTime<chrono::Utc>,
    ) {
        db.save_workspace(SerializedWorkspace {
            id: crate::WorkspaceId::from_i64(id),
            location: SerializedWorkspaceLocation::Local,
            paths: PathList::new(&[path]),
            identity_paths: None,
            center_group: SerializedPaneGroup::Pane(Default::default()),
            window_bounds: None,
            centered_layout: false,
            display: None,
            docks: Default::default(),
            session_id: None,
            bookmarks: Default::default(),
            breakpoints: Default::default(),
            user_toolchains: Default::default(),
            recent_navigation_history: Vec::new(),
            window_id: None,
            path_style: util::paths::PathStyle::local(),
        })
        .await;
        db.set_timestamp_for_tests(
            crate::WorkspaceId::from_i64(id),
            timestamp.format("%Y-%m-%d %H:%M:%S").to_string(),
        )
        .await
        .expect("the time is kept");
    }

    #[gpui::test]
    async fn test_recent_projects_tell_their_branch_and_their_time(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/work",
            serde_json::json!({
                "shop": {
                    ".git": { "HEAD": "ref: refs/heads/a_branch_with_a_name_that_is_much_too_long\n" },
                    "till.go": "",
                },
                "library": {
                    ".git": { "HEAD": "0123456789abcdef0123456789abcdef01234567\n" },
                    "inside": { "a.go": "" },
                },
                "notes": { "a.md": "" },
                "linked": {
                    ".git": "gitdir: ../repositories/linked\n",
                    "a.go": "",
                },
                "repositories": { "linked": { "HEAD": "ref: refs/heads/feature/till\n" } },
            }),
        )
        .await;
        let db = cx.update(|cx| WorkspaceDb::global(cx));
        let now = chrono::Utc::now();
        for (id, path, ago) in [
            (1, "/work/shop", chrono::Duration::minutes(5)),
            (2, "/work/library/inside", chrono::Duration::hours(3)),
            (3, "/work/notes", chrono::Duration::days(3)),
            (4, "/work/linked", chrono::Duration::days(4)),
        ] {
            project_opened_at(&db, id, path, now - ago).await;
        }

        let project = Project::test(fs, [], cx).await;
        let window =
            cx.add_window(|window, cx| crate::MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |window, _| window.workspace().clone())
            .expect("the window is open");
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let handle = workspace.downgrade();
        let page = cx.update(|window, cx| cx.new(|cx| WelcomePage::new(handle, true, window, cx)));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(page.clone()), None, true, window, cx);
        });
        cx.run_until_parked();

        let told: Vec<_> = page.read_with(cx, |page, _| {
            let workspaces = page.recent_workspaces.iter().flatten();
            workspaces
                .map(|one| {
                    let details = page.details_of(one);
                    let text = |text: Option<SharedString>| text.unwrap_or_default().to_string();
                    (
                        details.path.to_string(),
                        text(details.branch),
                        text(details.opened),
                    )
                })
                .collect()
        });
        let row = |path: &str, branch: &str, opened: &str| {
            (path.to_string(), branch.to_string(), opened.to_string())
        };
        assert_eq!(
            told,
            [
                row(
                    "/work/shop",
                    "a_branch_with_a_name_that_is_much_too_long",
                    "5 minutes ago"
                ),
                row("/work/library/inside", "0123456", "3 hours ago"),
                row("/work/notes", "", "3 days ago"),
                row("/work/linked", "feature/till", "4 days ago"),
            ]
        );

        // Behind the entries of the first section.
        let first = CONTENT.0.entries.len();
        for width in [1400., 700., 420.] {
            cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(900.)));
            cx.run_until_parked();
            for (at, parts) in [
                (first, &["NAME", "PATH", "BRANCH", "OPENED", "KEYS"][..]),
                (first + 2, &["NAME", "PATH", "OPENED", "KEYS"]),
            ] {
                let bounds_of = |part: &str, cx: &mut VisualTestContext| {
                    let selector: &'static str =
                        Box::leak(format!("WELCOME-{at}-{part}").into_boxed_str());
                    cx.debug_bounds(selector)
                        .unwrap_or_else(|| panic!("{selector} is painted at {width}"))
                };
                let row = bounds_of("ROW", cx);
                assert!(row.right() <= gpui::px(width), "row {at} at {width}");
                let mut behind = row.left();
                for part in parts {
                    let bounds = bounds_of(part, cx);
                    assert!(
                        behind <= bounds.left() && bounds.right() <= row.right() + gpui::px(0.5),
                        "{part} of row {at} at {width}: {bounds:?} in {row:?}"
                    );
                    behind = bounds.right();
                }
                let name = bounds_of("NAME", cx);
                assert!(
                    name.size.width >= gpui::px(40.),
                    "the name of row {at} at {width}"
                );
                let path = bounds_of("PATH", cx);
                assert!(
                    path.left() - name.right() <= gpui::px(9.),
                    "the path of row {at} at {width} is not beside {name:?}: {path:?}"
                );
            }
        }
    }

    #[test]
    fn test_project_name_empty() {
        let paths = PathList::new::<&str>(&[]);
        assert_eq!(project_name(&paths), "Untitled");
    }

    #[test]
    fn test_project_name_single() {
        let paths = PathList::new(&["/home/user/my-project"]);
        assert_eq!(project_name(&paths), "my-project");
    }

    #[test]
    fn test_project_name_multiple() {
        // PathList sorts lexicographically, so filenames appear in alpha order
        let paths = PathList::new(&["/home/user/zed", "/home/user/api"]);
        assert_eq!(project_name(&paths), "api, zed");
    }

    #[test]
    fn test_project_name_root_path_filtered() {
        // A bare root "/" has no file_name(), falls back to "Untitled"
        let paths = PathList::new(&["/"]);
        assert_eq!(project_name(&paths), "Untitled");
    }
}
