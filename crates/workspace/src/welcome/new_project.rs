use crate::{DismissDecision, ModalView, OpenMode, Workspace, WorkspaceSettings};
use fs::Fs;
use gpui::{
    AccessibleAction, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    PathPromptOptions, Role, ScrollHandle, Task, WeakEntity, accesskit::ActionData,
};
use settings::{DefaultOpenBehavior, Settings};
use std::{
    io,
    num::NonZeroU64,
    path::{Path, PathBuf},
};
use ui::{ModalFooter, TintColor, Tooltip, prelude::*};
use ui_input::{ErasedEditorEvent, InputField};
use util::ResultExt;

gpui::actions!(
    workspace,
    [
        /// Create a local project in a new, empty folder.
        NewProject
    ]
);

pub(super) fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &NewProject, window, cx| {
        if !active_local_workspace(workspace, cx) {
            if workspace.owns_window_chrome() {
                workspace.show_error(Problem::Owner.message().to_owned(), cx);
            }
            return;
        }
        if let Some(modal) = workspace.active_modal::<NewProjectModal>(cx) {
            window.focus(&modal.focus_handle(cx), cx);
            return;
        }
        let owner = cx.weak_entity();
        workspace.toggle_modal(window, cx, move |window, cx| {
            NewProjectModal::new(owner, window, cx)
        });
    });
}

fn active_local_workspace(workspace: &Workspace, cx: &App) -> bool {
    let project = workspace.project().read(cx);
    workspace.owns_window_chrome() && project.is_local() && !project.is_shared()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Problem {
    Owner,
    Name,
    Location,
    Exists,
    Select,
    Create,
    Open(NonZeroU64),
    Unverified,
}

impl Problem {
    fn message(self) -> &'static str {
        match self {
            Self::Owner => ui::t("Open a local, unshared project."),
            Self::Name => ui::t("Enter a valid folder name."),
            Self::Location => ui::t("Choose an existing local folder."),
            Self::Exists => ui::t("A file or folder with this name already exists."),
            Self::Select => ui::t("Could not select a folder. Try again."),
            Self::Create => ui::t(
                "Cannot create the project folder here. Check permissions or choose another location.",
            ),
            Self::Open(_) => ui::t("The folder was created but could not be opened."),
            Self::Unverified => {
                ui::t("The folder could not be verified. Select it again using File > Open.")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Editing,
    Creating,
    Opening,
    Failed(Problem),
}

impl Stage {
    fn busy(self) -> bool {
        matches!(self, Self::Creating | Self::Opening)
    }

    fn can_submit(self) -> bool {
        !self.busy() && self != Self::Failed(Problem::Unverified)
    }

    fn button_label(self) -> &'static str {
        match self {
            Self::Creating => ui::t("Creating…"),
            Self::Opening => ui::t("Opening…"),
            Self::Failed(Problem::Open(_)) => ui::t("Open"),
            _ => ui::t("Create"),
        }
    }
}

#[cfg(any(windows, test))]
fn valid_windows_name(name: &str) -> bool {
    if name.ends_with(['.', ' ']) || name.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*']) {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn project_path(name: &str, location: &str, home: Option<&Path>) -> Result<PathBuf, Problem> {
    // Comparing the raw component also rejects "name/" and "name/.", which
    // Path::components would otherwise normalize to one ordinary component.
    if name.trim().is_empty()
        || name.contains(char::is_control)
        || Path::new(name).file_name().is_none_or(|part| part != name)
    {
        return Err(Problem::Name);
    }
    #[cfg(windows)]
    if !valid_windows_name(name) {
        return Err(Problem::Name);
    }

    let parent = Path::new(location);
    let parent = if let Ok(relative) = parent.strip_prefix("~") {
        home.ok_or(Problem::Location)?.join(relative)
    } else {
        parent.to_owned()
    };
    if !parent.is_absolute() || location.contains(char::is_control) {
        return Err(Problem::Location);
    }
    #[cfg(windows)]
    if !matches!(parent.components().next(), Some(std::path::Component::Prefix(prefix))
        if matches!(prefix.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)))
    {
        return Err(Problem::Location);
    }
    Ok(parent.join(name))
}

async fn prepare_directory(
    fs: &dyn Fs,
    path: &Path,
    previous: Stage,
) -> Result<NonZeroU64, Problem> {
    if !previous.can_submit() {
        return Err(Problem::Unverified);
    }
    let expected_inode = if let Stage::Failed(Problem::Open(inode)) = previous {
        Some(inode)
    } else {
        fs.create_dir_exclusive(path).await.map_err(|error| {
            match error.downcast_ref::<io::Error>().map(io::Error::kind) {
                Some(io::ErrorKind::AlreadyExists) => Problem::Exists,
                Some(io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Problem::Location,
                Some(io::ErrorKind::InvalidFilename) => Problem::Name,
                _ => Problem::Create,
            }
        })?;
        None
    };
    // A retry must never recreate a removed directory or follow a replacement link.
    fs.metadata(path)
        .await
        .map_err(|_| Problem::Unverified)?
        .filter(|metadata| metadata.is_dir && !metadata.is_symlink)
        .and_then(|metadata| NonZeroU64::new(metadata.inode))
        .filter(|inode| expected_inode.is_none_or(|expected| expected == *inode))
        .ok_or(Problem::Unverified)
}

struct NewProjectModal {
    workspace: WeakEntity<Workspace>,
    home: Option<PathBuf>,
    name: Entity<InputField>,
    location: Entity<InputField>,
    browse: FocusHandle,
    cancel: FocusHandle,
    create: FocusHandle,
    fields_scroll: ScrollHandle,
    selection: Option<Task<()>>,
    stage: Stage,
}

impl Focusable for NewProjectModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.name.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for NewProjectModal {}

impl ModalView for NewProjectModal {
    fn fade_out_background(&self) -> bool {
        true
    }

    fn on_before_dismiss(&mut self, _: &mut Window, _: &mut Context<Self>) -> DismissDecision {
        if self.stage.busy() {
            DismissDecision::Pending
        } else {
            self.selection = None;
            DismissDecision::Dismiss(true)
        }
    }
}

impl NewProjectModal {
    fn new(workspace: WeakEntity<Workspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let home = dirs::home_dir();
        let name = cx.new(|cx| {
            let field = InputField::new(window, cx, ui::t("Project name")).tab_index(0);
            field.set_text(ui::t("Untitled"), window, cx);
            field.editor().select_all(window, cx);
            field
        });
        let location = cx.new(|cx| {
            let field = InputField::new(window, cx, ui::t("Project location")).tab_index(1);
            if let Some(path) = home.as_deref().and_then(Path::to_str) {
                field.set_text(path, window, cx);
            }
            field
        });
        for (index, field) in [&name, &location].into_iter().enumerate() {
            let modal = cx.weak_entity();
            field
                .read(cx)
                .editor()
                .clone()
                .subscribe(
                    Box::new(move |event, _, cx| {
                        if event == ErasedEditorEvent::BufferEdited
                            && let Some(modal) = modal.upgrade()
                        {
                            modal.update(cx, |modal, cx| {
                                if !modal.stage.busy() {
                                    // Dropping the task invalidates even a late A → B → A selection.
                                    modal.selection = None;
                                    modal.stage = Stage::Editing;
                                    modal.fields_scroll.scroll_to_item(index);
                                    cx.notify();
                                }
                            });
                        }
                    }),
                    window,
                    cx,
                )
                .detach();
        }
        Self {
            workspace,
            home,
            name,
            location,
            browse: cx.focus_handle(),
            cancel: cx.focus_handle(),
            create: cx.focus_handle(),
            fields_scroll: ScrollHandle::new(),
            selection: None,
            stage: Stage::Editing,
        }
    }

    fn owner(&self, cx: &Context<Self>) -> Option<Entity<Workspace>> {
        let workspace = self.workspace.upgrade()?;
        let owner = workspace.read(cx);
        (active_local_workspace(owner, cx)
            && owner
                .active_modal::<Self>(cx)
                .is_some_and(|modal| modal.entity_id() == cx.entity_id()))
        .then_some(workspace)
    }

    fn destination(&self, cx: &App) -> Result<PathBuf, Problem> {
        project_path(
            &self.name.read(cx).text(cx),
            &self.location.read(cx).text(cx),
            self.home.as_deref(),
        )
    }

    fn set_stage(&mut self, stage: Stage, cx: &mut Context<Self>) {
        if matches!(stage, Stage::Failed(_)) {
            self.fields_scroll.scroll_to_item(2);
        }
        if self.stage.busy() != stage.busy() {
            for field in [&self.name, &self.location] {
                field
                    .read(cx)
                    .editor()
                    .clone()
                    .set_read_only(stage.busy(), cx);
            }
        }
        self.stage = stage;
        cx.notify();
    }

    fn fail(&mut self, problem: Problem, window: &mut Window, cx: &mut Context<Self>) {
        self.set_stage(Stage::Failed(problem), cx);
        let focus = match problem {
            Problem::Name | Problem::Exists => self.name.focus_handle(cx),
            Problem::Open(_) => self.create.clone(),
            _ => self.location.focus_handle(cx),
        };
        window.focus(&focus, cx);
    }

    fn choose_location(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.stage.busy() || self.selection.is_some() {
            return;
        }
        if self.owner(cx).is_none() {
            self.set_stage(Stage::Failed(Problem::Owner), cx);
            return;
        }
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });
        self.selection = Some(cx.spawn_in(window, async move |modal, cx| {
            let result = paths.await;
            if let Some(modal) = modal.upgrade() {
                modal
                    .update_in(cx, |modal, window, cx| {
                        modal.selection = None;
                        cx.notify();
                        if modal.stage.busy() {
                            return;
                        }
                        if modal.owner(cx).is_none() {
                            modal.set_stage(Stage::Failed(Problem::Owner), cx);
                            return;
                        }
                        let paths = match result {
                            Ok(Ok(Some(paths))) => paths,
                            Ok(Ok(None)) => return,
                            _ => return modal.fail(Problem::Select, window, cx),
                        };
                        let Some(path) = paths.first().and_then(|path| path.to_str()) else {
                            return modal.fail(Problem::Location, window, cx);
                        };
                        let editor = modal.location.read(cx).editor().clone();
                        editor.set_text(path, window, cx);
                        editor.move_selection_to_end(window, cx);
                        window.focus(&modal.location.focus_handle(cx), cx);
                    })
                    .log_err();
            }
        }));
        cx.notify();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.stage.can_submit() {
            return;
        }
        self.selection = None;
        if self.owner(cx).is_none() {
            self.set_stage(Stage::Failed(Problem::Owner), cx);
            return;
        }
        let path = match self.destination(cx) {
            Ok(path) => path,
            Err(problem) => return self.fail(problem, window, cx),
        };
        let previous = self.stage;
        let stage = if matches!(previous, Stage::Failed(Problem::Open(_))) {
            Stage::Opening
        } else {
            Stage::Creating
        };
        self.set_stage(stage, cx);
        cx.spawn_in(window, async move |modal, cx| {
            // The active workspace may change between dispatching Confirm and
            // the first poll. Never take the local filesystem from a stale owner.
            let Ok(Some(fs)) = modal.update(cx, |modal, cx| {
                let Some(workspace) = modal.owner(cx) else {
                    modal.set_stage(Stage::Failed(Problem::Owner), cx);
                    return None;
                };
                Some(workspace.read(cx).app_state().fs.clone())
            }) else {
                return;
            };
            let prepared = prepare_directory(fs.as_ref(), &path, previous).await;
            let Some(dialog) = modal.upgrade() else {
                return;
            };
            let Ok(Some((opening, inode))) = dialog.update_in(cx, |modal, window, cx| {
                let Some(workspace) = modal.owner(cx) else {
                    let problem = match prepared {
                        Ok(inode) => Problem::Open(inode),
                        Err(problem) => problem,
                    };
                    modal.set_stage(Stage::Failed(problem), cx);
                    return None;
                };
                let inode = match prepared {
                    Ok(inode) => inode,
                    Err(problem) => {
                        modal.fail(problem, window, cx);
                        return None;
                    }
                };
                modal.set_stage(Stage::Opening, cx);
                let mode = match WorkspaceSettings::get_global(cx).default_open_behavior {
                    DefaultOpenBehavior::ExistingWindow => OpenMode::Activate,
                    DefaultOpenBehavior::NewWindow => OpenMode::NewWindow,
                };
                let opening = workspace.update(cx, |workspace, cx| {
                    workspace.open_workspace_for_paths(mode, vec![path.clone()], window, cx)
                });
                Some((opening, inode))
            }) else {
                return;
            };
            drop(dialog);
            // The router can return a workspace even if resolving its root failed.
            // In the same-window case the original dialog may already be gone.
            let opened = match opening.await {
                Ok(workspace) => {
                    let canonical = fs.canonicalize(&path).await;
                    workspace.update(cx, |workspace, cx| {
                        if !active_local_workspace(workspace, cx) {
                            return false;
                        }
                        let project = workspace.project().read(cx);
                        let visible = canonical.is_ok_and(|root| {
                            project.visibility_for_path(&root, false, cx) == Some(true)
                        });
                        if !visible {
                            let message = Problem::Open(inode).message();
                            workspace.show_error(format!("{message}\n{}", path.display()), cx);
                        }
                        visible
                    })
                }
                Err(_) => false,
            };
            if let Some(modal) = modal.upgrade() {
                modal.update(cx, |modal, cx| {
                    if opened {
                        modal.stage = Stage::Editing;
                        cx.emit(DismissEvent);
                    } else {
                        modal.set_stage(Stage::Failed(Problem::Open(inode)), cx);
                    }
                });
            }
        })
        .detach();
    }

    fn move_focus(&self, reverse: bool, window: &mut Window, cx: &mut App) {
        if self.stage.busy() {
            return;
        }
        // The short-window layout scrolls the fields, leaving the footer fixed.
        let mut order = vec![
            (self.name.focus_handle(cx), 0),
            (self.location.focus_handle(cx), 1),
            (self.browse.clone(), 1),
            (self.cancel.clone(), 2),
        ];
        if self.stage.can_submit() {
            order.push((self.create.clone(), 2));
        }
        if reverse {
            order.reverse();
        }
        let next = order
            .iter()
            .position(|(handle, _)| handle.is_focused(window))
            .map_or(0, |index| (index + 1) % order.len());
        if let Some((handle, row)) = order.get(next) {
            self.fields_scroll.scroll_to_item(*row);
            window.focus(handle, cx);
        }
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.browse.is_focused(window) {
            self.choose_location(window, cx);
        } else if self.cancel.is_focused(window) {
            cx.emit(DismissEvent);
        } else {
            self.submit(window, cx);
        }
    }

    fn field(
        &self,
        id: &'static str,
        label: &'static str,
        field: &Entity<InputField>,
        compact: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let location = field == &self.location;
        let editor = field.read(cx).editor().clone();
        let input = div()
            .id(id)
            .role(Role::TextInput)
            .aria_label(label)
            .aria_value(editor.text(cx))
            .track_focus(&field.focus_handle(cx))
            .when(!self.stage.busy(), |input| {
                input.on_a11y_action(AccessibleAction::SetValue, move |data, window, cx| {
                    if let Some(ActionData::Value(value)) = data {
                        editor.set_text(value, window, cx);
                    }
                })
            })
            .min_w_0()
            .flex_1()
            .child(field.clone());
        let row = if compact {
            v_flex().gap_1()
        } else {
            h_flex().gap_3()
        };
        row.w_full()
            .flex_none()
            .child(
                div()
                    .flex_none()
                    .when(!compact, |this| this.w(rems(5.)))
                    .child(Label::new(label).size(LabelSize::Small)),
            )
            .child(
                h_flex()
                    .min_w_0()
                    .gap_2()
                    .when(!compact, |this| this.flex_1())
                    .child(input)
                    .when(location, |row| {
                        row.child(
                            IconButton::new("new-project-browse", IconName::FolderOpen)
                                .aria_label(ui::t("Browse"))
                                .tooltip(Tooltip::text(ui::t("Browse")))
                                .style(ButtonStyle::Outlined)
                                .size(ButtonSize::Large)
                                .track_focus(&self.browse)
                                .tab_index(2_isize)
                                .disabled(self.stage.busy() || self.selection.is_some())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.choose_location(window, cx)
                                })),
                        )
                    }),
            )
    }
}

impl Render for NewProjectModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let width = (window.rem_size() * 36.).min(viewport.width * 0.94);
        let compact = width < px(300.) + window.rem_size() * 7.;
        let busy = self.stage.busy();
        let primary = self.stage.button_label();
        let preview = self
            .destination(cx)
            .ok()
            .map(|path| path.display().to_string());
        let fields = v_flex()
            .id("new-project-fields")
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.fields_scroll)
            .p_4()
            .gap_3()
            .child(self.field("new-project-name", ui::t("Name"), &self.name, compact, cx))
            .child(self.field(
                "new-project-location",
                ui::t("Location"),
                &self.location,
                compact,
                cx,
            ))
            .child(
                v_flex()
                    .gap_1()
                    .flex_none()
                    .when(!compact, |this| this.ml(rems(5.75)))
                    .when_some(preview, |this, path| {
                        this.child(
                            h_flex()
                                .id("new-project-preview")
                                .role(Role::Status)
                                .aria_label(ui::t("Project folder"))
                                .aria_value(path.clone())
                                .tooltip(Tooltip::text(path.clone()))
                                .min_w_0()
                                .gap_1()
                                .child(
                                    Icon::new(IconName::Folder)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(
                                    Label::new(path)
                                        .truncate_start()
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                    })
                    .when_some(
                        match self.stage {
                            Stage::Failed(problem) => Some(problem.message()),
                            _ => None,
                        },
                        |this, message| {
                            this.child(
                                div()
                                    .id("new-project-error")
                                    .role(Role::Alert)
                                    .aria_label(message)
                                    .child(
                                        Label::new(message)
                                            .size(LabelSize::Small)
                                            .color(Color::Error),
                                    ),
                            )
                        },
                    ),
            );
        let controls = h_flex()
            .gap_2()
            .child(
                Button::new("new-project-cancel", ui::t("Cancel"))
                    .aria_label(ui::t("Cancel"))
                    .track_focus(&self.cancel)
                    .tab_index(3_isize)
                    .disabled(busy)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
            )
            .child(
                Button::new("new-project-create", primary)
                    .aria_label(primary)
                    .track_focus(&self.create)
                    .tab_index(4_isize)
                    .width(rems(6.))
                    .style(ButtonStyle::Tinted(TintColor::Accent))
                    .disabled(!self.stage.can_submit())
                    .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
            );
        v_flex()
            .id("new-project")
            .role(Role::Dialog)
            .aria_label(ui::t("New Project"))
            .key_context("NewProject")
            .tab_group()
            .w(width)
            .max_h((viewport.height - window.rem_size() * 6.).max(px(96.)))
            .elevation_3(cx)
            .overflow_hidden()
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|this, _: &menu::SelectNext, window, cx| {
                this.move_focus(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, window, cx| {
                this.move_focus(true, window, cx)
            }))
            .child(
                div()
                    .px_4()
                    .pt_3()
                    .flex_none()
                    .child(Headline::new(ui::t("New Project")).size(HeadlineSize::Small)),
            )
            .child(fields)
            .child(ModalFooter::new().end_slot(controls))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MultiWorkspace;
    use fs::FakeFs;
    use gpui::{BackgroundExecutor, TestAppContext};
    use project::Project;

    #[gpui::test]
    async fn new_project_refuses_shared_remote_and_inactive_owners(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);
        let local = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let remote = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        remote.update(cx, |project, _| project.mark_as_collab_for_testing());
        let (root, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(local.clone(), window, cx));
        let owner = root.read_with(cx, |root, _| root.workspace().clone());
        assert!(owner.read_with(cx, active_local_workspace));

        owner.update(cx, |workspace, cx| {
            register(workspace);
            cx.notify();
        });
        local
            .update(cx, |project, cx| project.shared(9, cx))
            .expect("fake local share");
        assert!(!owner.read_with(cx, active_local_workspace));
        cx.run_until_parked();
        let notifications = owner.read_with(cx, |owner, _| owner.notification_ids().len());
        cx.dispatch_action(NewProject);
        owner.read_with(cx, |owner, cx| {
            assert!(owner.active_modal::<NewProjectModal>(cx).is_none());
            assert!(owner.notification_ids().len() > notifications);
        });
        local
            .update(cx, |project, cx| project.unshare(cx))
            .expect("stop fake share");
        assert!(owner.read_with(cx, active_local_workspace));
        let other = root.update_in(cx, |root, window, cx| {
            root.test_add_workspace(remote, window, cx)
        });
        assert!(!owner.read_with(cx, active_local_workspace));
        assert!(!other.read_with(cx, active_local_workspace));
    }

    #[test]
    fn new_project_uses_a_single_native_component_and_an_absolute_parent() {
        let home = Path::new(util::path!("/home/developer"));
        for name in [
            "", "  ", ".", "..", "a/.", "./a", "a/", "../a", "one/two", "/tmp", "a\0b", "a\nb",
        ] {
            assert_eq!(project_path(name, "~", Some(home)), Err(Problem::Name));
        }
        for location in ["", "relative", "~/code", "ssh://host/root", "file:///tmp"] {
            assert_eq!(project_path("app", location, None), Err(Problem::Location));
        }
        assert_eq!(
            project_path("项目 α", "~/code", Some(home)),
            Ok(home.join("code").join("项目 α"))
        );
        assert_eq!(
            project_path("name", util::path!("/home/developer"), None),
            Ok(home.join("name"))
        );
        #[cfg(unix)]
        assert_eq!(
            project_path(r"CON:a\b", "/tmp", None),
            Ok(PathBuf::from(r"/tmp/CON:a\b"))
        );
        #[cfg(windows)]
        for location in [
            r"\\server\share",
            r"\\wsl$\Distro",
            r"\\.\C:",
            r"C:relative",
        ] {
            assert_eq!(project_path("app", location, None), Err(Problem::Location));
        }
    }

    #[test]
    fn new_project_rejects_windows_devices_and_invalid_names() {
        for name in [
            "CON", "lpt1.txt", "COM²", "AUX .txt", "NUL", "prn", "conout$", "C:app", "a?", "a.",
            "a ", r"a\b",
        ] {
            assert!(!valid_windows_name(name), "{name}");
        }
        for name in [
            "Console",
            "Company",
            "COM10",
            "my.project",
            ".idea",
            "项目 α",
        ] {
            assert!(valid_windows_name(name), "{name}");
        }
    }

    #[gpui::test]
    async fn new_project_creation_conflicts_and_recovery(executor: BackgroundExecutor) {
        let fs = FakeFs::new(executor);
        let parent = Path::new(util::path!("/projects"));
        let path = parent.join("demo");
        assert_eq!(
            prepare_directory(fs.as_ref(), &path, Stage::Editing).await,
            Err(Problem::Location)
        );
        assert!(!fs.path_exists(parent));
        fs.create_dir(parent).await.expect("fixture directory");
        for stage in [
            Stage::Creating,
            Stage::Opening,
            Stage::Failed(Problem::Unverified),
        ] {
            assert!(!stage.can_submit());
            assert_eq!(
                prepare_directory(fs.as_ref(), &path, stage).await,
                Err(Problem::Unverified)
            );
            assert!(!fs.path_exists(&path));
        }
        let inode = prepare_directory(fs.as_ref(), &path, Stage::Editing)
            .await
            .expect("new directory");
        assert_eq!(
            prepare_directory(fs.as_ref(), &path, Stage::Editing).await,
            Err(Problem::Exists)
        );
        let retry = Stage::Failed(Problem::Open(inode));
        assert_eq!(
            prepare_directory(fs.as_ref(), &path, retry).await,
            Ok(inode)
        );
        let renamed = parent.join("renamed");
        fs.rename(&path, &renamed, Default::default())
            .await
            .expect("move directory");
        assert_eq!(
            prepare_directory(fs.as_ref(), &path, retry).await,
            Err(Problem::Unverified)
        );
        assert!(!fs.path_exists(&path));
        fs.create_dir(&path).await.expect("replacement directory");
        assert_eq!(
            prepare_directory(fs.as_ref(), &path, Stage::Failed(Problem::Unverified)).await,
            Err(Problem::Unverified)
        );
        assert_eq!(
            prepare_directory(fs.as_ref(), &path, retry).await,
            Err(Problem::Unverified)
        );
        fs.rename(&path, &parent.join("replacement"), Default::default())
            .await
            .expect("move replacement");
        fs.create_symlink(&path, renamed.clone())
            .await
            .expect("replacement link");
        assert_eq!(
            prepare_directory(fs.as_ref(), &path, retry).await,
            Err(Problem::Unverified)
        );
        assert!(fs.is_dir(&renamed).await);
        let existing = parent.join("existing");
        fs.write(&existing, b"unchanged")
            .await
            .expect("fixture file");
        assert_eq!(
            prepare_directory(fs.as_ref(), &existing.join("child"), Stage::Editing).await,
            Err(Problem::Location)
        );
        assert_eq!(
            prepare_directory(fs.as_ref(), &existing, Stage::Editing).await,
            Err(Problem::Exists)
        );
        assert_eq!(
            fs.load(&existing).await.expect("existing file"),
            "unchanged"
        );
    }
}
