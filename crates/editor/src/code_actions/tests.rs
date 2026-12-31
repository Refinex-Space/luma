use super::*;
use crate::{
    editor_tests::init_test,
    test::{editor_lsp_test_context::EditorLspTestContext, editor_test_context::EditorTestContext},
};
use futures::channel::oneshot;
use gpui::TestAppContext;
use project::LspAction;
use std::collections::VecDeque;

struct ControlledActions {
    server: LanguageServerId,
    pending: RefCell<VecDeque<oneshot::Sender<&'static str>>>,
    applied: RefCell<Vec<String>>,
}

impl CodeActionProvider for ControlledActions {
    fn id(&self) -> Arc<str> {
        "controlled".into()
    }

    fn code_actions(
        &self,
        _: &Entity<Buffer>,
        range: Range<text::Anchor>,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<CodeAction>>> {
        let (send, receive) = oneshot::channel();
        self.pending.borrow_mut().push_back(send);
        let server_id = self.server;
        cx.spawn(async move |_| {
            Ok(vec![CodeAction {
                server_id,
                range,
                lsp_action: project::LspAction::Action(Box::new(lsp::CodeAction {
                    title: receive.await?.to_owned(),
                    kind: Some(lsp::CodeActionKind::QUICKFIX),
                    ..Default::default()
                })),
                resolved: true,
            }])
        })
    }

    fn apply_code_action(
        &self,
        _: Entity<Buffer>,
        action: CodeAction,
        _: bool,
        _: &mut Window,
        _: &mut App,
    ) -> Task<Result<ProjectTransaction>> {
        self.applied
            .borrow_mut()
            .push(action.lsp_action.title().to_owned());
        Task::ready(Ok(Default::default()))
    }
}

async fn controlled_editor(
    cx: &mut TestAppContext,
) -> (EditorLspTestContext, Rc<ControlledActions>) {
    init_test(cx, |_| {});
    let mut cx = EditorLspTestContext::new_rust(Default::default(), cx).await;
    let provider = Rc::new(ControlledActions {
        server: cx.lsp.server.server_id(),
        pending: Default::default(),
        applied: Default::default(),
    });
    cx.update_editor(|editor, _, _| {
        editor.code_action_providers = vec![provider.clone()];
    });
    cx.set_state("leˇft + right");
    (cx, provider)
}

fn take_request(
    cx: &mut EditorTestContext,
    provider: &ControlledActions,
) -> oneshot::Sender<&'static str> {
    cx.run_until_parked();
    cx.executor().advance_clock(CODE_ACTIONS_DEBOUNCE_TIMEOUT);
    cx.run_until_parked();
    provider
        .pending
        .borrow_mut()
        .pop_front()
        .expect("action request")
}

fn menu_action(cx: &mut EditorTestContext) -> Option<String> {
    cx.editor(|editor, _, _| {
        let menu = editor.context_menu.borrow();
        let CodeContextMenu::CodeActions(menu) = menu.as_ref()? else {
            return None;
        };
        menu.actions.get(0).map(|action| action.menu_label())
    })
}

fn show_actions(cx: &mut EditorTestContext, provider: &ControlledActions) {
    take_request(cx, provider)
        .send("left")
        .expect("pending action request");
    cx.run_until_parked();
    cx.dispatch_action(ToggleCodeActions::default());
    cx.run_until_parked();
    assert_eq!(menu_action(cx).as_deref(), Some("left"));
}

#[gpui::test]
async fn refactor_this_never_confirms_a_quick_fix_or_task(cx: &mut TestAppContext) {
    let (mut cx, provider) = controlled_editor(cx).await;
    take_request(&mut cx, &provider)
        .send("Quick fix")
        .expect("provide quick fix");
    cx.run_until_parked();
    insert_runnable(&mut cx);
    cx.update_editor(|editor, _, cx| {
        let CodeActionsForSelection::Ready(ready) = &mut editor.code_actions_for_selection else {
            panic!("code actions")
        };
        let fix = ready.actions.first().expect("quick fix").clone();
        let action = |kind: &'static str, title: &str, disabled: bool| {
            let mut entry = fix.clone();
            let LspAction::Action(action) = &mut entry.action.lsp_action else {
                panic!("action")
            };
            action.kind = Some(lsp::CodeActionKind::new(kind));
            action.title = title.to_owned();
            if disabled {
                action.disabled = Some(
                    serde_json::from_value(serde_json::json!({"reason":"not applicable"}))
                        .expect("disabled"),
                );
            }
            entry
        };
        ready.actions = Rc::from(vec![
            fix.clone(),
            action("refactoring", "Not a refactoring", false),
            action("refactor.rewrite", "Disabled", true),
            action("refactor.extract.function", "Extract function", false),
            action("refactor.inline", "Inline", false),
        ]);
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            settings::DEFAULT_KEYMAP_PATH,
            cx,
        )
        .expect("default bindings");
        cx.bind_keys(bindings);
    });
    let key = if cfg!(target_os = "macos") {
        "ctrl-t"
    } else {
        "ctrl-alt-shift-t"
    };
    cx.simulate_keystrokes(key);
    cx.run_until_parked();
    assert_eq!(menu_action(&mut cx).as_deref(), Some("Extract function"));
    cx.editor(|editor, _, _| {
        let state = editor.context_menu.borrow();
        let Some(CodeContextMenu::CodeActions(menu)) = state.as_ref() else {
            panic!("refactorings")
        };
        assert!(menu.actions.tasks().is_none());
        assert_eq!(menu.actions.get(1).expect("inline").menu_label(), "Inline");
        assert!(menu.actions.get(2).is_none());
    });
    assert!(provider.applied.borrow().is_empty());
    cx.dispatch_action(ConfirmCodeAction { item_ix: Some(1) });
    cx.run_until_parked();
    assert_eq!(provider.applied.borrow().as_slice(), ["Inline"]);
    cx.assert_editor_state("leˇft + right");
}

#[gpui::test]
async fn code_action_late_same_line_result_neither_overwrites_nor_opens(cx: &mut TestAppContext) {
    let (mut cx, provider) = controlled_editor(cx).await;
    let first = take_request(&mut cx, &provider);
    // A second consumer keeps the first query alive even when the menu is cancelled.
    let held_request = cx
        .editor(|editor, _, _| match &editor.code_actions_for_selection {
            CodeActionsForSelection::Fetching { task, .. } => Some(task.clone()),
            _ => None,
        })
        .expect("first request is in flight");
    cx.dispatch_action(ToggleCodeActions::default());
    cx.run_until_parked();
    cx.set_selections_state("left + riˇght");
    let second = take_request(&mut cx, &provider);
    second.send("right").expect("second query");
    cx.run_until_parked();
    first.send("left").expect("the first query is retained");
    cx.run_until_parked();
    assert!(held_request.await.is_none());
    assert_eq!(menu_action(&mut cx), None);
    cx.dispatch_action(ToggleCodeActions::default());
    cx.run_until_parked();
    assert_eq!(menu_action(&mut cx).as_deref(), Some("right"));
    cx.dispatch_action(ConfirmCodeAction { item_ix: Some(0) });
    cx.run_until_parked();
    assert_eq!(provider.applied.borrow().as_slice(), ["right"]);
}

#[gpui::test]
async fn code_action_confirm_rejects_an_obsolete_server(cx: &mut TestAppContext) {
    let (mut cx, provider) = controlled_editor(cx).await;
    show_actions(&mut cx, &provider);
    cx.update_editor(|editor, _, cx| {
        editor
            .project()
            .expect("local project")
            .update(cx, |_, cx| {
                cx.emit(project::Event::LanguageServerRemoved(provider.server));
            });
    });
    cx.run_until_parked();
    cx.dispatch_action(ConfirmCodeAction { item_ix: Some(0) });
    cx.run_until_parked();
    assert!(provider.applied.borrow().is_empty());
    assert_eq!(menu_action(&mut cx), None);
}

#[gpui::test]
async fn code_action_confirm_rejects_a_reloaded_project(cx: &mut TestAppContext) {
    let (mut cx, provider) = controlled_editor(cx).await;
    show_actions(&mut cx, &provider);
    cx.update_editor(|editor, _, cx| {
        let tree = editor
            .buffer()
            .read(cx)
            .as_singleton()
            .expect("source file")
            .read(cx)
            .file()
            .expect("source path")
            .worktree_id(cx);
        editor
            .project()
            .expect("local project")
            .update(cx, |project, cx| {
                project.remove_worktree(tree, cx);
                assert!(project.worktree_for_id(tree, cx).is_none());
            });
    });
    cx.run_until_parked();
    cx.dispatch_action(ConfirmCodeAction { item_ix: Some(0) });
    cx.run_until_parked();
    assert!(provider.applied.borrow().is_empty());
    assert_eq!(menu_action(&mut cx), None);
}

async fn trusted_editor(cx: &mut TestAppContext) -> (EditorTestContext, Rc<ControlledActions>) {
    init_test(cx, |_| {});
    let root = EditorLspTestContext::root_path();
    let other = root.with_file_name("other");
    let state = cx.update(workspace::AppState::test);
    cx.update(|cx| {
        workspace::init(state.clone(), cx);
        project::trusted_worktrees::init(
            [(
                None,
                [root.to_path_buf(), other.clone()].into_iter().collect(),
            )]
            .into_iter()
            .collect(),
            cx,
        );
    });
    state
        .fs
        .as_fake()
        .insert_tree(root, serde_json::json!({"source.txt":"left + right"}))
        .await;
    state
        .fs
        .as_fake()
        .insert_tree(&other, serde_json::json!({"second.txt": "second"}))
        .await;
    let project =
        Project::test_with_worktree_trust(state.fs.clone(), [root, other.as_path()], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(root.join("source.txt"), cx)
        })
        .await
        .expect("local test buffer");
    let (multi, cx) = cx.add_window_view(|window, cx| {
        workspace::MultiWorkspace::test_new(project.clone(), window, cx)
    });
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    let provider = Rc::new(ControlledActions {
        server: LanguageServerId(42),
        pending: Default::default(),
        applied: Default::default(),
    });
    let editor = workspace.update_in(cx, |workspace, window, cx| {
        let editor = cx.new(|cx| {
            let mut editor = Editor::for_buffer(buffer, Some(project), window, cx);
            editor.code_action_providers = vec![provider.clone()];
            editor
        });
        workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        editor
    });
    let mut cx = EditorTestContext::for_editor_in(editor, cx).await;
    cx.set_selections_state("leˇft + right");
    (cx, provider)
}

#[gpui::test]
async fn code_action_confirm_cannot_reuse_a_revoked_request(cx: &mut TestAppContext) {
    let (mut cx, provider) = trusted_editor(cx).await;
    show_actions(&mut cx, &provider);
    cx.update_editor(|editor, _, cx| {
        let tree = editor.code_action_worktree(cx).expect("local file");
        let store = editor.project().expect("project").read(cx).worktree_store();
        let trust = TrustedWorktrees::try_get_global(cx).expect("test trust store");
        let paths = || [PathTrust::Worktree(tree)].into_iter().collect();
        trust.update(cx, |trust, cx| {
            trust.restrict(store.downgrade(), paths(), cx);
            assert!(trust.worktree_trust_version(&store, tree, cx).is_none());
            trust.trust(&store, paths(), cx);
            assert!(trust.worktree_trust_version(&store, tree, cx).is_some());
        });
    });
    cx.run_until_parked();
    cx.dispatch_action(ConfirmCodeAction { item_ix: Some(0) });
    cx.run_until_parked();
    assert!(provider.applied.borrow().is_empty());
    assert_eq!(menu_action(&mut cx), None);
}

#[gpui::test]
async fn code_action_rejects_same_turn_edits_before_buffer_notifications(cx: &mut TestAppContext) {
    let (mut cx, provider) = controlled_editor(cx).await;
    show_actions(&mut cx, &provider);
    cx.update_editor(|editor, window, cx| {
        let source = editor.buffer().read(cx).as_singleton().expect("source");
        source.update(cx, |source, cx| source.set_text("changed", cx));
        assert!(
            editor
                .confirm_code_action(&ConfirmCodeAction { item_ix: Some(0) }, window, cx)
                .is_none()
        );
    });
    assert!(provider.applied.borrow().is_empty());
    assert_eq!(menu_action(&mut cx), None);
}

#[gpui::test]
async fn code_action_never_reappears_after_switching_away_and_back(cx: &mut TestAppContext) {
    let (mut cx, provider) = controlled_editor(cx).await;
    let first = take_request(&mut cx, &provider);
    cx.dispatch_action(ToggleCodeActions::default());
    cx.run_until_parked();
    let initial = cx.cx.editor.clone();
    cx.update_workspace(|workspace, window, cx| {
        let buffer = cx.new(|cx| Buffer::local("other", cx));
        let other = cx.new(|cx| Editor::for_buffer(buffer, None, window, cx));
        workspace.add_item_to_active_pane(Box::new(other), None, true, window, cx);
    });
    cx.run_until_parked();
    cx.update_workspace(|workspace, window, cx| {
        workspace.activate_item(&initial, true, true, window, cx);
    });
    cx.run_until_parked();
    if first.send("left").is_ok() {
        cx.run_until_parked();
    }
    assert!(provider.applied.borrow().is_empty());
    assert_eq!(menu_action(&mut cx), None);
}

#[gpui::test]
async fn code_action_restart_requires_a_fresh_service_and_menu(cx: &mut TestAppContext) {
    use futures::StreamExt as _;

    let (mut cx, provider) = controlled_editor(cx).await;
    show_actions(&mut cx, &provider);
    let mut replacements = cx.update_editor(|editor, _, cx| {
        let source = editor.buffer().read(cx).as_singleton().expect("source");
        editor
            .project()
            .expect("local project")
            .update(cx, |project, cx| {
                let server = project
                    .lsp_store()
                    .read(cx)
                    .language_server_for_id(provider.server)
                    .expect("registered server");
                let replacements = project.languages().register_fake_lsp_server(
                    server.name(),
                    server.capabilities(),
                    None,
                );
                project.restart_language_servers_for_buffers(vec![source], Default::default(), cx);
                replacements
            })
    });
    cx.run_until_parked();
    cx.lsp = replacements
        .next()
        .now_or_never()
        .flatten()
        .expect("replacement server");
    let server = cx.lsp.server.server_id();
    assert_ne!(provider.server, server);
    cx.run_until_parked();
    cx.dispatch_action(ConfirmCodeAction { item_ix: Some(0) });
    cx.run_until_parked();
    assert!(provider.applied.borrow().is_empty());
    assert_eq!(menu_action(&mut cx), None);
    let current = Rc::new(ControlledActions {
        server,
        pending: Default::default(),
        applied: Default::default(),
    });
    cx.update_editor(|editor, window, cx| {
        editor.code_action_providers = vec![current.clone()];
        editor.refresh_code_actions_for_selection(window, cx);
    });
    show_actions(&mut cx, &current);
    cx.dispatch_action(ConfirmCodeAction { item_ix: Some(0) });
    cx.run_until_parked();
    assert_eq!(current.applied.borrow().as_slice(), ["left"]);
    assert!(provider.applied.borrow().is_empty());
}

#[gpui::test]
async fn code_action_pending_menu_cannot_open_in_a_visible_inactive_split(cx: &mut TestAppContext) {
    let (mut cx, provider) = controlled_editor(cx).await;
    let first = take_request(&mut cx, &provider);
    cx.dispatch_action(ToggleCodeActions::default());
    cx.run_until_parked();
    let second = cx.update_workspace(|workspace, window, cx| {
        workspace.split_pane(
            workspace.active_pane().clone(),
            SplitDirection::Right,
            window,
            cx,
        )
    });
    cx.run_until_parked();
    cx.editor(|editor, window, cx| {
        assert!(editor.focus_handle(cx).is_rendered(window));
        assert!(second.focus_handle(cx).is_focused(window));
    });
    if first.send("left").is_ok() {
        cx.run_until_parked();
    }
    assert_eq!(menu_action(&mut cx), None);
    assert!(provider.applied.borrow().is_empty());
}

#[gpui::test]
async fn code_action_explicit_cancel_during_fetch_is_final(cx: &mut TestAppContext) {
    let (mut cx, provider) = controlled_editor(cx).await;
    let first = take_request(&mut cx, &provider);
    cx.dispatch_action(ToggleCodeActions::default());
    cx.run_until_parked();
    cx.dispatch_action(Cancel);
    cx.run_until_parked();
    if first.send("left").is_ok() {
        cx.run_until_parked();
    }
    assert_eq!(menu_action(&mut cx), None);
    assert!(provider.applied.borrow().is_empty());
}

#[gpui::test]
async fn code_action_other_service_shutdown_preserves_the_current_query(cx: &mut TestAppContext) {
    let (mut cx, provider) = controlled_editor(cx).await;
    let pending = take_request(&mut cx, &provider);
    let unrelated = LanguageServerId(999);
    assert_ne!(unrelated, provider.server);
    cx.update_editor(|editor, _, cx| {
        editor
            .project()
            .expect("local project")
            .update(cx, |_, cx| {
                cx.emit(project::Event::LanguageServerRemoved(unrelated));
            });
    });
    cx.run_until_parked();
    pending
        .send("left")
        .expect("the document's server is still active");
    cx.run_until_parked();
    cx.dispatch_action(ToggleCodeActions::default());
    cx.run_until_parked();
    assert_eq!(menu_action(&mut cx).as_deref(), Some("left"));
}

#[gpui::test]
async fn code_action_click_from_a_replaced_list_cannot_confirm_the_same_index(
    cx: &mut TestAppContext,
) {
    let (mut cx, provider) = controlled_editor(cx).await;
    show_actions(&mut cx, &provider);
    let old = cx
        .editor(|editor, _, _| match editor.context_menu.borrow().as_ref() {
            Some(CodeContextMenu::CodeActions(menu)) => Some(menu.actions.clone()),
            _ => None,
        })
        .expect("rendered list");
    cx.dispatch_action(Cancel);
    cx.run_until_parked();
    cx.dispatch_action(ToggleCodeActions::default());
    cx.run_until_parked();
    cx.update_editor(|editor, window, cx| {
        assert!(
            editor
                .confirm_rendered_code_action(&old, 0, window, cx)
                .is_none()
        );
    });
    assert!(provider.applied.borrow().is_empty());
    assert_eq!(menu_action(&mut cx).as_deref(), Some("left"));
    cx.dispatch_action(ConfirmCodeAction { item_ix: Some(0) });
    cx.run_until_parked();
    assert_eq!(provider.applied.borrow().as_slice(), ["left"]);
}

#[gpui::test]
async fn code_action_same_turn_revoke_and_trust_invalidates_before_events(cx: &mut TestAppContext) {
    let (mut cx, provider) = trusted_editor(cx).await;
    show_actions(&mut cx, &provider);
    cx.update_editor(|editor, window, cx| {
        let tree = editor.code_action_worktree(cx).expect("local file");
        let store = editor.project().expect("project").read(cx).worktree_store();
        let trust = TrustedWorktrees::try_get_global(cx).expect("test trust store");
        let paths = || [PathTrust::Worktree(tree)].into_iter().collect();
        trust.update(cx, |trust, cx| {
            trust.restrict(store.downgrade(), paths(), cx);
            trust.trust(&store, paths(), cx);
        });
        assert!(
            editor
                .confirm_code_action(&ConfirmCodeAction { item_ix: Some(0) }, window, cx)
                .is_none()
        );
    });
    assert!(provider.applied.borrow().is_empty());
}

#[gpui::test]
async fn code_action_clear_trust_blocks_new_requests_until_trusted(cx: &mut TestAppContext) {
    let (mut cx, provider) = trusted_editor(cx).await;
    show_actions(&mut cx, &provider);
    cx.update_editor(|editor, window, cx| {
        let trust = TrustedWorktrees::try_get_global(cx).expect("trust");
        trust.update(cx, |trust, cx| trust.clear_trusted_paths(cx));
        let source = editor.buffer.read(cx).as_singleton().expect("source");
        assert!(CodeActionTarget::capture(editor, &source, cx).is_none());
        assert!(
            editor
                .confirm_code_action(&ConfirmCodeAction { item_ix: Some(0) }, window, cx)
                .is_none()
        );
    });
    cx.run_until_parked();
    cx.dispatch_action(ToggleCodeActions::default());
    cx.executor().advance_clock(CODE_ACTIONS_DEBOUNCE_TIMEOUT);
    cx.run_until_parked();
    assert!(provider.pending.borrow().is_empty());
    assert!(provider.applied.borrow().is_empty());
}

fn menu_task() -> task::TaskTemplate {
    task::TaskTemplate {
        label: "Controlled task".to_owned(),
        command: "fixture-no-process".to_owned(),
        save: task::SaveStrategy::None,
        ..Default::default()
    }
}

struct CountingTerminal(Rc<std::cell::Cell<usize>>);

impl workspace::TerminalProvider for CountingTerminal {
    fn spawn(
        &self,
        _: task::SpawnInTerminal,
        _: &mut Window,
        _: &mut App,
    ) -> Task<Option<Result<std::process::ExitStatus>>> {
        self.0.set(self.0.get() + 1);
        Task::ready(Some(Ok(Default::default())))
    }
}

#[gpui::test]
async fn code_action_task_without_cwd_runs_once_outside_the_editor_update(cx: &mut TestAppContext) {
    let (mut cx, _) = trusted_editor(cx).await;
    let launches = Rc::new(std::cell::Cell::new(0));
    let workspace = cx.editor(|editor, _, _| editor.workspace().expect("workspace"));
    workspace.update_in(&mut cx.cx, |workspace, _, _| {
        workspace.set_terminal_provider(CountingTerminal(launches.clone()));
    });
    let confirm = cx.update_editor(|editor, window, cx| {
        let buffer = editor.buffer.read(cx).as_singleton().expect("source");
        let target = CodeActionTarget::capture(editor, &buffer, cx).expect("active document");
        let context = task::TaskContext::default();
        let task = menu_task()
            .resolve_task("controlled", &context)
            .expect("test task");
        assert!(task.resolved.cwd.is_none());
        let tasks = ResolvedTasks {
            templates: [(project::TaskSourceKind::UserInput, task)]
                .into_iter()
                .collect(),
            position: editor.selections.newest_anchor().head(),
        };
        *editor.context_menu.get_mut() = Some(CodeContextMenu::CodeActions(CodeActionsMenu {
            buffer,
            target,
            actions: Rc::new(CodeActionContents::new(
                Some(tasks),
                None,
                Vec::new(),
                context,
            )),
            selected_item: 0,
            scroll_handle: UniformListScrollHandle::default(),
            deployed_from: None,
        }));
        editor
            .confirm_code_action(&ConfirmCodeAction { item_ix: Some(0) }, window, cx)
            .expect("confirm")
    });
    confirm.await.expect("task confirmation");
    cx.run_until_parked();
    assert_eq!(launches.get(), 1);
}

fn insert_runnable(cx: &mut EditorTestContext) {
    cx.update_editor(|editor, _, cx| {
        let buffer = editor.buffer.read(cx).as_singleton().expect("source");
        editor.runnables.insert(
            buffer.read(cx).remote_id(),
            0,
            buffer.read(cx).version(),
            crate::runnables::RunnableTasks {
                templates: vec![(project::TaskSourceKind::UserInput, menu_task())],
                offset: editor.selections.newest_anchor().head(),
                column: 0,
                extra_variables: Default::default(),
                context_range: multi_buffer::BufferOffset(0)..multi_buffer::BufferOffset(1),
            },
        );
    });
}

#[gpui::test]
async fn code_action_quick_launch_keeps_the_confirmed_task_alive(cx: &mut TestAppContext) {
    let (mut cx, _) = trusted_editor(cx).await;
    let launches = Rc::new(std::cell::Cell::new(0));
    let workspace = cx.editor(|editor, _, _| editor.workspace().expect("workspace"));
    workspace.update_in(&mut cx.cx, |workspace, _, _| {
        workspace.set_terminal_provider(CountingTerminal(launches.clone()));
    });
    insert_runnable(&mut cx);
    cx.update_editor(|editor, window, cx| {
        editor.toggle_code_actions(
            &ToggleCodeActions {
                deployed_from: Some(CodeActionSource::RunMenu(crate::display_map::DisplayRow(0))),
                quick_launch: true,
            },
            window,
            cx,
        );
    });
    cx.run_until_parked();
    assert_eq!(launches.get(), 1);
    assert_eq!(menu_action(&mut cx), None);
}

#[gpui::test]
async fn code_action_run_menu_rejects_rows_before_reparse(cx: &mut TestAppContext) {
    let (mut cx, _) = controlled_editor(cx).await;
    insert_runnable(&mut cx);
    cx.set_state("neˇw_name");
    cx.update_editor(|editor, window, cx| {
        editor.toggle_code_actions(
            &ToggleCodeActions {
                deployed_from: Some(CodeActionSource::RunMenu(crate::display_map::DisplayRow(0))),
                quick_launch: false,
            },
            window,
            cx,
        );
    });
    cx.run_until_parked();
    assert_eq!(menu_action(&mut cx), None);
}

#[gpui::test]
async fn code_action_revocation_follows_the_invoked_excerpt_not_the_caret(cx: &mut TestAppContext) {
    let (mut cx, _) = trusted_editor(cx).await;
    let (project, workspace, first) = cx.editor(|editor, _, cx| {
        (
            editor.project().cloned().expect("project"),
            editor.workspace().expect("workspace"),
            editor.buffer.read(cx).as_singleton().expect("first source"),
        )
    });
    let second_path = EditorLspTestContext::root_path()
        .with_file_name("other")
        .join("second.txt");
    let second = project
        .update(&mut cx.cx, |project, cx| {
            project.open_local_buffer(second_path, cx)
        })
        .await
        .expect("second source");
    let editor = workspace.update_in(&mut cx.cx, |workspace, window, cx| {
        let excerpts = cx.new(|cx| {
            let mut excerpts = MultiBuffer::new(Capability::ReadWrite);
            for (id, source) in [(0, &first), (1, &second)] {
                let end = source.read(cx).max_point();
                excerpts.set_excerpts_for_path(
                    PathKey::sorted(id),
                    source.clone(),
                    vec![Point::new(0, 0)..end],
                    0,
                    cx,
                );
            }
            excerpts
        });
        let editor =
            cx.new(|cx| Editor::for_multibuffer(excerpts, Some(project.clone()), window, cx));
        workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        editor
    });
    cx.run_until_parked();
    editor.update_in(&mut cx.cx, |editor, window, cx| {
        editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
            selections.select_ranges([Point::new(0, 1)..Point::new(0, 1)])
        });
        let at_caret = CodeActionTarget::capture(editor, &first, cx).expect("caret source");
        let at_gutter = CodeActionTarget::capture(editor, &second, cx).expect("gutter source");
        let tree = second.read(cx).file().expect("file").worktree_id(cx);
        assert_eq!(
            editor.code_action_worktree(cx),
            first.read(cx).file().map(|file| file.worktree_id(cx))
        );
        assert_ne!(editor.code_action_worktree(cx), Some(tree));
        let store = project.read(cx).worktree_store();
        let trust = TrustedWorktrees::try_get_global(cx).expect("trust");
        let paths = || [PathTrust::Worktree(tree)].into_iter().collect();
        trust.update(cx, |trust, cx| {
            trust.restrict(store.downgrade(), paths(), cx);
            assert!(trust.worktree_trust_version(&store, tree, cx).is_none());
            trust.trust(&store, paths(), cx);
        });
        assert!(at_caret.can_present(editor, &first, window, cx));
        assert!(!at_gutter.can_present(editor, &second, window, cx));
        assert!(CodeActionTarget::capture(editor, &second, cx).is_some());
    });
}

#[gpui::test]
async fn code_action_result_does_not_take_over_a_different_split(cx: &mut TestAppContext) {
    let (mut cx, _) = controlled_editor(cx).await;
    let (send, receive) = oneshot::channel();
    let original = cx.update_workspace(|workspace, _, _| workspace.active_pane().clone());
    let pending = cx.update_editor(|editor, window, cx| {
        let workspace = editor.workspace().expect("source workspace").downgrade();
        cx.spawn_in(window, async move |editor, cx| {
            Editor::open_project_transaction(&editor, workspace, receive.await?, "Fix".into(), cx)
                .await
        })
    });
    let (second, selected, transaction) = cx.update_workspace(|workspace, window, cx| {
        let second = workspace.split_pane(original.clone(), SplitDirection::Right, window, cx);
        let buffer = cx.new(|cx| Buffer::local("new tab", cx));
        let selected = cx.new(|cx| Editor::for_buffer(buffer, None, window, cx));
        workspace.add_item(
            second.clone(),
            Box::new(selected.clone()),
            None,
            true,
            true,
            window,
            cx,
        );
        let source = cx.new(|cx| Buffer::local("before", cx));
        let change = source.update(cx, |buffer, cx| {
            buffer.set_text("after", cx);
            buffer
                .finalize_last_transaction()
                .cloned()
                .expect("first transaction")
        });
        (
            second,
            selected,
            ProjectTransaction([(source, change)].into_iter().collect()),
        )
    });
    cx.run_until_parked();
    send.send(transaction).expect("transaction receiver");
    pending.await.expect("show transaction");
    cx.run_until_parked();
    cx.update_workspace(|workspace, window, cx| {
        assert_eq!(workspace.active_pane(), &second);
        assert!(selected.focus_handle(cx).is_focused(window));
        assert_eq!(second.read(cx).items_len(), 1);
        assert_eq!(original.read(cx).items_len(), 2);
    });
}

#[gpui::test]
async fn code_action_lens_task_without_cwd_uses_the_document_owner(cx: &mut TestAppContext) {
    let (mut cx, provider) = controlled_editor(cx).await;
    let launches = Rc::new(std::cell::Cell::new(0));
    cx.update_workspace(|workspace, _, cx| {
        let project = workspace.project().read(cx);
        let store = project.worktree_store();
        let tree = project
            .visible_worktrees(cx)
            .next()
            .expect("worktree")
            .read(cx)
            .id();
        project::trusted_worktrees::init(Default::default(), cx);
        let trust = TrustedWorktrees::try_get_global(cx).expect("trust store");
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            )
        });
        workspace.set_terminal_provider(CountingTerminal(launches.clone()));
    });
    cx.update_editor(|editor, window, cx| {
        let source = editor.buffer.read(cx).as_singleton().expect("source");
        let start = source.read(cx).anchor_before(0);
        let action = CodeAction {
            server_id: provider.server,
            range: start..start,
            lsp_action: LspAction::Action(Box::default()),
            resolved: true,
        };
        let workspace = editor.workspace().expect("workspace");
        assert!(crate::code_lens::schedule_task(
            menu_task(),
            &action,
            None,
            editor,
            &workspace,
            window,
            cx
        ));
    });
    cx.run_until_parked();
    assert_eq!(launches.get(), 1);
}

#[gpui::test]
async fn code_action_queued_task_rechecks_its_origin_even_without_cwd(cx: &mut TestAppContext) {
    let (mut cx, _) = trusted_editor(cx).await;
    let (workspace, project, first_tree) = cx.editor(|editor, _, cx| {
        (
            editor.workspace().expect("workspace"),
            editor.project().cloned().expect("project"),
            editor.code_action_worktree(cx).expect("first tree"),
        )
    });
    let path = EditorLspTestContext::root_path()
        .with_file_name("other")
        .join("second.txt");
    let second = project
        .update(&mut cx.cx, |project, cx| {
            project.open_local_buffer(path, cx)
        })
        .await
        .expect("task source");
    let launches = Rc::new(std::cell::Cell::new(0));
    for revoke_target in [true, false] {
        workspace.update_in(&mut cx.cx, |workspace, window, cx| {
            workspace.set_terminal_provider(CountingTerminal(launches.clone()));
            let task = menu_task()
                .resolve_task("controlled", &Default::default())
                .expect("task");
            assert!(task.resolved.cwd.is_none());
            let tree = second.read(cx).file().expect("second file").worktree_id(cx);
            assert_ne!(first_tree, tree);
            assert_eq!(
                workspace
                    .active_project_path(cx)
                    .expect("caret")
                    .worktree_id,
                first_tree
            );
            workspace.schedule_buffer_task(
                &second,
                project::TaskSourceKind::UserInput,
                task,
                |_, _| {},
                window,
                cx,
            );
            let store = project.read(cx).worktree_store();
            let trust = TrustedWorktrees::try_get_global(cx).expect("trust");
            let affected = if revoke_target { tree } else { first_tree };
            let paths = || [PathTrust::Worktree(affected)].into_iter().collect();
            trust.update(cx, |trust, cx| {
                trust.restrict(store.downgrade(), paths(), cx);
                trust.trust(&store, paths(), cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(launches.get(), usize::from(!revoke_target));
    }
}

#[gpui::test]
async fn code_action_menu_obeys_lens_refresh_from_the_serving_language_server(
    cx: &mut TestAppContext,
) {
    let (mut cx, provider) = controlled_editor(cx).await;
    crate::editor_tests::update_test_editor_settings(&mut cx, &|settings| {
        settings.code_lens = Some(settings::CodeLens::Menu);
    });
    show_actions(&mut cx, &provider);
    for server in [LanguageServerId(999), provider.server] {
        cx.update_editor(|editor, _, cx| {
            editor.project().expect("project").update(cx, |_, cx| {
                cx.emit(project::Event::RefreshCodeLens {
                    server_id: Some(server),
                });
            });
        });
        cx.run_until_parked();
        if server != provider.server {
            assert_eq!(menu_action(&mut cx).as_deref(), Some("left"));
        }
    }
    cx.dispatch_action(ConfirmCodeAction { item_ix: Some(0) });
    cx.run_until_parked();
    assert!(provider.applied.borrow().is_empty());
    assert_eq!(menu_action(&mut cx), None);
}

#[gpui::test]
async fn code_action_provider_failure_is_not_a_cached_empty_reply(cx: &mut TestAppContext) {
    let (mut cx, provider) = controlled_editor(cx).await;
    drop(take_request(&mut cx, &provider));
    cx.run_until_parked();
    cx.dispatch_action(ToggleCodeActions::default());
    take_request(&mut cx, &provider)
        .send("after retry")
        .expect("retry");
    cx.run_until_parked();
    assert_eq!(menu_action(&mut cx).as_deref(), Some("after retry"));
}

#[gpui::test]
async fn code_action_menu_rejects_a_lens_evicted_before_confirm(cx: &mut TestAppContext) {
    init_test(cx, |_| {});
    crate::editor_tests::update_test_editor_settings(cx, &|settings| {
        settings.code_lens = Some(settings::CodeLens::Menu);
    });
    let mut cx = EditorLspTestContext::new_rust(
        lsp::ServerCapabilities {
            code_lens_provider: Some(lsp::CodeLensOptions {
                resolve_provider: Some(false),
            }),
            execute_command_provider: Some(lsp::ExecuteCommandOptions {
                commands: vec!["run".into()],
                ..Default::default()
            }),
            ..Default::default()
        },
        cx,
    )
    .await;
    cx.set_request_handler::<lsp::request::CodeLensRequest, _, _>(|_, _, _| async {
        Ok(Some(vec![lsp::CodeLens {
            range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 4)),
            command: Some(lsp::Command {
                title: "Run selected".into(),
                command: "run".into(),
                arguments: None,
            }),
            data: None,
        }]))
    });
    cx.set_state("leˇft");
    cx.dispatch_action(ToggleCodeActions::default());
    cx.run_until_parked();
    cx.executor()
        .advance_clock(CODE_ACTIONS_DEBOUNCE_TIMEOUT * 2);
    cx.run_until_parked();
    assert_eq!(menu_action(&mut cx).as_deref(), Some("Run selected"));
    cx.update_editor(|editor, window, cx| {
        let document = editor.buffer.read(cx).as_singleton().expect("source");
        let id = document.read(cx).remote_id();
        editor
            .project()
            .expect("local project")
            .read(cx)
            .lsp_store()
            .update(cx, |store, _| drop(store.forget_code_lens_task(id)));
        assert!(
            editor
                .confirm_code_action(&ConfirmCodeAction { item_ix: Some(0) }, window, cx)
                .is_none()
        );
    });
}

#[gpui::test]
async fn code_action_lens_resolution_failure_can_retry_at_the_same_caret(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    init_test(cx, |_| {});
    crate::editor_tests::update_test_editor_settings(cx, &|settings| {
        settings.code_lens = Some(settings::CodeLens::Menu);
    });
    let mut cx = EditorLspTestContext::new_rust(
        lsp::ServerCapabilities {
            code_lens_provider: Some(lsp::CodeLensOptions {
                resolve_provider: Some(true),
            }),
            ..Default::default()
        },
        cx,
    )
    .await;
    cx.set_request_handler::<lsp::request::CodeLensRequest, _, _>(|_, _, _| async {
        Ok(Some(vec![lsp::CodeLens {
            range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 4)),
            command: None,
            data: Some(serde_json::json!({"index": 1})),
        }]))
    });
    let calls = Arc::new(AtomicUsize::new(0));
    cx.set_request_handler::<lsp::request::CodeLensResolve, _, _>({
        let calls = calls.clone();
        move |_, mut lens, _| {
            let attempt = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt == 0 {
                    anyhow::bail!("temporary fixture failure");
                }
                lens.command = Some(lsp::Command {
                    title: "Run after retry".into(),
                    command: "run".into(),
                    arguments: None,
                });
                Ok(lens)
            }
        }
    });
    cx.set_state("leˇft");
    for attempt in 1..=2 {
        cx.dispatch_action(ToggleCodeActions::default());
        cx.run_until_parked();
        cx.executor()
            .advance_clock(CODE_ACTIONS_DEBOUNCE_TIMEOUT * 2);
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), attempt);
        assert_eq!(
            menu_action(&mut cx).as_deref(),
            (attempt == 2).then_some("Run after retry")
        );
    }
}

#[gpui::test]
async fn code_action_undo_and_redo_restore_the_invocation_selection(cx: &mut TestAppContext) {
    init_test(cx, |_| {});
    let mut cx = EditorLspTestContext::new_rust(
        lsp::ServerCapabilities {
            code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
            ..Default::default()
        },
        cx,
    )
    .await;
    cx.set_request_handler::<lsp::request::CodeActionRequest, _, _>(|uri, _, _| async move {
        Ok(Some(vec![lsp::CodeActionOrCommand::CodeAction(
            lsp::CodeAction {
                title: "Public".into(),
                edit: Some(lsp::WorkspaceEdit {
                    changes: Some(
                        [(
                            uri,
                            vec![lsp::TextEdit {
                                range: lsp::Range::default(),
                                new_text: "pub ".into(),
                            }],
                        )]
                        .into_iter()
                        .collect(),
                    ),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )]))
    });
    cx.set_state("fn «leftˇ»() {}");
    cx.dispatch_action(ToggleCodeActions::default());
    cx.run_until_parked();
    cx.executor()
        .advance_clock(CODE_ACTIONS_DEBOUNCE_TIMEOUT * 2);
    cx.run_until_parked();
    assert_eq!(menu_action(&mut cx).as_deref(), Some("Public"));
    cx.dispatch_action(ConfirmCodeAction { item_ix: Some(0) });
    cx.run_until_parked();
    cx.assert_editor_state("pub fn «leftˇ»() {}");
    cx.set_selections_state("pub fn left() {}ˇ");
    cx.dispatch_action(Undo);
    cx.run_until_parked();
    cx.assert_editor_state("fn «leftˇ»() {}");
    cx.set_selections_state("ˇfn left() {}");
    cx.dispatch_action(Redo);
    cx.run_until_parked();
    cx.assert_editor_state("pub fn «leftˇ»() {}");
}

#[gpui::test]
async fn code_action_late_lsp_resolve_cannot_edit_a_newer_document(cx: &mut TestAppContext) {
    verify_interrupted_resolve(false, cx).await;
}

#[gpui::test]
async fn code_action_late_lsp_resolve_cannot_reuse_restored_trust(cx: &mut TestAppContext) {
    verify_interrupted_resolve(true, cx).await;
}

async fn verify_interrupted_resolve(revoke: bool, cx: &mut TestAppContext) {
    init_test(cx, |_| {});
    let mut cx = EditorLspTestContext::new_rust(
        lsp::ServerCapabilities {
            code_action_provider: Some(lsp::CodeActionProviderCapability::Options(
                lsp::CodeActionOptions {
                    resolve_provider: Some(true),
                    ..Default::default()
                },
            )),
            ..Default::default()
        },
        cx,
    )
    .await;
    cx.set_state("leˇft");
    let (trust, store, tree) = cx.editor(|editor, _, cx| {
        project::trusted_worktrees::init(Default::default(), cx);
        let store = editor.project().expect("project").read(cx).worktree_store();
        let tree = editor.code_action_worktree(cx).expect("tree");
        let trust = TrustedWorktrees::try_get_global(cx).expect("trust");
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            );
            assert!(trust.worktree_trust_version(&store, tree, cx).is_some());
        });
        (trust, store, tree)
    });
    cx.run_until_parked();
    let (send, receive) = oneshot::channel();
    let mut receive = Some(receive);
    cx.set_request_handler::<lsp::request::CodeActionResolveRequest, _, _>(
        move |uri, mut action, _| {
            let receive = receive.take().expect("one resolve");
            async move {
                receive.await.expect("complete resolve");
                action.edit = Some(lsp::WorkspaceEdit {
                    changes: Some(
                        [(
                            uri,
                            vec![lsp::TextEdit {
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 0),
                                    lsp::Position::new(0, 4),
                                ),
                                new_text: "stale".into(),
                            }],
                        )]
                        .into_iter()
                        .collect(),
                    ),
                    ..Default::default()
                });
                Ok(action)
            }
        },
    );
    let server_id = cx.lsp.server.server_id();
    let pending = cx.update_editor(|editor, _, cx| {
        let source = editor.buffer.read(cx).as_singleton().expect("source");
        let action = CodeAction {
            server_id,
            range: source.read(cx).anchor_before(0)..source.read(cx).anchor_after(4),
            lsp_action: LspAction::Action(Box::new(lsp::CodeAction {
                title: "Old action".into(),
                data: Some(serde_json::json!({ "id": 1 })),
                ..Default::default()
            })),
            resolved: false,
        };
        editor
            .project()
            .expect("local project")
            .update(cx, |project, cx| {
                project.apply_code_action(source, action, true, cx)
            })
    });
    cx.run_until_parked();
    let expected = if revoke {
        trust.update(&mut cx.cx.cx, |trust, cx| {
            let scope = || [PathTrust::Worktree(tree)].into_iter().collect();
            trust.restrict(store.downgrade(), scope(), cx);
            trust.trust(&store, scope(), cx);
            assert!(trust.worktree_trust_version(&store, tree, cx).is_some());
        });
        "leˇft"
    } else {
        cx.set_state("newerˇ");
        "newerˇ"
    };
    send.send(()).expect("resolve is pending");
    let result = pending.await;
    cx.run_until_parked();
    cx.assert_editor_state(expected);
    assert_eq!(
        result.expect_err("reject stale edit").to_string(),
        ui::t("This action is no longer available")
    );
}

#[gpui::test]
async fn code_action_shortcut_before_mouse_menu_focus_displays_one_popup(cx: &mut TestAppContext) {
    let (mut cx, provider) = controlled_editor(cx).await;
    // Keep the original selection so opening the mouse menu does not
    // legitimately start a replacement action request at another caret.
    cx.set_selections_state("«leftˇ» + right");
    take_request(&mut cx, &provider)
        .send("left")
        .expect("action");
    cx.run_until_parked();
    cx.dispatch_action(OpenContextMenu);
    assert!(cx.editor(|editor, _, _| editor.has_mouse_context_menu()));
    cx.dispatch_action(ToggleCodeActions::default());
    cx.run_until_parked();
    assert_eq!(menu_action(&mut cx).as_deref(), Some("left"));
    assert!(!cx.editor(|editor, _, _| editor.has_mouse_context_menu()));
}
