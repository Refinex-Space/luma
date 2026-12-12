use crate::{BranchNameAction, BranchNameModal, branch_diff::BranchDiff};
use anyhow::{Context as _, Result, ensure};
use git::{
    Oid,
    repository::{Branch, BranchOperation, GitAccess},
};
use gpui::{ClipboardItem, Entity, PromptLevel, WeakEntity};
use project::git_store::{Repository, RepositoryState};
use ui::{ContextMenu, ContextMenuEntry, prelude::*};
use util::{ResultExt as _, markdown::MarkdownEscaped};
use workspace::{Workspace, notifications::DetachAndPromptErr};

#[derive(Clone)]
pub(super) struct OperationTarget {
    workspace: WeakEntity<Workspace>,
    repository: WeakEntity<Repository>,
    source_ref: Option<SharedString>,
    source_tip: Oid,
    branch: Option<SharedString>,
    head: Oid,
}

impl OperationTarget {
    fn capture(
        workspace: &WeakEntity<Workspace>,
        repository: &Entity<Repository>,
        source_ref: Option<SharedString>,
        source_tip: Oid,
        cx: &App,
    ) -> Option<Self> {
        let repo = repository.read(cx);
        let head = repo.head_commit.as_ref()?.sha.parse().ok()?;
        Some(Self {
            workspace: workspace.clone(),
            repository: repository.downgrade(),
            source_ref,
            source_tip,
            branch: repo.branch.as_ref().map(|branch| branch.ref_name.clone()),
            head,
        })
    }

    fn destination(&self) -> &str {
        self.branch
            .as_deref()
            .and_then(|name| name.strip_prefix("refs/heads/"))
            .unwrap_or(ui::t("detached HEAD"))
    }

    fn validate(&self, cx: &App) -> Result<Entity<Repository>> {
        let workspace = self
            .workspace
            .upgrade()
            .context(ui::t("Workspace closed"))?;
        let project = workspace.read(cx).project().read(cx);
        let repository = self
            .repository
            .upgrade()
            .context(ui::t("Repository closed"))?;
        ensure!(
            project.active_repository(cx).as_ref() == Some(&repository),
            ui::t("Active repository changed. Reopen the menu.")
        );
        ensure!(
            project.is_local() && !project.is_read_only(cx) && !project.is_via_collab(),
            ui::t("Requires a writable local project")
        );
        let repo = repository.read(cx);
        ensure!(repo.is_trusted(), ui::t("Requires a trusted repository"));
        ensure!(
            repo.branch.as_ref().map(|branch| &branch.ref_name) == self.branch.as_ref()
                && repo
                    .head_commit
                    .as_ref()
                    .and_then(|commit| commit.sha.parse::<Oid>().ok())
                    == Some(self.head),
            ui::t("Current branch or HEAD changed. Reopen the menu.")
        );
        Ok(repository)
    }

    fn command_entry(
        &self,
        title: impl Into<SharedString>,
        operation: BranchOperation,
        enabled: bool,
    ) -> ContextMenuEntry {
        let target = self.clone();
        ContextMenuEntry::new(title)
            .disabled(!enabled)
            .handler(move |window, cx| {
                target.execute(operation.clone(), window, cx);
            })
    }

    pub(super) fn execute(&self, operation: BranchOperation, window: &mut Window, cx: &mut App) {
        let target = self.clone();
        let Some(repository) = target.repository.upgrade() else {
            return;
        };
        let source = self.source_ref.as_deref().map(|name| {
            name.strip_prefix("refs/heads/")
                .or_else(|| name.strip_prefix("refs/remotes/"))
                .unwrap_or(name)
        });
        let destination = MarkdownEscaped(self.destination());
        let short_sha = self.source_tip.display_short();
        let (command, question) = match &operation {
            BranchOperation::Merge => (
                ui::t("Merge"),
                Some(if ui::is_chinese() {
                    format!(
                        "要将 {} 合并到 {destination} 吗？",
                        MarkdownEscaped(source.unwrap_or(&short_sha))
                    )
                } else {
                    format!(
                        "Merge {} into {destination}?",
                        MarkdownEscaped(source.unwrap_or(&short_sha))
                    )
                }),
            ),
            BranchOperation::CherryPick => (
                ui::t("Cherry-Pick"),
                Some(if ui::is_chinese() {
                    format!("要将提交 {short_sha} 拣选到 {destination} 吗？")
                } else {
                    format!("Cherry-pick {short_sha} into {destination}?")
                }),
            ),
            BranchOperation::Delete => (
                ui::t("Delete Branch"),
                Some(if ui::is_chinese() {
                    format!(
                        "要删除本地分支 {} 吗？",
                        MarkdownEscaped(source.unwrap_or_default())
                    )
                } else {
                    format!(
                        "Delete local branch {}?",
                        MarkdownEscaped(source.unwrap_or_default())
                    )
                }),
            ),
            BranchOperation::Switch => (ui::t("Switch Branch"), None),
            BranchOperation::Create { .. } => (ui::t("Create Branch"), None),
            BranchOperation::Rename { .. } => (ui::t("Rename Branch"), None),
        };
        let confirmation = question.map(|title| {
            let repo = repository.read(cx);
            let repo_name = repo.display_name();
            let detail = match (&operation, source) {
                (BranchOperation::CherryPick, Some(name)) => format!(
                    "{} · {}",
                    MarkdownEscaped(&repo_name),
                    MarkdownEscaped(name)
                ),
                (BranchOperation::CherryPick, None) => {
                    if ui::is_chinese() {
                        format!("仓库 {}", MarkdownEscaped(&repo_name))
                    } else {
                        format!("Repository {}", MarkdownEscaped(&repo_name))
                    }
                }
                _ => format!("{} · {}", MarkdownEscaped(&repo_name), short_sha),
            };
            window.prompt(
                PromptLevel::Warning,
                &title,
                Some(&detail),
                &[
                    gpui::PromptButton::new(command),
                    gpui::PromptButton::cancel(ui::t("Cancel")),
                ],
                cx,
            )
        });

        window
            .spawn(cx, async move |cx| {
                if let Some(answer) = confirmation
                    && answer.await? != 0
                {
                    return Ok(());
                }
                let job = cx.update(|_, cx| {
                    let repository = target.validate(cx)?;
                    repository.update(cx, |repo, _| {
                        Ok::<_, anyhow::Error>(repo.send_job(
                            "branch_operation",
                            Some(command.into()),
                            move |state, cx| async move {
                                let RepositoryState::Local(local) = state else {
                                    anyhow::bail!(ui::t("Requires a local repository"));
                                };
                                ensure!(
                                    matches!(local.backend.check_access().await?, GitAccess::Yes),
                                    ui::t("Repository access denied")
                                );
                                cx.update(|cx| target.validate(cx))?;
                                local
                                    .backend
                                    .apply_branch_operation(
                                        operation,
                                        target.source_ref,
                                        target.source_tip,
                                        target.branch,
                                        target.head,
                                    )
                                    .await
                            },
                        ))
                    })
                })??;
                job.await??;
                Ok(())
            })
            .detach_and_prompt_err(
                &if ui::is_chinese() {
                    format!("{command}失败")
                } else {
                    format!("{command} Failed")
                },
                window,
                cx,
                |_, _, _| None,
            );
    }
}

pub(super) fn cherry_pick_entry(
    workspace: &WeakEntity<Workspace>,
    repository: Option<&WeakEntity<Repository>>,
    sha: Oid,
    cx: &App,
) -> Option<ContextMenuEntry> {
    let repo = repository?.upgrade()?;
    let target = OperationTarget::capture(workspace, &repo, None, sha, cx)?;
    let enabled = target.validate(cx).is_ok() && target.branch.is_some() && target.head != sha;
    Some(target.command_entry(
        if ui::is_chinese() {
            format!("拣选到 {}…", target.destination())
        } else {
            format!("Cherry-Pick into {}…", target.destination())
        },
        BranchOperation::CherryPick,
        enabled,
    ))
}

pub(super) fn branch_menu(
    workspace: &WeakEntity<Workspace>,
    repository: &Entity<Repository>,
    reference: &SharedString,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<ContextMenu>> {
    let repo = repository.read(cx);
    let branch = repo
        .branch_list
        .iter()
        .find(|branch| branch.ref_name == *reference)?
        .clone();
    let upstream = branch
        .upstream
        .as_ref()
        .filter(|upstream| upstream.is_remote())
        .and_then(|upstream| {
            repo.branch_list
                .iter()
                .find(|entry| entry.ref_name == upstream.ref_name)
        })
        .cloned();
    let workspace = workspace.clone();
    let repository = repository.clone();
    Some(ContextMenu::build(window, cx, move |menu, _, cx| {
        let menu = menu.header(branch.name().to_owned());
        branch_entries(menu, &workspace, &repository, &branch, upstream, cx)
    }))
}

fn branch_entries(
    mut menu: ContextMenu,
    workspace: &WeakEntity<Workspace>,
    repository: &Entity<Repository>,
    branch: &Branch,
    upstream: Option<Branch>,
    cx: &App,
) -> ContextMenu {
    let reference = branch.ref_name.clone();
    let name = branch.name().to_owned();
    let current = branch.is_head;
    let target = branch
        .most_recent_commit
        .as_ref()
        .and_then(|commit| commit.sha.parse().ok())
        .and_then(|tip| {
            OperationTarget::capture(workspace, repository, Some(reference.clone()), tip, cx)
        });
    let writable = match target
        .as_ref()
        .context(ui::t("Missing commit metadata"))
        .and_then(|target| target.validate(cx))
    {
        Ok(_) => true,
        Err(reason) => {
            menu = menu.label(reason.to_string());
            false
        }
    };
    let name_entry = |label: &str, action: BranchNameAction| {
        let name = name.clone();
        let workspace = workspace.clone();
        ContextMenuEntry::new(label.to_owned())
            .disabled(!writable)
            .handler(move |window, cx| {
                workspace
                    .update(cx, |workspace, cx| {
                        workspace.toggle_modal(window, cx, |window, cx| {
                            BranchNameModal::new(name.clone(), action.clone(), window, cx)
                        });
                    })
                    .log_err();
            })
    };
    if let Some(target) = &target {
        if !current {
            let title = if branch.is_remote() {
                ui::t("Check Out Tracking Branch")
            } else {
                ui::t("Switch to Branch")
            };
            menu = menu.item(target.command_entry(title, BranchOperation::Switch, writable));
        }
        menu = menu
            .item(name_entry(
                ui::t("New Branch from Here…"),
                BranchNameAction::CreateFrom(target.clone()),
            ))
            .separator();
    }

    let comparison = if current {
        ui::t("View Working Tree Changes")
    } else {
        ui::t("Compare with Current Branch")
    };
    menu = menu.entry(comparison, None, {
        let workspace = workspace.clone();
        let repo = repository.downgrade();
        move |window, cx| {
            let Some(repo) = repo.upgrade() else { return };
            workspace
                .update(cx, |workspace, cx| {
                    if workspace.project().read(cx).active_repository(cx).as_ref() != Some(&repo) {
                        return;
                    }
                    if current {
                        crate::project_diff::ProjectDiff::deploy_at(workspace, None, window, cx);
                    } else {
                        BranchDiff::deploy_branch_diff_with_base_ref(
                            workspace,
                            workspace.project().clone(),
                            repo,
                            reference.clone(),
                            None,
                            None,
                            window,
                            cx,
                        );
                    }
                })
                .log_err();
        }
    });
    if let Some(target) = &target
        && !current
        && target.branch.is_some()
    {
        let can_apply = writable && target.head != target.source_tip;
        menu = menu
            .item(target.command_entry(
                if ui::is_chinese() {
                    format!("合并到 {}…", target.destination())
                } else {
                    format!("Merge into {}…", target.destination())
                },
                BranchOperation::Merge,
                can_apply,
            ))
            .item(target.command_entry(
                if ui::is_chinese() {
                    format!("拣选最新提交 {}…", target.source_tip.display_short())
                } else {
                    format!("Cherry-Pick Tip {}…", target.source_tip.display_short())
                },
                BranchOperation::CherryPick,
                can_apply,
            ));
    }
    if let Some(upstream) = upstream {
        let workspace = workspace.clone();
        let repository = repository.clone();
        menu = menu.submenu(
            if ui::is_chinese() {
                format!("跟踪的分支 · {}", upstream.name())
            } else {
                format!("Tracked Branch · {}", upstream.name())
            },
            move |menu, _, cx| branch_entries(menu, &workspace, &repository, &upstream, None, cx),
        );
    }
    menu = menu.separator().entry(ui::t("Copy Branch Name"), None, {
        let name = name.clone();
        move |_, cx| cx.write_to_clipboard(ClipboardItem::new_string(name.clone()))
    });
    if let Some(target) = target
        && !branch.is_remote()
    {
        menu = menu.item(name_entry(
            ui::t("Rename Branch…"),
            BranchNameAction::RenameSelected(target.clone()),
        ));
        if !current {
            menu = menu.item(target.command_entry(
                ui::t("Delete Branch…"),
                BranchOperation::Delete,
                writable,
            ));
        }
    }
    menu
}
