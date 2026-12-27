use crate::branch_actions::OperationTarget;
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use futures::channel::oneshot;
use git::{
    Oid,
    repository::{
        GitAccess,
        rebase::{Action, Authorization, Failure, Outcome, Plan, Request, Session, Step},
    },
};
use gpui::{
    AsyncWindowContext, ClipboardItem, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    KeyDownEvent, PromptButton, PromptLevel, ScrollStrategy, UniformListScrollHandle, WeakEntity,
    uniform_list,
};
use project::git_store::{Repository, RepositoryState};
use std::{path::Path, sync::Arc};
use ui::{ContextMenuEntry, TintColor, Tooltip, WithScrollbar, prelude::*};
use util::markdown::MarkdownInlineCode;
use workspace::{ModalView, Workspace, notifications::DetachAndPromptErr};

#[derive(Clone)]
struct Target {
    owner: OperationTarget,
    workspace: WeakEntity<Workspace>,
    directory: Arc<Path>,
    git_dir: Arc<Path>,
    head: Oid,
}

enum Operation {
    Preview { branch: String, oldest: Oid },
    Start(Plan),
    Inspect,
    Resume { session: Session, abort: bool },
}

impl Operation {
    fn request(self, head: Oid, authorize: Authorization) -> Request {
        match self {
            Self::Preview { branch, oldest } => Request::Preview {
                branch,
                head,
                oldest,
            },
            Self::Start(plan) => Request::Start { plan, authorize },
            Self::Inspect => Request::Inspect { head },
            Self::Resume { session, abort } => Request::Resume {
                session,
                abort,
                authorize,
            },
        }
    }
}

pub(super) fn entries(
    workspace: &WeakEntity<Workspace>,
    repository: Option<&WeakEntity<Repository>>,
    selected: Oid,
    cx: &App,
) -> Vec<ContextMenuEntry> {
    let Some(repository) = repository.and_then(WeakEntity::upgrade) else {
        return Vec::new();
    };
    let Some(owner) = OperationTarget::capture(workspace, &repository, None, selected, cx) else {
        return Vec::new();
    };
    let repo = repository.read(cx);
    let Some(head) = repo
        .head_commit
        .as_ref()
        .and_then(|commit| commit.sha.parse().ok())
    else {
        return Vec::new();
    };
    let target = Target {
        owner,
        workspace: workspace.clone(),
        directory: repo.work_directory_abs_path.clone(),
        git_dir: repo.repository_dir_abs_path.clone(),
        head,
    };
    let disabled = target.validate(cx).is_err();
    if let Some(branch) = &repo.branch {
        let branch = branch.ref_name.to_string();
        vec![
            ContextMenuEntry::new(ui::t("Interactive Rebase from Here…"))
                .disabled(disabled)
                .handler(move |window, cx| {
                    let target = target.clone();
                    let branch = branch.clone();
                    window
                        .spawn(cx, async move |cx| {
                            let Outcome::Preview(plan) = target
                                .run(
                                    Operation::Preview {
                                        branch,
                                        oldest: selected,
                                    },
                                    cx,
                                )
                                .await?
                            else {
                                bail!(ui::t("Cannot verify local Git history."));
                            };
                            cx.update(|_, cx| target.validate(cx))??;
                            target
                                .workspace
                                .clone()
                                .update_in(cx, |workspace, window, cx| {
                                    workspace.toggle_modal(window, cx, |_, cx| {
                                        RebasePreview::new(target, plan, cx)
                                    });
                                })?;
                            Ok(())
                        })
                        .detach_and_prompt_err(
                            ui::t("Interactive Rebase"),
                            window,
                            cx,
                            |_, _, _| None,
                        );
                }),
        ]
    } else {
        [false, true]
            .into_iter()
            .map(|abort| {
                let target = target.clone();
                let label = if abort {
                    ui::t("Abort Interactive Rebase…")
                } else {
                    ui::t("Continue Interactive Rebase")
                };
                ContextMenuEntry::new(label)
                    .disabled(disabled)
                    .handler(move |window, cx| {
                        let target = target.clone();
                        window
                            .spawn(cx, async move |cx| target.recover(abort, cx).await)
                            .detach_and_prompt_err(
                                ui::t("Interactive Rebase"),
                                window,
                                cx,
                                |_, _, _| None,
                            );
                    })
            })
            .collect()
    }
}

fn failure(error: anyhow::Error) -> anyhow::Error {
    anyhow!(match error.downcast_ref::<Failure>() {
        Some(Failure::Changed) => ui::t("Current branch or HEAD changed. Reopen the menu."),
        Some(Failure::Protected) => ui::t("This branch is protected."),
        Some(Failure::InvalidRange) =>
            ui::t("Select up to 32 linear commits on the current branch, excluding the root."),
        Some(Failure::Published) =>
            ui::t("A remote-tracking branch already contains these commits."),
        Some(Failure::Upstream) => ui::t("The upstream is missing, changed or has diverged."),
        Some(Failure::Dirty) => ui::t("Commit or stash all changes before rebasing."),
        Some(Failure::Busy) => ui::t("Finish the current Git operation first."),
        Some(Failure::InvalidPlan) => ui::t("The rebase plan is invalid or out of date."),
        Some(Failure::Backup) => ui::t("Could not create the backup reference."),
        Some(Failure::Foreign) => ui::t("This rebase was started elsewhere or its state changed."),
        Some(Failure::Unresolved) =>
            ui::t("Stage all resolutions and remove unrelated changes first."),
        Some(Failure::Execution) =>
            ui::t("Git could not complete the rebase. Check repository status."),
        _ => ui::t("Cannot verify local Git history."),
    })
}

impl Target {
    fn validate(&self, cx: &App) -> Result<Entity<Repository>> {
        let repository = self.owner.validate(cx)?;
        let workspace = self
            .workspace
            .upgrade()
            .context(ui::t("Workspace closed"))?;
        let project = workspace.read(cx).project().read(cx);
        let repo = repository.read(cx);
        ensure!(
            !project.is_shared(),
            ui::t("Requires a writable local project")
        );
        ensure!(
            self.directory == repo.work_directory_abs_path
                && self.git_dir == repo.repository_dir_abs_path,
            ui::t("Active repository changed. Reopen the menu.")
        );
        ensure!(
            !project
                .dirty_buffers(cx)
                .any(|path| repo.project_path_to_repo_path(&path, cx).is_some()),
            ui::t("Save changes in this repository before rebasing.")
        );
        Ok(repository)
    }

    async fn run(&self, operation: Operation, cx: &mut AsyncWindowContext) -> Result<Outcome> {
        let target = self.clone();
        let job = cx.update(|_, cx| {
            let repository = target.validate(cx)?;
            Ok::<_, anyhow::Error>(repository.update(cx, |repo, _| {
                repo.send_job(
                    "interactive_rebase",
                    Some(ui::t("Interactive Rebase").into()),
                    move |state, cx| async move {
                        let RepositoryState::Local(local) = state else {
                            bail!(ui::t("Requires a local repository"));
                        };
                        ensure!(
                            local.backend.path() == target.git_dir.as_ref()
                                && matches!(local.backend.check_access().await, Ok(GitAccess::Yes)),
                            ui::t("Repository access denied")
                        );
                        cx.update(|cx| target.validate(cx))?;
                        let (authorize, permission) = oneshot::channel();
                        let request = operation.request(target.head, authorize);
                        let (outcome, validation) =
                            futures::join!(local.backend.interactive_rebase(request), async {
                                if let Ok(allow) = permission.await {
                                    cx.update(|cx| target.validate(cx))?;
                                    allow
                                        .send(())
                                        .map_err(|_| anyhow!(ui::t("Repository closed")))?;
                                }
                                anyhow::Ok(())
                            });
                        validation?;
                        outcome.map_err(failure)
                    },
                )
            }))
        })??;
        job.await?
    }

    async fn recover(&self, abort: bool, cx: &mut AsyncWindowContext) -> Result<()> {
        let Outcome::Paused(session) = self.run(Operation::Inspect, cx).await? else {
            bail!(ui::t(
                "This rebase was started elsewhere or its state changed."
            ));
        };
        let (question, detail, button) = if abort {
            (
                ui::t("Abort this interactive rebase?"),
                ui::t("Discard the resolutions and return to the original commit."),
                ui::t("Abort Rebase"),
            )
        } else {
            (
                ui::t("Continue this interactive rebase?"),
                ui::t("The staged resolutions will be committed."),
                ui::t("Continue Interactive Rebase"),
            )
        };
        let detail = format!(
            "{} · {}\n{}\n\n{}\n{}",
            MarkdownInlineCode(session.branch()),
            session.original().display_short(),
            detail,
            ui::t("Backup reference"),
            session.backup(),
        );
        let answer = cx.update(|window, cx| {
            window.prompt(
                PromptLevel::Warning,
                question,
                Some(&detail),
                &[
                    PromptButton::new(button),
                    PromptButton::cancel(ui::t("Cancel")),
                ],
                cx,
            )
        })?;
        if answer.await? == 0 {
            self.execute(Operation::Resume { session, abort }, cx)
                .await?;
        }
        Ok(())
    }

    async fn execute(&self, operation: Operation, cx: &mut AsyncWindowContext) -> Result<()> {
        let (title, level, message, backup) = match self.run(operation, cx).await? {
            Outcome::Completed { backup, aborted } => {
                let title = if aborted {
                    ui::t("Interactive rebase aborted")
                } else {
                    ui::t("Interactive rebase completed")
                };
                (title, PromptLevel::Info, "", backup)
            }
            Outcome::Paused(session) => (
                ui::t("Interactive rebase paused"),
                PromptLevel::Warning,
                ui::t(
                    "Resolve and stage the conflicts, then right-click a log entry to continue or abort.",
                ),
                session.backup(),
            ),
            Outcome::Preview(_) => bail!(ui::t("The rebase plan is invalid or out of date.")),
        };
        let detail = format!("{}\n\n{}\n{}", message, ui::t("Backup reference"), backup);
        let answer = cx.update(|window, cx| {
            window.prompt(
                level,
                title,
                Some(detail.trim()),
                &[
                    PromptButton::ok(ui::t("OK")),
                    PromptButton::new(ui::t("Copy Backup Reference")),
                ],
                cx,
            )
        })?;
        if answer.await? == 1 {
            cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string(backup)))?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Edit {
    Earlier,
    Later,
    Fixup,
    Drop,
}

impl Edit {
    fn apply(self, steps: &mut [Step], index: usize) -> Option<usize> {
        let old = steps.get(index)?.action;
        let destination = match self {
            Self::Earlier => index.checked_sub(1)?,
            Self::Later => index.checked_add(1)?,
            Self::Fixup | Self::Drop => index,
        };
        let step = steps.get_mut(destination)?;
        match self {
            Self::Earlier | Self::Later => steps.swap(index, destination),
            Self::Fixup if old != Action::Fixup => step.action = Action::Fixup,
            Self::Drop if old != Action::Drop => step.action = Action::Drop,
            _ => step.action = Action::Pick,
        }
        if steps
            .iter()
            .find(|step| step.action != Action::Drop)
            .is_some_and(|step| step.action == Action::Fixup)
        {
            steps.swap(index, destination);
            steps.get_mut(index)?.action = old;
            return None;
        }
        Some(destination)
    }
}

struct RebasePreview {
    target: Target,
    plan: Plan,
    original: Vec<Oid>,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    selected: usize,
}

impl RebasePreview {
    fn new(target: Target, plan: Plan, cx: &mut Context<Self>) -> Self {
        Self {
            target,
            original: plan.steps.iter().map(|step| step.oid).collect(),
            plan,
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            selected: 0,
        }
    }

    fn changed(&self) -> bool {
        self.plan
            .steps
            .iter()
            .zip(&self.original)
            .any(|(step, original)| step.oid != *original || step.action != Action::Pick)
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        self.selected = index.min(self.plan.steps.len().saturating_sub(1));
        self.scroll
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn edit(&mut self, edit: Edit, index: usize, cx: &mut Context<Self>) {
        if let Some(destination) = edit.apply(&mut self.plan.steps, index) {
            self.select(destination, cx);
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        if modifiers.alt {
            match key {
                "up" => self.edit(Edit::Earlier, self.selected, cx),
                "down" => self.edit(Edit::Later, self.selected, cx),
                _ => return,
            }
        } else if !modifiers.modified() {
            match key {
                "up" => self.select(self.selected.saturating_sub(1), cx),
                "down" => self.select(self.selected + 1, cx),
                "f" => self.edit(Edit::Fixup, self.selected, cx),
                "d" => self.edit(Edit::Drop, self.selected, cx),
                "enter" => self.confirm(window, cx),
                "escape" => cx.emit(DismissEvent),
                _ => return,
            }
        } else {
            return;
        }
        cx.stop_propagation();
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.changed() {
            return;
        }
        let target = self.target.clone();
        let plan = self.plan.clone();
        let count = |action| {
            plan.steps
                .iter()
                .filter(|step| step.action == action)
                .count()
        };
        let details = format!(
            "{} · {} → {}\n{} {}  ·  {} {}  ·  {} {}\n\n{}\n\n{}\n{}",
            MarkdownInlineCode(plan.branch()),
            plan.base().display_short(),
            target.head.display_short(),
            ui::t("Pick"),
            count(Action::Pick),
            ui::t("Fixup"),
            count(Action::Fixup),
            ui::t("Drop"),
            count(Action::Drop),
            ui::t(
                "Commit IDs may change. Dropped changes and fixup messages will be removed from this branch. Nothing will be pushed."
            ),
            ui::t("Backup reference"),
            plan.backup(),
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            ui::t("Rewrite local history?"),
            Some(&details),
            &[
                PromptButton::new(ui::t("Start Rebase")),
                PromptButton::cancel(ui::t("Cancel")),
            ],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await? != 0 {
                return Ok(());
            }
            this.update(cx, |_, cx| cx.emit(DismissEvent))?;
            target.execute(Operation::Start(plan), cx).await
        })
        .detach_and_prompt_err(ui::t("Interactive Rebase"), window, cx, |_, _, _| None);
    }

    fn row(&self, index: usize, cx: &Context<Self>) -> Option<gpui::AnyElement> {
        let step = self.plan.steps.get(index)?;
        let (status, color) = match step.action {
            Action::Pick => (ui::t("Pick"), Color::Muted),
            Action::Fixup => (ui::t("Fixup"), Color::Accent),
            Action::Drop => (ui::t("Drop"), Color::Error),
        };
        let move_button = |earlier| {
            let (id, icon, label, edit, disabled) = if earlier {
                (
                    "up",
                    IconName::ArrowUp,
                    ui::t("Move Earlier"),
                    Edit::Earlier,
                    index == 0,
                )
            } else {
                (
                    "down",
                    IconName::ArrowDown,
                    ui::t("Move Later"),
                    Edit::Later,
                    index + 1 == self.plan.steps.len(),
                )
            };
            div()
                .debug_selector(move || format!("git-rebase-{id}-{index}"))
                .child(
                    IconButton::new((id, index), icon)
                        .aria_label(label)
                        .tooltip(Tooltip::text(format!(
                            "{label}  Alt+{}",
                            if earlier { "↑" } else { "↓" }
                        )))
                        .icon_size(IconSize::Small)
                        .disabled(disabled)
                        .on_click(cx.listener(move |this, _, _, cx| this.edit(edit, index, cx))),
                )
        };
        let toggle = |fixup| {
            let (id, label, tooltip, action, edit, shortcut) = if fixup {
                (
                    "fixup",
                    ui::t("Fixup"),
                    ui::t("Fold into the previous commit"),
                    Action::Fixup,
                    Edit::Fixup,
                    "F",
                )
            } else {
                (
                    "drop",
                    ui::t("Drop"),
                    ui::t("Drop this commit"),
                    Action::Drop,
                    Edit::Drop,
                    "D",
                )
            };
            let selected = step.action == action;
            let tooltip = if selected {
                ui::t("Restore this commit")
            } else {
                tooltip
            };
            let disabled = fixup
                && !self
                    .plan
                    .steps
                    .iter()
                    .take(index)
                    .any(|step| step.action == Action::Pick);
            div()
                .debug_selector(move || format!("git-rebase-{id}-{index}"))
                .child(
                    Button::new((id, index), label)
                        .tooltip(Tooltip::text(format!("{tooltip}  {shortcut}")))
                        .label_size(LabelSize::Small)
                        .disabled(disabled)
                        .toggle_state(selected)
                        .selected_style(ButtonStyle::Tinted(if fixup {
                            TintColor::Accent
                        } else {
                            TintColor::Error
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| this.edit(edit, index, cx))),
                )
        };
        Some(
            h_flex()
                .id(("git-rebase-row", index))
                .debug_selector(move || format!("git-rebase-row-{index}"))
                .w_full()
                .h(px(34.))
                .gap_1()
                .px_1p5()
                .when(self.selected == index, |row| {
                    row.bg(cx.theme().colors().element_selected)
                })
                .on_click(cx.listener(move |this, _, _, cx| this.select(index, cx)))
                .child(move_button(true))
                .child(move_button(false))
                .child(
                    div()
                        .w(rems(3.3))
                        .child(Label::new(status).size(LabelSize::Small).color(color)),
                )
                .child(
                    Label::new(step.oid.display_short())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    div()
                        .id(("rebase-subject", index))
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .tooltip(Tooltip::text(step.subject.clone()))
                        .child(
                            Label::new(step.subject.clone())
                                .size(LabelSize::Small)
                                .when(step.action == Action::Drop, |label| {
                                    label.color(Color::Muted).strikethrough()
                                })
                                .truncate(),
                        ),
                )
                .child(toggle(true))
                .child(toggle(false))
                .into_any_element(),
        )
    }
}

impl EventEmitter<DismissEvent> for RebasePreview {}
impl ModalView for RebasePreview {
    fn fade_out_background(&self) -> bool {
        true
    }
}

impl Focusable for RebasePreview {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for RebasePreview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.plan.steps.len();
        let height = px(count as f32 * 34.).min(window.viewport_size().height * 0.42);
        let border = cx.theme().colors().border_variant;
        v_flex()
            .debug_selector(|| "git-rebase-preview".into())
            .key_context("InteractiveRebase")
            .track_focus(&self.focus)
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| this.confirm(window, cx)))
            .on_key_down(cx.listener(Self::key_down))
            .elevation_3(cx)
            .w(rems(46.))
            .max_w(window.viewport_size().width - px(20.))
            .overflow_hidden()
            .child(
                v_flex()
                    .px_3()
                    .py_2()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Icon::new(IconName::GitBranch).size(IconSize::Small))
                            .child(
                                Headline::new(ui::t("Interactive Rebase"))
                                    .size(HeadlineSize::XSmall),
                            )
                            .child(
                                Label::new(
                                    self.plan
                                        .branch()
                                        .trim_start_matches("refs/heads/")
                                        .to_owned(),
                                )
                                .color(Color::Accent)
                                .truncate(),
                            ),
                    )
                    .child(
                        Label::new(format!(
                            "{} · {} → {}",
                            ui::t("Local commits, oldest first"),
                            self.plan.base().display_short(),
                            self.target.head.display_short()
                        ))
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                    ),
            )
            .child(
                div()
                    .id("rebase-list")
                    .h(height + px(2.))
                    .w_full()
                    .border_y_1()
                    .border_color(border)
                    .child(
                        uniform_list(
                            "rebase-steps",
                            count,
                            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                                range.filter_map(|index| this.row(index, cx)).collect()
                            }),
                        )
                        .track_scroll(&self.scroll)
                        .size_full(),
                    )
                    .vertical_scrollbar_for(&self.scroll, window, cx),
            )
            .child(
                h_flex()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(ui::t(
                                "Publication check uses local remote-tracking refs only.",
                            ))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                        ),
                    )
                    .child(
                        div().debug_selector(|| "git-rebase-cancel".into()).child(
                            Button::new("rebase-cancel", ui::t("Cancel"))
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                        ),
                    )
                    .child(
                        div().debug_selector(|| "git-rebase-start".into()).child(
                            Button::new("rebase-start", ui::t("Start Rebase"))
                                .disabled(!self.changed())
                                .style(ButtonStyle::Tinted(TintColor::Accent))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.confirm(window, cx)),
                                ),
                        ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use project::trusted_worktrees::{DbTrustedPaths, PathTrust, TrustedWorktrees};
    use project::{FakeFs, Project};
    use settings::SettingsStore;

    fn fixture() -> Plan {
        Plan::for_test(
            Oid::from_bytes(&[1; 20]).expect("base"),
            Oid::from_bytes(&[2; 20]).expect("oldest"),
            Oid::from_bytes(&[3; 20]).expect("head"),
        )
    }

    #[test]
    fn rebase_reordering_and_drop_cannot_leave_a_leading_fixup() {
        let mut steps = fixture().steps;
        assert_eq!(Edit::Earlier.apply(&mut steps, 0), None);
        assert_eq!(Edit::Later.apply(&mut steps, 1), None);
        assert_eq!(Edit::Fixup.apply(&mut steps, 0), None);
        assert_eq!(Edit::Fixup.apply(&mut steps, 1), Some(1));
        assert_eq!(Edit::Earlier.apply(&mut steps, 1), None);
        assert_eq!(Edit::Drop.apply(&mut steps, 0), None);
        assert_eq!(steps.first().expect("first").action, Action::Pick);
        assert_eq!(steps.last().expect("last").action, Action::Fixup);
        assert_eq!(Edit::Fixup.apply(&mut steps, 1), Some(1));
        assert_eq!(Edit::Drop.apply(&mut steps, 0), Some(0));
        assert_eq!(Edit::Later.apply(&mut steps, 0), Some(1));
        assert_eq!(steps.last().expect("moved").action, Action::Drop);
    }

    #[gpui::test]
    async fn rebase_preview_keyboard_mouse_cancel_and_repository_guard(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            language_model::init(cx);
            crate::init(cx);
            project::trusted_worktrees::init(DbTrustedPaths::default(), cx);
        });
        let fs = FakeFs::new(cx.executor());
        let roots = [
            Path::new(util::path!("/alpha")),
            Path::new(util::path!("/beta")),
        ];
        let plan = fixture();
        let head = plan.steps.last().expect("head").oid;
        let selected = plan.steps.first().expect("oldest").oid;
        for root in roots {
            fs.insert_tree(root, serde_json::json!({".git": {}, "file": "sample"}))
                .await;
            fs.set_branch_name(&root.join(".git"), Some("topic"));
            fs.set_head_for_repo(&root.join(".git"), &[], head.to_string());
        }
        let project = Project::test_with_worktree_trust(fs, roots, cx).await;
        cx.run_until_parked();
        let store = project.read_with(cx, |project, _| project.worktree_store());
        let paths = store.read_with(cx, |store, cx| {
            store
                .worktrees()
                .map(|tree| PathTrust::Worktree(tree.read(cx).id()))
                .collect()
        });
        let trust = cx.update(|cx| TrustedWorktrees::try_get_global(cx).expect("worktree trust"));
        let (multi, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        let (repository, other) = project.read_with(cx, |project, cx| {
            let current = project.active_repository(cx).expect("repository");
            let other = project
                .repositories(cx)
                .values()
                .find(|repo| *repo != &current)
                .cloned()
                .expect("other");
            (current, other)
        });
        let target = cx.update(|_, cx| {
            let repo = repository.read(cx);
            let workspace = workspace.downgrade();
            assert_eq!(
                entries(&workspace, Some(&repository.downgrade()), selected, cx).len(),
                1
            );
            Target {
                owner: OperationTarget::capture(&workspace, &repository, None, selected, cx)
                    .expect("target"),
                workspace,
                directory: repo.work_directory_abs_path.clone(),
                git_dir: repo.repository_dir_abs_path.clone(),
                head,
            }
        });
        cx.update(|_, cx| assert!(target.validate(cx).is_err()));
        trust.update(cx, |trust, cx| trust.trust(&store, paths, cx));
        cx.run_until_parked();
        cx.update(|_, cx| {
            target.validate(cx).expect("trusted target");
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_modal(window, cx, |_, cx| {
                RebasePreview::new(target.clone(), plan, cx)
            });
        });
        cx.run_until_parked();
        let modal = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<RebasePreview>(cx)
                .expect("preview")
        });
        cx.simulate_keystrokes("down f");
        cx.run_until_parked();
        modal.read_with(cx, |view, _| {
            assert_eq!(view.selected, 1);
            assert_eq!(view.plan.steps.last().expect("last").action, Action::Fixup);
        });
        let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let bounds = cx.debug_bounds(selector).expect("visible control");
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        };
        click(cx, "git-rebase-fixup-1");
        click(cx, "git-rebase-up-1");
        click(cx, "git-rebase-drop-1");
        modal.read_with(cx, |view, _| {
            assert_eq!(view.plan.steps.first().expect("first").oid, head);
            assert_eq!(view.plan.steps.last().expect("last").action, Action::Drop);
        });
        click(cx, "git-rebase-start");
        cx.simulate_prompt_answer(ui::t("Cancel"));
        cx.run_until_parked();
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<RebasePreview>(cx).is_some()
        }));
        click(cx, "git-rebase-cancel");
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<RebasePreview>(cx).is_none()
        }));
        other.update(cx, |repo, cx| repo.set_as_active_repository(cx));
        cx.update(|_, cx| assert!(target.validate(cx).is_err()));
        repository.read_with(cx, |repo, _| {
            assert_eq!(
                repo.head_commit.as_ref().expect("unchanged head").sha,
                head.to_string()
            );
        });
    }
}
