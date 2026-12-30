mod new_project;

use crate::{
    NewFile, Open, OpenMode, PathList, SerializedWorkspaceLocation, Workspace, WorkspaceId,
    WorkspaceSettings,
    agent_workspace::{AgentPanelToggle, AgentTool, AgentToolTarget},
    item::{Item, ItemEvent},
    pane::ReopenClosedItem,
    persistence::{ProjectAvailability, WelcomeProject, WorkspaceDb},
};
use agent_settings::AgentSettings;
use git::Clone as GitClone;
use gpui::{
    Action, App, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    ParentElement, Render, Styled, Task, TaskExt, Window, actions,
};
use gpui::{ScrollStrategy, UniformListScrollHandle, WeakEntity};
use menu::{SelectNext, SelectPrevious};
pub use new_project::NewProject;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::{DefaultOpenBehavior, Settings};
use ui::{ButtonLike, Divider, DividerColor, KeyBinding, Vector, VectorName, prelude::*};
use ui_input::{ErasedEditorEvent, InputField};
use util::{ResultExt, paths::PathExt};
use zed_actions::{
    Extensions, OpenKeymap, OpenSettings, assistant::ToggleFocus, file_finder, project_panel,
};

#[derive(PartialEq, Clone, Debug, Deserialize, Serialize, JsonSchema, Action)]
#[action(namespace = welcome)]
#[serde(transparent)]
pub struct OpenRecentProject {
    pub index: usize,
}

actions!(
    zed,
    [
        /// Show the Luma welcome screen.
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

#[derive(IntoElement)]
struct SectionButton {
    label: SharedString,
    icon: IconName,
    action: Box<dyn Action>,
    panel: Option<AgentPanelToggle>,
    compact: bool,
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
            icon,
            action: action.boxed_clone(),
            panel: None,
            compact: false,
            tab_index,
            focus_handle,
        }
    }
}

impl RenderOnce for SectionButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id = format!("workspace-button-{}-{}", self.label, self.tab_index);
        let binding = KeyBinding::for_action_in(&*self.action, &self.focus_handle, cx)
            .size(rems_from_px(12_f32));

        ButtonLike::new(id)
            .aria_label(self.label.clone())
            .when(self.compact, |button| {
                let label = self.label.clone();
                let action = self.action.boxed_clone();
                let focus = self.focus_handle.clone();
                button.tooltip(move |_, cx| {
                    ui::Tooltip::for_action_in(label.clone(), action.as_ref(), &focus, cx)
                })
            })
            .when_some(
                binding.keyboard_shortcut_text(window, cx),
                |button, shortcut| button.aria_keyshortcuts(shortcut),
            )
            .when_some(self.panel.as_ref(), |button, panel| {
                button
                    .toggle_state(panel.active)
                    .aria_expanded(panel.active)
                    .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
            })
            .tab_index(self.tab_index as isize)
            .full_width()
            .size(ButtonSize::Medium)
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .justify_between()
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_2()
                            .child(
                                Icon::new(self.icon)
                                    .color(Color::Muted)
                                    .size(IconSize::Small),
                            )
                            .child(
                                Label::new(self.label)
                                    .when(self.compact, |label| label.size(LabelSize::Small))
                                    .truncate(),
                            ),
                    )
                    .when(!self.compact, |row| row.child(binding)),
            )
            .on_click(move |_, window, cx| {
                if let Some(panel) = &self.panel {
                    panel.toggle(window, cx);
                } else {
                    self.focus_handle.dispatch_action(&*self.action, window, cx)
                }
            })
    }
}

pub(super) fn idle_actions(
    focus: FocusHandle,
    split: bool,
    can_reopen: bool,
    tools: Option<Vec<AgentTool>>,
    size: gpui::Size<Pixels>,
    window: &Window,
    cx: &App,
) -> gpui::Stateful<Div> {
    let narrow = size.width < window.rem_size() * 16.;
    let mut rows = Vec::new();
    let mut add = |id: &'static str, title: &'static str, icon, action: &dyn Action| {
        let mut button = SectionButton::new(ui::t(title), icon, action, rows.len(), focus.clone());
        button.compact = narrow;
        rows.push(div().w_full().debug_selector(|| id.into()).child(button));
    };
    add(
        "idle-find",
        "Search Everywhere",
        IconName::MagnifyingGlass,
        &zed_actions::search::SearchEverywhere,
    );
    if !split && tools.is_none() {
        add(
            "idle-project",
            "Project",
            IconName::FileTree,
            &project_panel::ToggleFocus,
        );
        add(
            "idle-go-to-file",
            "Go to File",
            IconName::File,
            &zed_actions::search::FindFile,
        );
        add(
            "idle-recent",
            "Recent Files",
            IconName::Clock,
            &file_finder::RecentFiles,
        );
        add(
            "idle-search",
            "Find in Files",
            IconName::FolderSearch,
            &zed_actions::search::FindInFiles,
        );
    }
    add("idle-new", "New File", IconName::Plus, &NewFile);
    if can_reopen {
        add(
            "idle-reopen",
            "Reopen Closed Tab",
            IconName::HistoryRerun,
            &ReopenClosedItem,
        );
    }
    if !split {
        add(
            "idle-find-action",
            "Find Action",
            IconName::Command,
            &zed_actions::search::FindAction,
        );
        if tools.is_none() && AgentSettings::get_global(cx).enabled(cx) {
            add(
                "idle-agent",
                "Open Agent Panel",
                IconName::LumaAssistant,
                &ToggleFocus,
            );
        }
    }

    let compact = tools.is_some() || size.height < window.rem_size() * 30.;
    if let Some(tools) = tools {
        let mut group = v_flex()
            .w_full()
            .gap_1()
            .mt_2()
            .child(SectionHeader::new(ui::t("Tool Windows")));
        for (index, tool) in tools.into_iter().enumerate() {
            let row = div().w_full().debug_selector(|| match &tool.target {
                AgentToolTarget::Panel(panel) => format!("idle-tool-{}", panel.name),
                AgentToolTarget::Command(id) => (*id).into(),
            });
            group = group.child(row.child(SectionButton {
                label: tool.label.into(),
                icon: tool.icon,
                action: tool.action,
                compact: narrow,
                panel: match tool.target {
                    AgentToolTarget::Panel(panel) => Some(panel),
                    AgentToolTarget::Command(_) => None,
                },
                tab_index: rows.len() + index,
                focus_handle: focus.clone(),
            }));
        }
        rows.push(group);
    }

    v_flex()
        .id("idle-actions")
        .debug_selector(|| "idle-actions".into())
        .size_full()
        .overflow_y_scroll()
        .items_center()
        .when_else(narrow, |area| area.px_1(), |area| area.px_3())
        .py_3()
        .child(div().flex_1())
        .child(
            v_flex()
                .w_full()
                .max_w(rems(21.))
                .flex_none()
                .gap_1()
                .when(!split, |content| {
                    let logo_size = if compact { 40_f32 } else { 88_f32 };
                    content.when(!compact, |content| content.pb_12()).child(
                        h_flex()
                            .debug_selector(|| "idle-logo".into())
                            .justify_center()
                            .when(compact, |logo| logo.mb_2())
                            .when(!compact, |logo| logo.mb_5())
                            .opacity(0.4)
                            .child(
                                Vector::square(VectorName::LumaLogo, rems_from_px(logo_size))
                                    .color(Color::Muted),
                            ),
                    )
                })
                // Workspace actions such as NewFile use the active pane, even when
                // a button dispatches the action through a different focus handle.
                .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                    focus.focus(window, cx);
                })
                .children(rows),
        )
        .child(div().flex_1())
}

actions!(
    welcome,
    [
        /// Focus the search field in Recent Projects.
        FocusSearch,
        /// Select the next matching project.
        NextProject,
        /// Select the previous matching project.
        PreviousProject
    ]
);

pub(super) fn init(cx: &mut App) {
    crate::register_serializable_item::<WelcomePage>(cx);
    let registry = cx.default_global::<crate::SerializableItemRegistry>();
    // Stored tabs used a distinct table. Read the old row once, then serialize
    // the actual WelcomePage type so the removed setup screen cannot return.
    if let Some(current) = registry.descriptors_by_kind.get("WelcomePage").copied() {
        registry.descriptors_by_kind.insert(
            "OnboardingPage".into(),
            crate::SerializableItemDescriptor {
                deserialize: |_, workspace, workspace_id, item_id, window, cx| {
                    let row = previous_pages::OnboardingPagesDb::global(cx)
                        .get_onboarding_page(item_id, workspace_id);
                    Task::ready(row.and_then(|row| {
                        anyhow::ensure!(row.is_some(), "Missing saved setup page");
                        let page = cx.new(|cx| WelcomePage::new(workspace, window, cx));
                        Ok(Box::new(page) as Box<dyn crate::item::ItemHandle>)
                    }))
                },
                // The new item ids can't establish ownership of old rows. The
                // foreign key still retires them when their workspace is removed.
                cleanup: |_, _, _, _| Task::ready(Ok(())),
                ..current
            },
        );
    }
    cx.observe_new(|workspace: &mut Workspace, _, _| new_project::register(workspace))
        .detach();
    cx.on_action(|_: &ShowWelcome, cx| {
        crate::with_active_or_new_workspace(cx, |workspace, window, cx| {
            workspace
                .with_local_workspace(window, cx, |workspace, window, cx| {
                    let existing = workspace.items_of_type::<WelcomePage>(cx).next();
                    if let Some(page) = existing {
                        workspace.activate_item(&page, true, true, window, cx);
                        page.update(cx, |page, cx| page.reload(window, cx));
                    } else if workspace.active_pane().read(cx).items_len() == 0
                        && workspace.panes().len() == 1
                        && workspace
                            .project()
                            .read(cx)
                            .visible_worktrees(cx)
                            .next()
                            .is_none()
                        && !workspace.is_agent_mode()
                    {
                        let pane = workspace.active_pane().read(cx);
                        if let Some(page) = pane.welcome_page().cloned() {
                            page.update(cx, |page, cx| {
                                page.reload(window, cx);
                                window.focus(&page.focus_handle, cx);
                            });
                        } else {
                            window.focus(&pane.focus_handle(cx), cx);
                        }
                    } else {
                        let owner = cx.weak_entity();
                        let page = cx.new(|cx| WelcomePage::new(owner, window, cx));
                        workspace.add_item_to_active_pane(Box::new(page), None, true, window, cx);
                    }
                })
                .detach_and_log_err(cx);
        });
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Projects,
    Customize,
}

struct ProjectRow {
    project: WelcomeProject,
    name: SharedString,
    location: SharedString,
    search_text: String,
}

impl ProjectRow {
    fn new(project: WelcomeProject) -> Self {
        let name = project_name(&project.workspace.identity_paths);
        let paths = project
            .workspace
            .paths
            .ordered_paths()
            .map(|path| match project.workspace.location {
                SerializedWorkspaceLocation::Local => path.compact().to_string_lossy().into_owned(),
                SerializedWorkspaceLocation::Remote(_) => path.to_string_lossy().into_owned(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let location = match &project.workspace.location {
            SerializedWorkspaceLocation::Local => paths,
            SerializedWorkspaceLocation::Remote(remote) => {
                format!("{} · {paths}", remote.display_name())
            }
        };
        let search_text = format!("{name} {location}").to_lowercase();
        Self {
            project,
            name: name.into(),
            location: location.into(),
            search_text,
        }
    }

    fn id(&self) -> WorkspaceId {
        self.project.workspace.workspace_id
    }

    fn problem(&self) -> Option<&'static str> {
        match self.project.availability {
            ProjectAvailability::Available => None,
            ProjectAvailability::Missing => Some(ui::t("Project folder not found")),
            ProjectAvailability::Inaccessible => Some(ui::t("Cannot access project folder")),
        }
    }
}

pub struct WelcomePage {
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    section: Section,
    search: Option<Entity<InputField>>,
    query: String,
    projects: Vec<ProjectRow>,
    matches: Vec<usize>,
    selected: Option<WorkspaceId>,
    scroll: UniformListScrollHandle,
    load: Option<Task<()>>,
    opening: Option<WorkspaceId>,
    error: Option<&'static str>,
}

impl WelcomePage {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // A page can be created while its owning workspace is being restored.
        cx.defer_in(window, |this, window, cx| this.reload(window, cx));
        Self {
            workspace,
            focus_handle: cx.focus_handle(),
            section: Section::Projects,
            search: None,
            query: String::new(),
            projects: Vec::new(),
            matches: Vec::new(),
            selected: None,
            scroll: UniformListScrollHandle::new(),
            load: None,
            opening: None,
            error: None,
        }
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.opening.is_some() {
            return;
        }
        self.error = None;
        let owner = self.workspace.clone();
        let db = WorkspaceDb::global(cx);
        self.load = Some(cx.spawn_in(window, async move |this, cx| {
            let Ok(fs) = owner.read_with(cx, |workspace, _| workspace.app_state().fs.clone())
            else {
                return;
            };
            let result = cx
                .background_spawn(async move {
                    db.welcome_projects(fs.as_ref()).await.map(|projects| {
                        projects
                            .into_iter()
                            .map(ProjectRow::new)
                            .collect::<Vec<_>>()
                    })
                })
                .await;
            if let Some(page) = this.upgrade() {
                page.update_in(cx, |this, window, cx| {
                    this.load = None;
                    match result {
                        Ok(projects) => {
                            this.projects = projects;
                            this.refilter();
                            if !this.projects.is_empty()
                                && this.search.is_none()
                                && ui_input::ERASED_EDITOR_FACTORY.get().is_some()
                            {
                                this.create_search(window, cx);
                            }
                        }
                        Err(error) => {
                            log::warn!("Cannot read recent projects: {error:#}");
                            this.error = Some(ui::t("Could not load recent projects."));
                        }
                    }
                    cx.notify();
                })
                .log_err();
            }
        }));
        cx.notify();
    }

    fn create_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let search = cx.new(|cx| {
            InputField::new(window, cx, ui::t("Search projects"))
                .start_icon(IconName::MagnifyingGlass)
                .tab_index(0)
        });
        let page = cx.weak_entity();
        let editor = search.read(cx).editor().clone();
        editor
            .subscribe(
                Box::new(move |event, _, cx| {
                    if event == ErasedEditorEvent::BufferEdited {
                        let page = page.clone();
                        cx.defer(move |cx| {
                            if let Some(page) = page.upgrade() {
                                page.update(cx, |page, cx| {
                                    if let Some(search) = &page.search {
                                        page.query = search.read(cx).text(cx).trim().to_lowercase();
                                        page.refilter();
                                        cx.notify();
                                    }
                                });
                            }
                        });
                    }
                }),
                window,
                cx,
            )
            .detach();
        self.search = Some(search);
    }

    fn selected_index(&self) -> Option<usize> {
        let selected = self.selected?;
        self.matches.iter().position(|index| {
            self.projects
                .get(*index)
                .is_some_and(|row| row.id() == selected)
        })
    }

    fn refilter(&mut self) {
        let terms = self.query.split_whitespace().collect::<Vec<_>>();
        self.matches = self
            .projects
            .iter()
            .enumerate()
            .filter(|(_, row)| terms.iter().all(|term| row.search_text.contains(term)))
            .map(|(index, _)| index)
            .collect();
        let position = self.selected_index().unwrap_or(0);
        self.select(position);
    }

    fn select(&mut self, position: usize) {
        self.selected = self
            .matches
            .get(position)
            .and_then(|index| self.projects.get(*index))
            .map(ProjectRow::id);
        if self.selected.is_some() {
            self.scroll
                .scroll_to_item(position, ScrollStrategy::Nearest);
        }
    }

    fn move_by(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.matches.is_empty() || self.section != Section::Projects {
            cx.propagate();
            return;
        }
        let next = self
            .selected_index()
            .unwrap_or(0)
            .saturating_add_signed(delta)
            .min(self.matches.len().saturating_sub(1));
        self.select(next);
        cx.notify();
    }

    fn open_recent_project(
        &mut self,
        action: &OpenRecentProject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self
            .matches
            .get(action.index)
            .and_then(|index| self.projects.get(*index))
        {
            self.open(row.id(), window, cx);
        }
    }

    fn open(&mut self, id: WorkspaceId, window: &mut Window, cx: &mut Context<Self>) {
        if self.section != Section::Projects || self.opening.is_some() || self.load.is_some() {
            return;
        }
        let Some(row) = self
            .matches
            .iter()
            .filter_map(|index| self.projects.get(*index))
            .find(|row| row.id() == id)
        else {
            return;
        };
        if matches!(
            row.project.workspace.location,
            SerializedWorkspaceLocation::Remote(_)
        ) {
            window.dispatch_action(zed_actions::OpenRecent::default().boxed_clone(), cx);
            return;
        }
        let Some(owner) = self.workspace.upgrade() else {
            return;
        };
        let fs = owner.read(cx).app_state().fs.clone();
        let project = row.project.clone();
        self.selected = Some(id);
        self.opening = Some(id);
        self.error = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let fs_for_check = fs.clone();
            let (project, state) = cx
                .background_spawn(async move {
                    let state = project.check(fs_for_check.as_ref()).await;
                    (project, state)
                })
                .await;
            let Some(page) = this.upgrade() else { return };
            let task = page.update_in(cx, |page, window, cx| {
                page.opening = None;
                cx.notify();
                let row = page.projects.iter_mut().find(|row| row.id() == id)?;
                if row.project != project {
                    return None;
                }
                row.project.availability = state;
                if state != ProjectAvailability::Available
                    || page.selected != Some(id)
                    || page.section != Section::Projects
                    || !page.focus_handle.is_rendered(window)
                    || window
                        .root::<crate::MultiWorkspace>()
                        .flatten()
                        .is_none_or(|multi| multi.read(cx).workspace() != &owner)
                {
                    return None;
                }
                let paths = project.workspace.paths.ordered_paths().cloned().collect();
                let mode = match WorkspaceSettings::get_global(cx).default_open_behavior {
                    DefaultOpenBehavior::ExistingWindow => OpenMode::Activate,
                    DefaultOpenBehavior::NewWindow => OpenMode::NewWindow,
                };
                owner.update(cx, |workspace, cx| {
                    if !workspace.owns_window_chrome() || workspace.has_active_modal(window, cx) {
                        return None;
                    }
                    page.opening = Some(id);
                    Some(workspace.open_workspace_for_paths(mode, paths, window, cx))
                })
            });
            let Some(task) = task.log_err().flatten() else {
                return;
            };
            let opened = match task.await {
                Ok(workspace) => {
                    let paths = project.workspace.paths.paths();
                    let resolved = futures::future::try_join_all(
                        paths.iter().map(|path| fs.canonicalize(path)),
                    )
                    .await;
                    workspace.update(cx, |workspace, cx| {
                        let project = workspace.project().read(cx);
                        let visible = project.is_local()
                            && resolved.is_ok_and(|roots| {
                                roots.iter().all(|root| {
                                    project.visibility_for_path(root, false, cx) == Some(true)
                                })
                            });
                        if !visible && workspace.owns_window_chrome() {
                            workspace
                                .show_error(ui::t("Could not open the project.").to_owned(), cx);
                        }
                        visible
                    })
                }
                Err(error) => {
                    log::warn!("Failed to open recent project: {error:#}");
                    false
                }
            };
            page.update(cx, |page, cx| {
                page.opening = None;
                if !opened {
                    page.error = Some(ui::t("Could not open the project."));
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn switch(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        self.section = section;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        if self.projects.is_empty() {
            return;
        }
        self.section = Section::Projects;
        if let Some(search) = &self.search {
            let input = search.read(cx).editor().clone();
            input.select_all(window, cx);
            window.focus(&input.focus_handle(cx), cx);
        }
        cx.notify();
    }

    fn cancel(&mut self, _: &menu::Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.section == Section::Customize {
            self.switch(Section::Projects, window, cx);
        } else if let Some(search) = &self.search
            && !search.read(cx).is_empty(cx)
        {
            let input = search.read(cx).editor().clone();
            input.clear(window, cx);
        } else if !self.focus_handle.is_focused(window) {
            window.focus(&self.focus_handle, cx);
        } else {
            cx.propagate();
        }
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let in_search = self
            .search
            .as_ref()
            .is_some_and(|field| field.focus_handle(cx).contains_focused(window, cx));
        if self.section == Section::Projects && (in_search || self.focus_handle.is_focused(window))
        {
            if let Some(selected) = self.selected {
                self.open(selected, window, cx);
            } else if self.projects.is_empty() && self.load.is_none() {
                window.dispatch_action(Box::new(NewProject), cx);
            }
        } else {
            cx.propagate();
        }
    }

    fn navigation_button(
        &self,
        id: &'static str,
        title: &'static str,
        icon: IconName,
        active: bool,
        compact: bool,
    ) -> ButtonLike {
        ButtonLike::new(id)
            .aria_label(title)
            .tab_index(0_isize)
            .toggle_state(active)
            .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
            .height(rems(2.).into())
            .when(!compact, |button| button.full_width())
            .child(
                h_flex()
                    .min_w_0()
                    .when(!compact, |row| row.w_full().px_2())
                    .gap_2()
                    .child(Icon::new(icon).color(if active { Color::Accent } else { Color::Muted }))
                    .child(Label::new(title).truncate()),
            )
    }

    fn nav(&self, compact: bool, cx: &Context<Self>) -> Div {
        let colors = cx.theme().colors();
        let focus = self.focus_handle.clone();
        let group = if compact {
            h_flex().w_full().flex_wrap().border_b_1().items_center()
        } else {
            v_flex().h_full().w(rems(14.)).border_r_1()
        };
        group
            .flex_none()
            .gap_1()
            .p_2()
            .border_color(colors.border_variant)
            .bg(colors.panel_background)
            .when(!compact, |bar| {
                let version = release_channel::AppVersion::global(cx);
                bar.child(
                    h_flex()
                        .px_2()
                        .py_3()
                        .gap_2()
                        .child(Vector::square(VectorName::LumaLogo, rems(2.)))
                        .child(v_flex().child(Headline::new("Luma")).when(
                            version.major > 0,
                            |column| {
                                column.child(
                                    Label::new(format!(
                                        "{}.{}.{}",
                                        version.major, version.minor, version.patch
                                    ))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                                )
                            },
                        )),
                )
            })
            .child(
                self.navigation_button(
                    "welcome-projects",
                    ui::t("Projects"),
                    IconName::Folder,
                    self.section == Section::Projects,
                    compact,
                )
                .on_click(
                    cx.listener(|this, _, window, cx| this.switch(Section::Projects, window, cx)),
                ),
            )
            .child(
                self.navigation_button(
                    "welcome-customize",
                    ui::t("Customize"),
                    IconName::Settings,
                    self.section == Section::Customize,
                    compact,
                )
                .on_click(
                    cx.listener(|this, _, window, cx| this.switch(Section::Customize, window, cx)),
                ),
            )
            .child(
                self.navigation_button(
                    "welcome-plugins",
                    ui::t("Plugins"),
                    IconName::AgentPlugin,
                    false,
                    compact,
                )
                .on_click(move |_, window, cx| {
                    focus.dispatch_action(&Extensions::default(), window, cx)
                }),
            )
            .child(div().flex_1())
            .child(
                h_flex()
                    .gap_1()
                    .px_1()
                    .when(AgentSettings::get_global(cx).enabled(cx), |row| {
                        row.child(
                            IconButton::toolbar(
                                "welcome-agent",
                                IconName::LumaAssistant,
                                ui::t("Open Agent Panel"),
                            )
                            .on_click(|_, window, cx| {
                                window.dispatch_action(ToggleFocus.boxed_clone(), cx)
                            }),
                        )
                    })
                    .child(
                        IconButton::toolbar("welcome-file", IconName::FileAdd, ui::t("New File"))
                            .on_click(|_, window, cx| {
                                window.dispatch_action(NewFile.boxed_clone(), cx)
                            }),
                    ),
            )
    }

    fn preferences(&self, cx: &Context<Self>) -> Div {
        let mut content = v_flex()
            .id("welcome-preferences")
            .size_full()
            .overflow_y_scroll()
            .gap_2()
            .p_4()
            .child(Headline::new(ui::t("Customize")).size(HeadlineSize::Large));
        let add = |title: &'static str, icon: IconName, action: &dyn Action| {
            SectionButton::new(title, icon, action, 0, self.focus_handle.clone())
        };
        content = content
            .child(add(
                ui::t("Color theme"),
                IconName::Image,
                &zed_actions::theme_selector::Toggle::default(),
            ))
            .child(add(
                ui::t("Icon Theme"),
                IconName::FileCode,
                &zed_actions::icon_theme_selector::Toggle::default(),
            ))
            .child(add(ui::t("Keybindings"), IconName::Keyboard, &OpenKeymap))
            .child(add(
                ui::t("Open Settings"),
                IconName::Settings,
                &OpenSettings,
            ));
        if AgentSettings::get_global(cx).enabled(cx) {
            content = content.child(add(
                ui::t("Agent Settings"),
                IconName::LumaAssistant,
                &zed_actions::OpenSettingsPage {
                    page: "AI".into(),
                    target: Some(zed_actions::OpenSettingsAtTarget::User),
                },
            ));
        }
        div().size_full().child(content)
    }

    fn action_button(
        &self,
        id: &'static str,
        title: &'static str,
        icon: IconName,
        action: &dyn Action,
        large: bool,
        compact: bool,
        cx: &Context<Self>,
    ) -> ButtonLike {
        let focus = self.focus_handle.clone();
        let trigger = action.boxed_clone();
        let tooltip = action.boxed_clone();
        let content = if large && !compact {
            v_flex().w(rems(8.25)).gap_2().py_3()
        } else {
            h_flex()
                .gap_1p5()
                .when(compact && large, |row| row.w_full().gap_3().px_3().py_2())
        };
        let label = if !large && id == "welcome-open" {
            ui::t("Open")
        } else {
            title
        };
        let large_icon = large && !compact;
        let color = if large || id == "welcome-new" {
            Color::Accent
        } else {
            Color::Muted
        };
        ButtonLike::new(id)
            .tab_index(0_isize)
            .aria_label(title)
            .when(large, |button| {
                button
                    .auto_height()
                    .when(compact, |button| button.full_width())
            })
            .when(!large, |button| button.style(ButtonStyle::Outlined))
            .child(
                content
                    .items_center()
                    .child(
                        Icon::new(icon)
                            .size(if large_icon {
                                IconSize::Custom(rems(2.))
                            } else {
                                IconSize::Medium
                            })
                            .color(color),
                    )
                    .child(Label::new(label).truncate())
                    .when(large && compact, |row| {
                        row.child(div().flex_1()).child(KeyBinding::for_action_in(
                            action,
                            &self.focus_handle,
                            cx,
                        ))
                    }),
            )
            .tooltip(move |_, cx| ui::Tooltip::for_action(title, tooltip.as_ref(), cx))
            .on_click(move |_, window, cx| focus.dispatch_action(&*trigger, window, cx))
    }

    fn project_actions(&self, large: bool, compact: bool, cx: &Context<Self>) -> Div {
        let row = if large && compact {
            v_flex().w_full().max_w(rems(18.))
        } else {
            h_flex().flex_wrap().items_center().justify_center()
        };
        row.gap_2()
            .child(self.action_button(
                "welcome-new",
                ui::t("New Project"),
                IconName::FolderAdd,
                &NewProject,
                large,
                compact,
                cx,
            ))
            .child(self.action_button(
                "welcome-open",
                ui::t("Open Project"),
                IconName::FolderOpen,
                &Open::DEFAULT,
                large,
                compact,
                cx,
            ))
            .child(self.action_button(
                "welcome-clone",
                ui::t("Clone Repository"),
                IconName::GitBranch,
                &GitClone,
                large,
                compact,
                cx,
            ))
    }

    fn render_row(&self, row: &ProjectRow, cx: &Context<Self>) -> AnyElement {
        let id = row.id();
        let selected = self.selected == Some(id);
        let pending = self.opening == Some(id);
        let reason = row.problem();
        let docs = row.location.clone();
        let icon = if reason.is_some() {
            IconName::Warning
        } else if matches!(
            row.project.workspace.location,
            SerializedWorkspaceLocation::Local
        ) {
            IconName::Folder
        } else {
            IconName::Server
        };
        ui::ListItem::new(("recent-project", i64::from(id) as usize))
            .height(rems(3.5))
            .inset(true)
            .rounded()
            .aria_role(gpui::Role::ListBoxOption)
            .aria_label(row.name.clone())
            .aria_description(
                reason
                    .map(|text| format!("{docs} · {text}"))
                    .unwrap_or_else(|| docs.to_string()),
            )
            .toggle_state(selected)
            .when(selected, |item| item.aria_active_descendant())
            .start_slot(
                Icon::new(icon)
                    .color(if reason.is_some() {
                        Color::Warning
                    } else if selected {
                        Color::Accent
                    } else {
                        Color::Muted
                    })
                    .size(IconSize::Custom(rems(1.25))),
            )
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .min_w_0()
                            .child(
                                Label::new(row.name.clone())
                                    .weight(gpui::FontWeight::MEDIUM)
                                    .truncate(),
                            )
                            .when_some(reason, |row, reason| {
                                row.child(
                                    Label::new(reason)
                                        .size(LabelSize::Small)
                                        .color(Color::Warning)
                                        .truncate(),
                                )
                            })
                            .when(pending, |row| {
                                row.child(
                                    Label::new(ui::t("Opening…"))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                            }),
                    )
                    .child(
                        Label::new(docs.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate_middle(),
                    ),
            )
            .tooltip(ui::Tooltip::text(docs))
            .on_click(cx.listener(move |this, _, window, cx| this.open(id, window, cx)))
            .into_any_element()
    }

    fn projects(&self, compact: bool, cx: &mut Context<Self>) -> Div {
        if self.projects.is_empty() {
            let logo = Vector::square(VectorName::LumaLogo, rems(3.));
            return div().size_full().child(
                v_flex()
                    .id("welcome-empty")
                    .size_full()
                    .p_4()
                    .overflow_y_scroll()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1())
                    .when(compact, |column| column.child(logo))
                    .child(Headline::new(ui::t("Welcome to Luma")).size(HeadlineSize::XLarge))
                    .child(
                        Label::new(ui::t("Create a new project or open an existing one."))
                            .color(Color::Muted)
                            .text_center(),
                    )
                    .child(
                        div()
                            .mt_4()
                            .when(compact, |row| row.w_full().flex().justify_center())
                            .child(self.project_actions(true, compact, cx)),
                    )
                    .when(self.load.is_some(), |column| {
                        column.child(
                            Label::new(ui::t("Loading recent projects…")).color(Color::Muted),
                        )
                    })
                    .when_some(self.error, |column, message| {
                        column
                            .child(Label::new(message).color(Color::Error))
                            .child(self.refresh_button(cx))
                    })
                    .child(div().flex_1()),
            );
        }
        let actions = self.project_actions(false, compact, cx);
        let search = h_flex()
            .flex_1()
            .min_w_0()
            .gap_1()
            .children(self.search.clone())
            .child(self.refresh_button(cx));
        let top = if compact {
            v_flex()
                .gap_2()
                .items_center()
                .child(actions)
                .child(search.w_full().flex_none())
        } else {
            h_flex().gap_3().child(search).child(actions)
        };
        v_flex()
            .size_full()
            .min_h_0()
            .child(
                top.w_full()
                    .p_3()
                    .flex_none()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant),
            )
            .when_some(self.error, |column, message| {
                column.child(
                    div()
                        .px_3()
                        .py_1()
                        .child(Label::new(message).color(Color::Error).truncate()),
                )
            })
            .when_else(
                self.matches.is_empty(),
                |column| {
                    column.child(
                        v_flex()
                            .flex_1()
                            .items_center()
                            .justify_center()
                            .child(Label::new(ui::t("No matching projects")).color(Color::Muted)),
                    )
                },
                |column| {
                    column.child(
                        div()
                            .id("recent-projects")
                            .role(gpui::Role::ListBox)
                            .aria_label(ui::t("Recent Projects"))
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .px_2()
                            .py_2()
                            .child(
                                gpui::uniform_list(
                                    "recent-projects-list",
                                    self.matches.len(),
                                    cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                                        range
                                            .filter_map(|index| {
                                                let record =
                                                    this.projects.get(*this.matches.get(index)?)?;
                                                Some(this.render_row(record, cx))
                                            })
                                            .collect::<Vec<_>>()
                                    }),
                                )
                                .track_scroll(&self.scroll)
                                .size_full(),
                            ),
                    )
                },
            )
    }

    fn refresh_button(&self, cx: &Context<Self>) -> IconButton {
        IconButton::toolbar(
            "refresh-projects",
            IconName::RefreshTitle,
            ui::t("Refresh recent projects"),
        )
        .disabled(self.load.is_some() || self.opening.is_some())
        .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx)))
    }

    fn content(&self, compact: bool, cx: &mut Context<Self>) -> Div {
        let layout = if compact { v_flex() } else { h_flex() };
        layout
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(self.nav(compact, cx))
            .child(
                div()
                    .min_w_0()
                    .min_h_0()
                    .flex_1()
                    .when_else(compact, |body| body.w_full(), |body| body.h_full())
                    .child(match self.section {
                        Section::Projects => self.projects(compact, cx),
                        Section::Customize => self.preferences(cx),
                    }),
            )
    }
}

impl Render for WelcomePage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = cx.entity();
        div()
            .id("project-home")
            .debug_selector(|| "empty-welcome".into())
            .track_focus(&self.focus_handle)
            .key_context("Welcome")
            .size_full()
            .on_action(cx.listener(Self::open_recent_project))
            .on_action(cx.listener(Self::focus_search))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(|this, _: &NextProject, _, cx| this.move_by(1, cx)))
            .on_action(cx.listener(|this, _: &PreviousProject, _, cx| this.move_by(-1, cx)))
            .on_action(|_: &SelectNext, window, cx| window.focus_next(cx))
            .on_action(|_: &SelectPrevious, window, cx| window.focus_prev(cx))
            .child(gpui::container_query(move |size, window, cx| {
                let compact = size.width < rems(53.).to_pixels(window.rem_size());
                page.update(cx, |this, cx| this.content(compact, cx))
            }))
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
        ui::t("Welcome").into()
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
            Task::ready(Ok(cx.new(|cx| WelcomePage::new(workspace, window, cx))))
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

mod previous_pages {
    use crate::WorkspaceDb;
    use db::{
        query,
        sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
        sqlez_macros::sql,
    };

    pub struct OnboardingPagesDb(ThreadSafeConnection);

    impl Domain for OnboardingPagesDb {
        const NAME: &str = stringify!(OnboardingPagesDb);

        const MIGRATIONS: &[&str] = &[
            sql!(
                        CREATE TABLE onboarding_pages (
                            workspace_id INTEGER,
                            item_id INTEGER UNIQUE,
                            page_number INTEGER,

                            PRIMARY KEY(workspace_id, item_id),
                            FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                            ON DELETE CASCADE
                        ) STRICT;
            ),
            sql!(
                        CREATE TABLE onboarding_pages_2 (
                            workspace_id INTEGER,
                            item_id INTEGER UNIQUE,

                            PRIMARY KEY(workspace_id, item_id),
                            FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                            ON DELETE CASCADE
                        ) STRICT;
                        INSERT INTO onboarding_pages_2 SELECT workspace_id, item_id FROM onboarding_pages;
                        DROP TABLE onboarding_pages;
                        ALTER TABLE onboarding_pages_2 RENAME TO onboarding_pages;
            ),
        ];
    }

    db::static_connection!(OnboardingPagesDb, [WorkspaceDb]);

    impl OnboardingPagesDb {
        #[cfg(test)]
        query! {
            pub async fn save_onboarding_page(
                item_id: crate::ItemId,
                workspace_id: crate::WorkspaceId
            ) -> Result<()> {
                INSERT OR REPLACE INTO onboarding_pages(item_id, workspace_id)
                VALUES (?, ?)
            }
        }

        query! {
            pub fn get_onboarding_page(
                item_id: crate::ItemId,
                workspace_id: crate::WorkspaceId
            ) -> Result<Option<crate::ItemId>> {
                SELECT item_id
                FROM onboarding_pages
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}

fn project_name(paths: &PathList) -> String {
    let joined = paths
        .paths()
        .iter()
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .collect::<Vec<_>>()
        .join(", ");
    if joined.is_empty() {
        ui::t("Untitled").to_string()
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MultiWorkspace, RecentWorkspace, SerializableItem, SerializableItemRegistry};
    use fs::Fs as _;
    use gpui::TestAppContext;
    use project::Project;

    fn recent(id: i64, path: &str) -> ProjectRow {
        let paths = PathList::new(&[path]);
        ProjectRow::new(WelcomeProject {
            workspace: RecentWorkspace {
                workspace_id: WorkspaceId::from_i64(id),
                location: SerializedWorkspaceLocation::Local,
                identity_paths: paths.clone(),
                paths,
                path_style: None,
                timestamp: chrono::Utc::now(),
            },
            availability: ProjectAvailability::Available,
        })
    }

    #[gpui::test]
    async fn welcome_keeps_selection_by_identity_and_rechecks_missing_projects(
        cx: &mut TestAppContext,
    ) {
        crate::tests::init_test(cx);
        let fs = fs::FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        cx.run_until_parked();
        let page = multi.read_with(&*cx, |multi, cx| {
            multi
                .workspace()
                .read(cx)
                .active_pane()
                .read(cx)
                .welcome_page()
                .expect("empty project home")
                .clone()
        });
        let missing = util::path!("/work/payments/orders");
        let selected = WorkspaceId::from_i64(13);
        page.update_in(cx, |page, window, cx| {
            page.projects = vec![
                recent(12, util::path!("/work/shipping/orders")),
                recent(13, missing),
                recent(14, util::path!("/work/billing/invoices")),
            ];
            page.refilter();
            assert_eq!(page.selected, Some(WorkspaceId::from_i64(12)));
            page.move_by(1, cx);
            assert_eq!(page.selected, Some(selected));
            page.projects.reverse();
            page.query = "payments orders".into();
            page.refilter();
            assert_eq!(page.selected, Some(selected));
            assert_eq!(page.matches.len(), 1);
            page.open(WorkspaceId::from_i64(12), window, cx);
            assert!(page.opening.is_none(), "filtered out row must not open");
            page.open(selected, window, cx);
            assert_eq!(page.opening, Some(selected));
        });
        cx.run_until_parked();
        page.update(cx, |page, _| {
            assert!(page.opening.is_none());
            let row = page
                .projects
                .iter()
                .find(|row| row.id() == selected)
                .expect("selection");
            assert_eq!(row.project.availability, ProjectAvailability::Missing);
            page.query = "not in list".into();
            page.refilter();
            assert_eq!(page.selected, None);
            assert!(page.matches.is_empty());
        });
        assert!(!fs.path_exists(std::path::Path::new(missing)));
        multi.read_with(&*cx, |multi, cx| {
            assert!(
                multi
                    .workspace()
                    .read(cx)
                    .project()
                    .read(cx)
                    .visible_worktrees(cx)
                    .next()
                    .is_none()
            );
        });
    }

    #[gpui::test]
    async fn welcome_restores_a_saved_setup_tab_as_a_project_page(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);
        cx.update(init);
        let fs = fs::FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let database = cx.update(|cx| WorkspaceDb::global(cx));
        let id = database.next_id().await.expect("workspace id");
        let other = database.next_id().await.expect("unrelated id");
        let legacy = cx.update(|cx| previous_pages::OnboardingPagesDb::global(cx));
        legacy.save_onboarding_page(41, id).await.expect("old tab");
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi.read_with(&*cx, |multi, _| multi.workspace().clone());
        workspace.update(cx, |workspace, _| workspace.set_database_id(id));
        let pane = workspace.read_with(&*cx, |workspace, _| workspace.active_pane().clone());
        let restore = |kind, owner, cx: &mut gpui::VisualTestContext| {
            pane.update_in(cx, |_, window, cx| {
                SerializableItemRegistry::deserialize(
                    kind,
                    project.clone(),
                    workspace.downgrade(),
                    owner,
                    41,
                    window,
                    cx,
                )
            })
        };
        assert!(restore("OnboardingPage", other, cx).await.is_err());
        let loaded = restore("OnboardingPage", id, cx)
            .await
            .expect("legacy read");
        let page = loaded.downcast::<WelcomePage>().expect("project home");
        let save = workspace.update(cx, |workspace, cx| {
            page.update(cx, |page, cx| {
                page.serialize(workspace, 41, true, cx).expect("new record")
            })
        });
        save.await.expect("save");
        let next = restore(WelcomePage::serialized_item_kind(), id, cx)
            .await
            .expect("second read");
        assert!(next.downcast::<WelcomePage>().is_some());
        cx.update(|window, cx| {
            SerializableItemRegistry::cleanup("OnboardingPage", id, Vec::new(), window, cx)
        })
        .await
        .expect("old records are read-only");
        assert_eq!(
            legacy.get_onboarding_page(41, id).expect("old record"),
            Some(41)
        );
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
