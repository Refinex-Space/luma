use crate::{
    BranchNameAction, BranchNameModal,
    branch_diff::BranchDiff,
    git_panel::{GitPanel, RemoteOperationKind},
};
use anyhow::{Context as _, Result, ensure};
use git::{
    Oid,
    repository::{
        Branch, BranchOperation, BranchSyncAction, BranchSyncError, BranchSyncResult,
        BranchSyncTarget, GitAccess, GitRepository, REMOTE_CANCELLED_BY_USER, Remote,
    },
};
use gpui::{ClipboardItem, Entity, PromptLevel, WeakEntity};
use project::git_store::{Repository, RepositoryState};
use settings::Settings;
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
    pub(super) fn capture(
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

    fn validate_repository(&self, cx: &App) -> Result<Entity<Repository>> {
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
        Ok(repository)
    }

    pub(super) fn validate(&self, cx: &App) -> Result<Entity<Repository>> {
        let repository = self.validate_repository(cx)?;
        let repo = repository.read(cx);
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SyncAction {
    Fetch,
    Push,
    Pull,
    PullRebase,
    FastForward,
    SwitchAndUpdate,
}

impl SyncAction {
    fn label(self, branch: &Branch) -> &'static str {
        match self {
            Self::Fetch => ui::t("Fetch updates from remote"),
            Self::Push if branch.upstream.is_none() => ui::t("Push and Set Upstream"),
            Self::Push => ui::t("Push"),
            Self::Pull => ui::t("Pull"),
            Self::PullRebase => ui::t("Pull (Rebase)"),
            Self::FastForward => ui::t("Update Branch (Fast-Forward Only)"),
            Self::SwitchAndUpdate => ui::t("Switch and Update"),
        }
    }

    fn kind(self) -> RemoteOperationKind {
        match self {
            Self::Fetch => RemoteOperationKind::Fetch,
            Self::Push => RemoteOperationKind::Push,
            Self::Pull | Self::PullRebase | Self::FastForward | Self::SwitchAndUpdate => {
                RemoteOperationKind::Pull
            }
        }
    }
}

fn remote_reference(branch: &Branch) -> Option<&str> {
    let reference = if branch.is_remote() {
        &branch.ref_name
    } else {
        &branch.upstream.as_ref()?.ref_name
    };
    reference.strip_prefix("refs/remotes/")
}

fn resolve_remote(reference: &str, remotes: &[Remote]) -> Result<(Remote, String)> {
    let mut matches = remotes.iter().filter_map(|remote| {
        let name = reference
            .strip_prefix(remote.name.as_str())?
            .strip_prefix('/')?;
        Some((remote.clone(), name.to_owned()))
    });
    let (remote, name) = matches
        .next()
        .context(ui::t("No remote configured for repository"))?;
    ensure!(
        matches.next().is_none() && !remote.name.starts_with('-') && !name.is_empty(),
        ui::t("Invalid or ambiguous remote branch")
    );
    Ok((remote, name))
}

#[derive(Clone)]
struct BranchSync {
    target: OperationTarget,
    branch: Branch,
    action: SyncAction,
}

impl BranchSync {
    fn entry(self, title: String, enabled: bool) -> ContextMenuEntry {
        ContextMenuEntry::new(title)
            .disabled(!enabled)
            .handler(move |window, cx| {
                let sync = self.clone();
                let label = sync.action.label(&sync.branch);
                window
                    .spawn(cx, async move |cx| sync.run(cx).await)
                    .detach_and_prompt_err(
                        &if ui::is_chinese() {
                            format!("{label}失败")
                        } else {
                            format!("{label} Failed")
                        },
                        window,
                        cx,
                        |_, _, _| None,
                    );
            })
    }

    async fn run(self, cx: &mut gpui::AsyncWindowContext) -> Result<()> {
        let repository = cx.update(|_, cx| self.target.validate(cx))??;
        let Some((remote, remote_branch)) = self.choose_remote(&repository, cx).await? else {
            return Ok(());
        };
        let action = self.action;
        let label = action.label(&self.branch);
        if action != SyncAction::Fetch {
            let local = if self.branch.is_remote() {
                self.target.destination()
            } else {
                self.branch.name()
            };
            let upstream = format!("{}/{remote_branch}", remote.name);
            let direction = if action == SyncAction::Push {
                format!("{local} → {upstream}")
            } else {
                format!("{upstream} → {local}")
            };
            let answer = cx.update(|window, cx| {
                let repository_name = repository.read(cx).display_name();
                let detail = format!("{repository_name}\n{direction}");
                let detail = if cfg!(not(any(target_os = "linux", target_os = "freebsd")))
                    && workspace::WorkspaceSettings::get_global(cx).use_system_prompts
                {
                    detail
                } else {
                    MarkdownEscaped(&detail).to_string()
                };
                window.prompt(
                    PromptLevel::Warning,
                    label,
                    Some(&detail),
                    &[
                        gpui::PromptButton::new(label),
                        gpui::PromptButton::cancel(ui::t("Cancel")),
                    ],
                    cx,
                )
            })?;
            if answer.await? != 0 {
                return Ok(());
            }
        }
        let panel = self
            .target
            .workspace
            .read_with(cx, |workspace, cx| workspace.panel::<GitPanel>(cx))?
            .context(ui::t("No active repository"))?;
        let askpass = panel.update_in(cx, |panel, window, cx| {
            self.target.validate(cx)?;
            ensure!(
                panel.active_repository.as_ref() == Some(&repository),
                ui::t("Active repository changed. Reopen the menu.")
            );
            ensure!(
                panel.start_remote_operation(action.kind(), cx),
                ui::t("A remote operation is already in progress")
            );
            anyhow::Ok(panel.askpass_delegate(format!("{label} · {}", remote.name), window, cx))
        })??;
        let _clear_pending = cx.on_drop(&panel.downgrade(), |panel, cx| {
            panel.clear_remote_operation(cx)
        });
        let workspace = self.target.workspace.clone();
        let branch_name = self.branch.name().to_owned();
        let job = repository.update(cx, |repo, _| {
            repo.send_job("branch_sync", Some(label.into()), move |state, cx| {
                self.execute(state, remote, remote_branch, askpass, cx)
            })
        });
        let outcome = job.await??;
        workspace.update(cx, |workspace, cx| {
            let message = match outcome {
                BranchSyncResult::UpToDate => {
                    format!("{} · {branch_name}", ui::t("Branch is already up to date"))
                }
                BranchSyncResult::Ahead => format!(
                    "{} · {branch_name}",
                    ui::t("Local branch is ahead. No changes made.")
                ),
                _ if ui::is_chinese() => format!("{label}完成 · {branch_name}"),
                _ => format!("{label} complete · {branch_name}"),
            };
            workspace.show_toast(
                workspace::Toast::new(
                    workspace::notifications::NotificationId::unique::<BranchSync>(),
                    message,
                )
                .autohide(),
                cx,
            );
        })?;
        Ok(())
    }

    async fn choose_remote(
        &self,
        repository: &Entity<Repository>,
        cx: &mut gpui::AsyncWindowContext,
    ) -> Result<Option<(Remote, String)>> {
        let remotes = repository
            .update(cx, |repo, _| repo.get_remotes(None, false))
            .await?
            .map_err(sync_error)?;
        if let Some(reference) = remote_reference(&self.branch) {
            return resolve_remote(reference, &remotes).map(Some);
        }
        ensure!(
            self.action == SyncAction::Push
                && self.branch.upstream.is_none()
                && !self.branch.is_remote(),
            ui::t("Invalid or ambiguous remote branch")
        );
        ensure!(
            !remotes.is_empty(),
            ui::t("No remote configured for repository")
        );
        let names = remotes.iter().map(|remote| remote.name.clone()).collect();
        let Some(index) = cx
            .update(|window, cx| {
                crate::picker_prompt::prompt(
                    ui::t("Pick which remote to push to"),
                    names,
                    self.target.workspace.clone(),
                    window,
                    cx,
                )
            })?
            .await
        else {
            return Ok(None);
        };
        let remote = remotes
            .get(index)
            .context(ui::t("No remote configured for repository"))?;
        ensure!(
            !remote.name.starts_with('-'),
            ui::t("Invalid or ambiguous remote branch")
        );
        Ok(Some((remote.clone(), self.branch.name().to_owned())))
    }

    async fn execute(
        self,
        state: RepositoryState,
        remote: Remote,
        remote_branch: String,
        askpass: askpass::AskPassDelegate,
        cx: gpui::AsyncApp,
    ) -> Result<BranchSyncResult> {
        let RepositoryState::Local(local) = state else {
            anyhow::bail!(ui::t("Requires a local repository"));
        };
        let action = self.action;
        let backend = local.backend;
        let environment = local.environment;
        let target = BranchSyncTarget {
            branch: self.branch.clone(),
            remote,
            remote_branch,
            head_branch: self.target.branch.clone(),
            head: self.target.head,
        };
        self.validate_sync(backend.as_ref(), &target, &cx).await?;
        match action {
            SyncAction::Fetch | SyncAction::FastForward => {
                let outcome = backend
                    .sync_branch(
                        target.clone(),
                        BranchSyncAction::Fetch(askpass),
                        environment.clone(),
                        cx.clone(),
                    )
                    .await
                    .map_err(sync_error)?;
                if action == SyncAction::Fetch {
                    return Ok(outcome);
                }
                let BranchSyncResult::Fetched(fetched) = outcome else {
                    anyhow::bail!(ui::t("Could not read branches. Refresh and try again."));
                };
                async {
                    self.validate_sync(backend.as_ref(), &target, &cx).await?;
                    backend
                        .sync_branch(
                            target,
                            BranchSyncAction::FastForward(fetched),
                            environment,
                            cx,
                        )
                        .await
                        .map_err(sync_error)
                }
                .await
                .context(ui::t("Fetched upstream. Local branch was not updated."))
            }
            SyncAction::Push => backend
                .sync_branch(target, BranchSyncAction::Push(askpass), environment, cx)
                .await
                .map_err(sync_error),
            SyncAction::Pull | SyncAction::PullRebase | SyncAction::SwitchAndUpdate => {
                backend
                    .sync_branch(
                        target.clone(),
                        BranchSyncAction::Verify,
                        environment.clone(),
                        cx.clone(),
                    )
                    .await
                    .map_err(sync_error)?;
                cx.update(|cx| self.target.validate(cx))?;
                if action == SyncAction::SwitchAndUpdate {
                    backend
                        .apply_branch_operation(
                            BranchOperation::Switch,
                            self.target.source_ref.clone(),
                            self.target.source_tip,
                            self.target.branch.clone(),
                            self.target.head,
                        )
                        .await?;
                    let scan = backend.branches().await.map_err(sync_error)?;
                    ensure!(
                        scan.error.is_none()
                            && scan.branches.iter().any(|branch| branch.is_head
                                && branch.ref_name == self.branch.ref_name
                                && branch.most_recent_commit == self.branch.most_recent_commit
                                && branch.upstream == self.branch.upstream),
                        ui::t("Current branch or HEAD changed. Reopen the menu.")
                    );
                    cx.update(|cx| self.target.validate_repository(cx))?;
                }
                backend
                    .pull(
                        Some(format!("refs/heads/{}", target.remote_branch)),
                        target.remote.name.to_string(),
                        action == SyncAction::PullRebase,
                        askpass,
                        environment,
                        cx,
                    )
                    .await
                    .map_err(sync_error)?;
                Ok(BranchSyncResult::Complete)
            }
        }
    }

    async fn validate_sync(
        &self,
        backend: &dyn GitRepository,
        target: &BranchSyncTarget,
        cx: &gpui::AsyncApp,
    ) -> Result<()> {
        ensure!(
            matches!(
                backend.check_access().await.map_err(sync_error)?,
                GitAccess::Yes
            ),
            ui::t("Repository access denied")
        );
        let remotes = backend.get_all_remotes().await.map_err(sync_error)?;
        if let Some(reference) = remote_reference(&self.branch) {
            ensure!(
                resolve_remote(reference, &remotes)?
                    == (target.remote.clone(), target.remote_branch.clone()),
                ui::t("Invalid or ambiguous remote branch")
            );
        } else {
            ensure!(
                remotes.contains(&target.remote),
                ui::t("No remote configured for repository")
            );
        }
        let scan = backend.branches().await.map_err(sync_error)?;
        ensure!(
            scan.error.is_none(),
            ui::t("Could not read branches. Refresh and try again.")
        );
        self.validate_branches(&scan.branches)?;
        cx.update(|cx| self.target.validate(cx))?;
        Ok(())
    }

    fn validate_branches(&self, branches: &[Branch]) -> Result<()> {
        let current = branches.iter().find(|branch| branch.is_head);
        ensure!(
            current.map(|branch| &branch.ref_name) == self.target.branch.as_ref()
                && current.is_none_or(|branch| {
                    branch.most_recent_commit.as_ref().is_some_and(|commit| {
                        commit.sha.parse::<Oid>().ok() == Some(self.target.head)
                    })
                })
                && branches.iter().any(|branch| {
                    branch.ref_name == self.branch.ref_name
                        && branch.is_head == self.branch.is_head
                        && branch.most_recent_commit == self.branch.most_recent_commit
                        // Fetch can change ahead/behind counts without changing the upstream.
                        && branch.upstream.as_ref().map(|upstream| &upstream.ref_name)
                            == self.branch.upstream.as_ref().map(|upstream| &upstream.ref_name)
                }),
            ui::t("Current branch or HEAD changed. Reopen the menu.")
        );
        Ok(())
    }
}

fn sync_error(error: anyhow::Error) -> anyhow::Error {
    // The prompt helper logs its entire error chain. Remote errors can contain credentials.
    let message = match error.downcast_ref::<BranchSyncError>() {
        Some(BranchSyncError::InvalidTarget) => ui::t(
            "Cannot verify the branch and its remote mapping. Refresh and check the upstream configuration.",
        ),
        Some(BranchSyncError::InUse) => ui::t("Branch is checked out in a worktree."),
        Some(BranchSyncError::Diverged) => {
            ui::t("Branches have diverged. Switch to the branch to merge or rebase.")
        }
        None => {
            let reason = error.to_string();
            if reason == REMOTE_CANCELLED_BY_USER {
                ui::t("Remote connection was cancelled")
            } else if reason.contains("[rejected]")
                || reason.contains("non-fast-forward")
                || reason.contains("[remote rejected]")
            {
                ui::t("Push rejected: fetch and integrate remote changes before pushing again")
            } else if reason.contains("couldn't find remote ref") {
                ui::t("Remote branch not found. Check the upstream configuration.")
            } else if reason.contains("Authentication failed")
                || reason.contains("Permission denied")
            {
                ui::t("Authentication Failed")
            } else {
                ui::t("Git operation failed. Check the branch, remote and access permissions.")
            }
        }
    };
    anyhow::anyhow!(message)
}

fn sync_actions(branch: &Branch, has_head: bool) -> &'static [SyncAction] {
    use SyncAction::*;
    if branch.is_remote() {
        if has_head && !branch.ref_name.ends_with("/HEAD") {
            &[Fetch, Pull, PullRebase]
        } else {
            &[Fetch]
        }
    } else if branch.upstream.is_none() {
        &[Push]
    } else if remote_reference(branch).is_none() {
        &[]
    } else if branch.is_head {
        &[Fetch, Pull, PullRebase, Push]
    } else {
        &[Fetch, FastForward, Push, SwitchAndUpdate]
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
        let menu = menu.header(if branch.is_head {
            format!("{} · {}", branch.name(), ui::t("Current Branch"))
        } else {
            branch.name().to_owned()
        });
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
                &if ui::is_chinese() {
                    format!("从 {name} 新建分支…")
                } else {
                    format!("New Branch from {name}…")
                },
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
    if let Some(target) = &target {
        let actions = sync_actions(branch, target.branch.is_some());
        if !actions.is_empty() {
            menu = menu.separator();
        }
        for &action in actions {
            let label = action.label(branch);
            let title = match action {
                SyncAction::Fetch => label.to_owned(),
                SyncAction::Pull | SyncAction::PullRebase if branch.is_remote() => {
                    if ui::is_chinese() {
                        format!("{label}到 {}…", target.destination())
                    } else {
                        format!("{label} into {}…", target.destination())
                    }
                }
                _ => format!("{label}…"),
            };
            let sync = BranchSync {
                target: target.clone(),
                branch: branch.clone(),
                action,
            };
            menu = menu.item(sync.entry(title, writable));
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use git::repository::{CommitSummary, Upstream, UpstreamTracking, UpstreamTrackingStatus};

    fn branch(reference: &str, is_head: bool, upstream: Option<&str>) -> Branch {
        Branch {
            is_head,
            ref_name: reference.to_owned().into(),
            upstream: upstream.map(|name| Upstream {
                ref_name: name.to_owned().into(),
                tracking: UpstreamTracking::Tracked(UpstreamTrackingStatus {
                    ahead: 3,
                    behind: 1,
                }),
            }),
            most_recent_commit: Some(CommitSummary {
                sha: "a".repeat(40).into(),
                subject: "test".into(),
                commit_timestamp: 0,
                author_name: "test".into(),
                has_parent: true,
            }),
        }
    }

    #[test]
    fn sync_actions_are_scoped_to_the_clicked_branch() {
        use SyncAction::*;
        let remote = "refs/remotes/origin/topic/editor";
        let mut local = branch("refs/heads/local", true, Some(remote));
        assert_eq!(sync_actions(&local, true), &[Fetch, Pull, PullRebase, Push]);
        local.is_head = false;
        assert_eq!(
            sync_actions(&local, true),
            &[Fetch, FastForward, Push, SwitchAndUpdate]
        );
        assert_eq!(remote_reference(&local), Some("origin/topic/editor"));
        local.upstream = None;
        assert_eq!(sync_actions(&local, true), &[Push]);
        let remote = branch(remote, false, None);
        assert_eq!(sync_actions(&remote, true), &[Fetch, Pull, PullRebase]);
        assert_eq!(sync_actions(&remote, false), &[Fetch]);
        assert_eq!(
            sync_actions(&branch("refs/remotes/origin/HEAD", false, None), true),
            &[Fetch]
        );
    }

    #[test]
    fn remote_resolution_preserves_nested_names_and_rejects_ambiguity() -> Result<()> {
        let origin = Remote {
            name: "origin".into(),
        };
        let nested = Remote {
            name: "origin/topic".into(),
        };
        let reference = "origin/topic/editor";
        assert_eq!(
            resolve_remote(reference, std::slice::from_ref(&origin))?,
            (origin.clone(), "topic/editor".to_owned())
        );
        assert_eq!(
            resolve_remote(reference, std::slice::from_ref(&nested))?,
            (nested.clone(), "editor".to_owned())
        );
        assert!(resolve_remote(reference, &[origin, nested]).is_err());
        assert!(resolve_remote(reference, &[]).is_err());
        assert!(
            resolve_remote(
                "-option/main",
                &[Remote {
                    name: "-option".into()
                }]
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn sync_error_drops_remote_details_and_preserves_actionable_reasons() {
        let error = sync_error(anyhow::anyhow!("private-detail [rejected]"));
        assert!(!format!("{error:?}").contains("private-detail"));
        assert_eq!(
            error.to_string(),
            ui::t("Push rejected: fetch and integrate remote changes before pushing again")
        );
        assert_eq!(
            sync_error(anyhow::anyhow!(REMOTE_CANCELLED_BY_USER)).to_string(),
            ui::t("Remote connection was cancelled")
        );
    }

    #[test]
    fn sync_rechecks_head_and_selected_upstream_after_confirmation() -> Result<()> {
        let mut current = branch("refs/heads/main", true, None);
        let mut selected = branch("refs/heads/other", false, Some("refs/remotes/origin/base"));
        let head = "a".repeat(40).parse()?;
        let sync = BranchSync {
            target: OperationTarget {
                workspace: WeakEntity::new_invalid(),
                repository: WeakEntity::new_invalid(),
                source_ref: Some(selected.ref_name.clone()),
                source_tip: head,
                branch: Some(current.ref_name.clone()),
                head,
            },
            action: SyncAction::Push,
            branch: selected.clone(),
        };
        sync.validate_branches(&[current.clone(), selected.clone()])?;
        current.is_head = false;
        assert!(
            sync.validate_branches(&[current.clone(), selected.clone()])
                .is_err()
        );
        current.is_head = true;
        selected.upstream.as_mut().expect("upstream").tracking =
            UpstreamTracking::Tracked(UpstreamTrackingStatus {
                ahead: 0,
                behind: 4,
            });
        sync.validate_branches(&[current.clone(), selected.clone()])?;
        selected.upstream = None;
        assert!(
            sync.validate_branches(&[current.clone(), selected])
                .is_err()
        );
        assert!(sync.validate_branches(&[current]).is_err());
        Ok(())
    }
}
