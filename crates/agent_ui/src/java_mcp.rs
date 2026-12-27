use agent_settings::AgentSettings;
use anyhow::{Result, ensure};
use futures::FutureExt as _;
use gpui::{
    App, AsyncWindowContext, ClipboardItem, Context, PromptButton, PromptLevel, Task, WeakEntity,
    actions,
};
use ide_ai::{
    ToolPermissionDecision,
    java_mcp::{Client, Grant, LIFE, Listener, PAIR_TIMEOUT},
};
use project::trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent};
use settings::{Settings as _, SettingsStore};
use std::{cell::RefCell, rc::Rc};
use util::ResultExt as _;
use workspace::{Toast, Workspace, notifications::NotificationId};

actions!(
    agent,
    [
        /// Pair a local MCP client with one Java worktree for ten minutes.
        ShareJavaContextViaMcp,
        /// Disconnect the local Java MCP client and revoke its read access.
        StopSharingJavaContext,
    ]
);

struct ShareNotice;
type Sharing = Rc<RefCell<Option<Task<()>>>>;

fn notify(workspace: &mut Workspace, message: &'static str, cx: &mut Context<Workspace>) {
    workspace.show_toast(
        Toast::new(NotificationId::unique::<ShareNotice>(), message).autohide(),
        cx,
    );
}

fn stop(active: &Sharing, workspace: &mut Workspace, cx: &mut Context<Workspace>) {
    if active.borrow_mut().take().is_some() {
        notify(workspace, ui::t("Java MCP sharing stopped"), cx);
    }
}

fn root(workspace: &Workspace, cx: &App) -> Option<String> {
    if let Some(root) = crate::java_context::active_root(workspace, cx) {
        return Some(root);
    }
    let project = workspace.project().read(cx);
    if let Some(path) = workspace
        .active_item(cx)
        .and_then(|item| item.project_path(cx))
    {
        return Some(
            project
                .worktree_for_id(path.worktree_id, cx)?
                .read(cx)
                .root_name_str()
                .to_owned(),
        );
    }
    let mut trees = project.visible_worktrees(cx);
    let only = trees.next()?;
    trees
        .next()
        .is_none()
        .then(|| only.read(cx).root_name_str().to_owned())
}

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, cx| {
        let active = Sharing::default();
        let project = workspace.project().clone();
        let store = project.read(cx).worktree_store().entity_id();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            cx.subscribe(&trust, {
                let active = active.clone();
                move |workspace, _, event: &TrustedWorktreesEvent, cx| {
                    if let TrustedWorktreesEvent::Restricted(owner, ..) = event
                        && owner.entity_id() == store
                    {
                        stop(&active, workspace, cx);
                    }
                }
            })
            .detach();
        }
        cx.subscribe(&project, {
            let active = active.clone();
            move |workspace, _, event, cx| {
                if matches!(
                    event,
                    project::Event::RemoteIdChanged(_)
                        | project::Event::WorktreeRemoved(_)
                        | project::Event::Closed
                ) {
                    stop(&active, workspace, cx);
                }
            }
        })
        .detach();
        cx.observe_global::<SettingsStore>({
            let active = active.clone();
            move |workspace, cx| stop(&active, workspace, cx)
        })
        .detach();
        workspace.register_action({
            let active = active.clone();
            move |workspace, _: &StopSharingJavaContext, _, cx| stop(&active, workspace, cx)
        });
        workspace.register_action(move |workspace, _: &ShareJavaContextViaMcp, window, cx| {
            begin(workspace, window, &active, cx);
        });
    })
    .detach();
}

fn begin(
    workspace: &mut Workspace,
    window: &mut gpui::Window,
    active: &Sharing,
    cx: &mut Context<Workspace>,
) {
    let grant = root(workspace, cx)
        .filter(|_| AgentSettings::get_global(cx).enabled(cx))
        .and_then(|root| Grant::new(workspace.project(), root, cx).ok());
    let Some(grant) = grant else {
        notify(
            workspace,
            ui::t("Select a trusted local Java worktree to share"),
            cx,
        );
        return;
    };
    let warning = ui::t(
        "Copy a one-time share ID to the clipboard. After you approve the connection, one local MCP client can read symbols, paths and project relationships for 10 minutes. The client may send results to its model provider.",
    );
    let prompt = window.prompt(
        PromptLevel::Warning,
        ui::t("Share Java context via MCP?"),
        Some(&format!("{}\n\n{warning}", grant.root)),
        &[
            PromptButton::cancel(ui::t("Cancel")),
            PromptButton::new(ui::t("Copy Share ID")),
        ],
        cx,
    );
    let state = Rc::downgrade(active);
    *active.borrow_mut() = Some(cx.spawn_in(window, async move |workspace, cx| {
        let status = if matches!(prompt.await, Ok(1)) {
            match serve(&workspace, grant, cx).await {
                Ok(()) => ui::t("Java MCP sharing stopped"),
                Err(_) => ui::t("Java MCP disconnected. Start a new share to reconnect."),
            }
        } else {
            ui::t("Java MCP sharing stopped")
        };
        workspace
            .update(cx, |workspace, cx| notify(workspace, status, cx))
            .log_err();
        if let Some(state) = state.upgrade() {
            state.borrow_mut().take();
        }
    }));
}

async fn approve(
    workspace: &WeakEntity<Workspace>,
    title: &str,
    details: String,
    cx: &mut AsyncWindowContext,
) -> Result<bool> {
    let answer = workspace.update_in(cx, |_, window, cx| {
        window.prompt(
            PromptLevel::Warning,
            title,
            Some(&details),
            &[
                PromptButton::cancel(ui::t("Deny")),
                PromptButton::new(ui::t("Allow")),
            ],
            cx,
        )
    })?;
    Ok(matches!(answer.await, Ok(1)))
}

async fn serve(
    workspace: &WeakEntity<Workspace>,
    grant: Grant,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let listener = Listener::bind()?;
    workspace.update(cx, |workspace, cx| {
        ensure!(grant.current(cx), "unavailable");
        cx.write_to_clipboard(ClipboardItem::new_string(listener.id.clone()));
        notify(
            workspace,
            ui::t("Java share ID copied. Connect within 90 seconds."),
            cx,
        );
        anyhow::Ok(())
    })??;
    let mut client = futures::select_biased! {
        _=cx.background_executor().timer(PAIR_TIMEOUT).fuse()=>return Ok(()),
        client=listener.accept().fuse()=>client?,
    };
    let warning = ui::t(
        "The client name is unverified. Allow only the connection you just started. Use Stop Sharing Java Context to disconnect.",
    );
    let connected = approve(
        workspace,
        ui::t("Allow this Java MCP connection?"),
        format!("{} · {}\n\n{warning}", grant.root, client.name),
        cx,
    )
    .await?;
    if !connected {
        return Ok(());
    }
    workspace.update(cx, |workspace, cx| {
        notify(
            workspace,
            ui::t("Java context shared with one MCP client for 10 minutes"),
            cx,
        )
    })?;
    futures::select_biased! {
        _=cx.background_executor().timer(LIFE).fuse()=>Ok(()),
        result=handle(workspace,&grant,&mut client,cx).fuse()=>result,
    }
}

async fn handle(
    workspace: &WeakEntity<Workspace>,
    grant: &Grant,
    client: &mut Client,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    loop {
        let query = client.receive().await?;
        let policy = workspace.update(cx, |_, cx| {
            ensure!(AgentSettings::get_global(cx).enabled(cx), "disabled");
            grant.policy(&query, cx)
        })??;
        let confirmed = match policy {
            ToolPermissionDecision::Deny(_) => {
                client.reply(Err("java_context_permission_denied")).await?;
                continue;
            }
            ToolPermissionDecision::Allow => false,
            ToolPermissionDecision::Confirm => {
                let allowed = approve(
                    workspace,
                    ui::t("Allow this Java context query?"),
                    format!(
                        "{} · {}\n{}",
                        client.name,
                        query.operation.key(),
                        query.path
                    ),
                    cx,
                )
                .await?;
                if !allowed {
                    client.reply(Err("java_context_permission_denied")).await?;
                    continue;
                }
                true
            }
        };
        match grant.lookup(query, confirmed, cx).await {
            Ok(page) => client.reply(Ok(&page)).await?,
            Err(error) => {
                let reason = match error.to_string().as_str() {
                    "java_context_stale" => "java_context_stale",
                    "java_context_access_denied" => "java_context_access_denied",
                    _ => "java_context_unavailable",
                };
                client.reply(Err(reason)).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use project::{
        Project,
        trusted_worktrees::{self, PathTrust},
    };
    use std::path::{Path, PathBuf};
    use workspace::MultiWorkspace;

    #[gpui::test]
    async fn java_mcp_share_requires_confirmation_and_releases_private_endpoint(
        cx: &mut TestAppContext,
    ) {
        crate::test_support::init_test(cx);
        let filesystem = fs::FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn fs::Fs>::set_global(filesystem.clone(), cx);
            trusted_worktrees::init(Default::default(), cx);
            init(cx);
        });
        let root = Path::new("/sample");
        filesystem
            .insert_tree(root, serde_json::json!({"A.java":""}))
            .await;
        let project = Project::test_with_worktree_trust(filesystem, [root], cx).await;
        let (tree, store, trust) = project.read_with(cx, |project, cx| {
            (
                project
                    .worktrees(cx)
                    .next()
                    .expect("fixture tree")
                    .read(cx)
                    .id(),
                project.worktree_store(),
                TrustedWorktrees::try_get_global(cx).expect("fixture trust"),
            )
        });
        let selected = PathTrust::Worktree(tree);
        trust.update(cx, |trust, cx| {
            trust.trust(&store, [selected.clone()].into_iter().collect(), cx)
        });
        let handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let mut cx = VisualTestContext::from_window(handle.into(), cx);
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("original".into())));
        cx.dispatch_action(ShareJavaContextViaMcp);
        cx.run_until_parked();
        assert!(
            cx.pending_prompt()
                .expect("confirmation")
                .1
                .contains("sample")
        );
        cx.simulate_prompt_answer(ui::t("Cancel"));
        cx.run_until_parked();
        let clipboard = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                cx.read_from_clipboard()
                    .and_then(|item| item.text())
                    .expect("test clipboard")
            })
        };
        assert_eq!(clipboard(&mut cx), "original");
        let start = |cx: &mut VisualTestContext| {
            cx.dispatch_action(ShareJavaContextViaMcp);
            cx.run_until_parked();
            cx.simulate_prompt_answer(ui::t("Copy Share ID"));
            cx.run_until_parked();
            let id = clipboard(cx);
            assert!(id.starts_with("luma-java-"));
            let path = PathBuf::from("/tmp").join(id);
            assert!(path.join("context").exists());
            path
        };
        let first = start(&mut cx);
        cx.dispatch_action(StopSharingJavaContext);
        cx.run_until_parked();
        assert!(!first.exists());
        let next = start(&mut cx);
        assert_ne!(next, first);
        cx.executor()
            .advance_clock(PAIR_TIMEOUT + std::time::Duration::from_secs(1));
        cx.run_until_parked();
        assert!(!next.exists());
        let last = start(&mut cx);
        trust.update(&mut cx, |trust, cx| {
            trust.restrict(store.downgrade(), [selected].into_iter().collect(), cx)
        });
        cx.run_until_parked();
        assert!(!last.exists());
        cx.dispatch_action(ShareJavaContextViaMcp);
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
    }
}
