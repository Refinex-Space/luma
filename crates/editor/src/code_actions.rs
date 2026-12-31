use super::*;
use project::trusted_worktrees::{PathTrust, TrustedWorktrees, TrustedWorktreesEvent};
use workspace::ActionAvailability;

#[cfg(test)]
mod tests;

/// A provider can display the failure in its still-open preview. Retain the
/// original error for callers without also presenting a workspace notification.
#[derive(Debug)]
pub struct PresentedCodeActionError(pub String);

impl std::fmt::Display for PresentedCodeActionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct CodeActionTarget {
    generation: u64,
    read_only: bool,
    restricted: bool,
    buffer: EntityId,
    version: clock::Global,
    selection: Selection<Anchor>,
    path: Option<ProjectPath>,
    root: Option<EntityId>,
    trust: Option<project::trusted_worktrees::WorktreeTrustVersion>,
    servers: HashSet<LanguageServerId>,
    lens: Option<(
        project::lsp_store::code_lens::CodeLensActionId,
        Arc<CodeAction>,
    )>,
}

impl CodeActionTarget {
    pub(super) fn capture(editor: &Editor, buffer: &Entity<Buffer>, cx: &App) -> Option<Self> {
        Self::snapshot(editor, buffer, cx).filter(|target| !target.read_only && !target.restricted)
    }

    fn snapshot(editor: &Editor, buffer: &Entity<Buffer>, cx: &App) -> Option<Self> {
        let document = buffer.read(cx);
        if editor
            .buffer()
            .read(cx)
            .buffer(document.remote_id())
            .as_ref()
            != Some(buffer)
        {
            return None;
        }
        let read_only = editor.read_only(cx) || document.read_only();
        let mut restricted = false;
        let path = document
            .file()
            .map(|file| ProjectPath::from_file(file.as_ref(), cx));
        let mut root = None;
        let mut trust = None;
        let mut servers = HashSet::default();
        if let Some(project) = editor.project() {
            let project = project.read(cx);
            if let Some(path) = &path {
                let tree = path.worktree_id;
                if let Some(store) = TrustedWorktrees::try_get_global(cx) {
                    trust =
                        store
                            .read(cx)
                            .worktree_trust_version(&project.worktree_store(), tree, cx);
                    restricted = trust.is_none();
                }
                root = Some(project.worktree_for_id(tree, cx)?.entity_id());
            }
            if let Some(ids) = project
                .lsp_store()
                .read(cx)
                .language_server_ids_for_opened_buffer(document.remote_id())
            {
                servers.clone_from(ids);
            }
        }
        Some(Self {
            generation: editor.code_action_generation,
            read_only,
            restricted,
            buffer: buffer.entity_id(),
            version: document.version(),
            selection: *editor.selections.newest_anchor(),
            path,
            root,
            trust,
            servers,
            lens: None,
        })
    }

    pub(super) fn with_lens(
        mut self,
        lens: project::lsp_store::code_lens::CodeLensActionId,
        action: &CodeAction,
    ) -> Self {
        self.lens = Some((lens, Arc::new(action.clone())));
        self
    }

    fn current(&self, editor: &Editor, buffer: &Entity<Buffer>, cx: &App) -> bool {
        if self.generation != editor.code_action_generation {
            return false;
        }
        let Some(mut current) = Self::capture(editor, buffer, cx) else {
            return false;
        };
        if let Some((lens, action)) = &self.lens {
            if !editor.current_lens_command(buffer, *lens, action, cx) {
                return false;
            }
            current.lens.clone_from(&self.lens);
        }
        current == *self
    }

    fn can_present(
        &self,
        editor: &Editor,
        buffer: &Entity<Buffer>,
        window: &Window,
        cx: &App,
    ) -> bool {
        self.current(editor, buffer, cx)
            && editor.focus_handle(cx).is_rendered(window)
            && editor.focus_handle(cx).contains_focused(window, cx)
            && editor.workspace().is_none_or(|workspace| {
                Workspace::for_window(window, cx).is_none_or(|current| current == workspace)
            })
    }
}

impl Editor {
    fn current_lens_command(
        &self,
        buffer: &Entity<Buffer>,
        lens: project::lsp_store::code_lens::CodeLensActionId,
        action: &CodeAction,
        cx: &App,
    ) -> bool {
        if !EditorSettings::get_global(cx).code_lens.show_in_menu() {
            return self.is_code_lens_current(buffer, lens, cx);
        }
        self.lsp_data_enabled()
            && self.project().is_some_and(|owner| {
                let project = owner.read(cx);
                !project.is_disconnected(cx)
                    && project
                        .lsp_store()
                        .read(cx)
                        .is_code_lens_current(buffer, lens, action, cx)
            })
    }

    fn command_buffer(&self, cx: &App) -> Option<Entity<Buffer>> {
        let buffers = self.buffer.read(cx);
        buffers.as_singleton().or_else(|| {
            buffers
                .text_anchor_for_position(self.selections.newest_anchor().head(), cx)
                .map(|(buffer, _)| buffer)
        })
    }

    /// The check is per invocation. A selection can move, or a document can
    /// be replaced, without changing the editor's GPUI focus handle.
    pub fn capture_action_check(
        &self,
        owner: WeakEntity<Self>,
        cx: &App,
    ) -> workspace::ItemActionCheck {
        let generation = self.code_action_generation;
        let selection = *self.selections.newest_anchor();
        let target = self
            .command_buffer(cx)
            .and_then(|buffer| CodeActionTarget::snapshot(self, &buffer, cx));
        Rc::new(move |action, cx| {
            let Some(owner) = owner.upgrade() else {
                return ActionAvailability::Stale;
            };
            let editor = owner.read(cx);
            if generation != editor.code_action_generation
                || &selection != editor.selections.newest_anchor()
                || target
                    != editor
                        .command_buffer(cx)
                        .and_then(|buffer| CodeActionTarget::snapshot(editor, &buffer, cx))
            {
                return ActionAvailability::Stale;
            }
            editor.action_availability(action, cx)
        })
    }

    pub fn dispatch_checked_action(
        check: &workspace::ItemActionCheck,
        focus: &FocusHandle,
        action: &dyn Action,
        window: &mut Window,
        cx: &mut App,
    ) {
        if check(action, cx) != ActionAvailability::Available
            || !window.is_action_available_in(action, focus, cx)
        {
            return;
        }
        window.focus(focus, cx);
        let focus = focus.clone();
        let check = check.clone();
        let action = action.boxed_clone();
        window.defer(cx, move |window, cx| {
            if focus.is_focused(window)
                && window.is_action_available_in(&*action, &focus, cx)
                && check(&*action, cx) == ActionAvailability::Available
            {
                focus.dispatch_action(&*action, window, cx);
            }
        });
    }

    pub fn action_availability(&self, action: &dyn Action, cx: &App) -> ActionAvailability {
        let kind = action.as_any();
        let code_actions = kind.is::<ToggleCodeActions>();
        let changes_text = code_actions
            || kind.is::<Rename>()
            || kind.is::<Format>()
            || kind.is::<FormatSelections>()
            || kind.is::<Cut>()
            || kind.is::<Paste>();
        if changes_text && self.read_only(cx) {
            return ActionAvailability::Disabled(ui::t("This tab is read-only"));
        }
        if code_actions {
            let Some(buffer) = self.command_buffer(cx) else {
                return ActionAvailability::Disabled(ui::t("No Code Actions Available"));
            };
            if buffer.read(cx).read_only() {
                return ActionAvailability::Disabled(ui::t("This tab is read-only"));
            }
            if CodeActionTarget::capture(self, &buffer, cx).is_none() {
                return ActionAvailability::Disabled(ui::t(
                    "Restricted Mode · Trust the project to analyze",
                ));
            }
            if !self.has_available_code_actions_for_selection()
                && self.code_action_providers.len() <= 1
                && (self.code_action_providers.is_empty()
                    || matches!(
                        self.code_actions_for_selection,
                        CodeActionsForSelection::Ready(_)
                    ))
            {
                let document = buffer.read(cx);
                let source = self.buffer.read(cx);
                let has_task = source
                    .text_anchor_for_position(self.selections.newest_anchor().head(), cx)
                    .is_some_and(|(_, anchor)| {
                        let row = anchor.to_point(&document.snapshot()).row;
                        self.runnables
                            .current_row((document.remote_id(), row), &document.version())
                            .is_some_and(|tasks| !tasks.templates.is_empty())
                    });
                if !has_task {
                    return ActionAvailability::Disabled(ui::t("No Code Actions Available"));
                }
            }
        }
        ActionAvailability::Available
    }

    pub(super) fn code_action_worktree(&self, cx: &App) -> Option<project::WorktreeId> {
        // Gutter actions in an excerpted document can belong to a different
        // project root than the caret.
        if let Some(CodeContextMenu::CodeActions(menu)) = self.context_menu.borrow().as_ref() {
            return menu.target.path.as_ref().map(|path| path.worktree_id);
        }
        let buffers = self.buffer.read(cx);
        let buffer = buffers
            .as_singleton()
            .or_else(|| buffers.buffer(self.selections.newest_anchor().head().buffer_id()?))?;
        buffer.read(cx).file().map(|file| file.worktree_id(cx))
    }

    pub(super) fn observe_code_action_trust(
        project: &Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Option<Subscription> {
        let trust = TrustedWorktrees::try_get_global(cx)?;
        let store = project.read(cx).worktree_store().downgrade();
        Some(cx.subscribe(&trust, move |editor, _, event, cx| {
            if let TrustedWorktreesEvent::Restricted(owner, paths) = event
                && owner == &store
                && (paths.is_empty()
                    || editor
                        .code_action_worktree(cx)
                        .is_some_and(|tree| paths.contains(&PathTrust::Worktree(tree))))
            {
                // Restoring trust cannot revive a proposal collected before revocation.
                editor.invalidate_code_actions();
                editor.discard_stale_completions(cx);
                cx.notify();
            }
        }))
    }

    pub(super) fn invalidate_code_actions(&mut self) {
        self.cancel_pending_code_action_menu();
        self.code_action_generation = self.code_action_generation.wrapping_add(1);
        self.code_actions_for_selection = CodeActionsForSelection::None;
        let menu = self.context_menu.get_mut();
        if matches!(menu, Some(CodeContextMenu::CodeActions(_))) {
            *menu = None;
        }
    }

    pub(super) fn code_action_server_removed(
        &mut self,
        server: LanguageServerId,
        cx: &mut Context<Self>,
    ) {
        let affected = match &self.code_actions_for_selection {
            CodeActionsForSelection::Fetching { target, .. } => target
                .as_ref()
                .is_some_and(|target| target.servers.contains(&server)),
            CodeActionsForSelection::Ready(ready) => {
                ready.target.servers.contains(&server)
                    || ready
                        .actions
                        .iter()
                        .any(|candidate| candidate.action.server_id == server)
            }
            CodeActionsForSelection::None => false,
        };
        if affected
            || matches!(self.context_menu.get_mut(), Some(CodeContextMenu::CodeActions(menu)) if menu.target.servers.contains(&server))
        {
            self.invalidate_code_actions();
            cx.notify();
        }
    }

    pub fn register_code_action_provider(&mut self, provider: Rc<dyn CodeActionProvider>) {
        if !self
            .code_action_providers
            .iter()
            .any(|existing| existing.id() == provider.id())
        {
            self.code_action_providers.push(provider);
        }
    }

    pub(super) fn refactor_this(
        &mut self,
        _: &actions::RefactorThis,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .language_at(self.selections.newest_anchor().head(), cx)
            .is_some_and(|language| language.name() == "Java")
        {
            self.java_refactor(None, window, cx);
            return;
        }
        self.toggle_code_actions(
            &ToggleCodeActions {
                deployed_from: Some(CodeActionSource::Refactor),
                quick_launch: false,
            },
            window,
            cx,
        );
    }

    /// Toggles an action selection menu for the latest selection.
    /// May show LSP code actions, code lens' command, runnables and potentially more entities applicable as actions.
    /// Previous menu toggled with this method will be closed.
    pub fn toggle_code_actions(
        &mut self,
        action: &ToggleCodeActions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A shortcut can reach the editor in the two frames before the mouse
        // menu obtains focus. Don't leave that menu over the action picker.
        if self.mouse_context_menu.is_some() && self.focus_handle.contains_focused(window, cx) {
            self.mouse_context_menu = None;
            self.focus_handle.focus(window, cx);
            cx.notify();
        }
        let quick_launch = action.quick_launch;
        let mut context_menu = self.context_menu.borrow_mut();
        if let Some(CodeContextMenu::CodeActions(code_actions)) = context_menu.as_ref() {
            if code_actions.deployed_from == action.deployed_from {
                // Toggle if we're selecting the same one
                *context_menu = None;
                cx.notify();
                return;
            } else {
                // Otherwise, clear it and start a new one
                *context_menu = None;
                cx.notify();
            }
        }
        drop(context_menu);
        if matches!(
            action.deployed_from,
            None | Some(CodeActionSource::QuickActionBar | CodeActionSource::Refactor)
        ) && let Some(reason) = self.action_availability(action, cx).reason()
        {
            if let Some(workspace) = self.workspace() {
                workspace.update(cx, |workspace, cx| {
                    workspace.show_toast(
                        Toast::new(NotificationId::unique::<ToggleCodeActions>(), reason),
                        cx,
                    );
                });
            }
            return;
        }
        // Diagnostic providers may have finished since the last selection change.
        if !matches!(action.deployed_from, Some(CodeActionSource::RunMenu(_)))
            && (self.code_action_providers.len() > 1
                || matches!(
                    self.code_actions_for_selection,
                    CodeActionsForSelection::None
                ))
        {
            self.refresh_code_actions_for_selection(window, cx);
        }
        let snapshot = self.snapshot(window, cx);
        let deployed_from = action.deployed_from.clone();
        let action = action.clone();
        self.completion_tasks.clear();
        self.discard_edit_prediction(EditPredictionDiscardReason::Ignored, cx);

        let multibuffer_point = match &action.deployed_from {
            Some(CodeActionSource::Indicator(row)) | Some(CodeActionSource::RunMenu(row)) => {
                DisplayPoint::new(*row, 0).to_point(&snapshot)
            }
            _ => self
                .selections
                .newest::<Point>(&snapshot.display_snapshot)
                .head(),
        };
        let Some((buffer, buffer_row)) = snapshot
            .buffer_snapshot()
            .buffer_line_for_row(MultiBufferRow(multibuffer_point.row))
            .and_then(|(buffer_snapshot, range)| {
                self.buffer()
                    .read(cx)
                    .buffer(buffer_snapshot.remote_id())
                    .map(|buffer| (buffer, range.start.row))
            })
        else {
            return;
        };
        let Some(target) = CodeActionTarget::capture(self, &buffer, cx) else {
            return;
        };
        let buffer_id = buffer.read(cx).remote_id();
        let tasks = self
            .runnables
            .current_row((buffer_id, buffer_row), &target.version)
            .map(|t| Arc::new(t.to_owned()));

        let project = self.project.clone();
        let runnable_task = match deployed_from {
            Some(CodeActionSource::Indicator(_) | CodeActionSource::Refactor) => {
                Task::ready(Ok(Default::default()))
            }
            _ => {
                let mut task_context_task = Task::ready(Ok(None));
                let workspace = self.workspace().map(|w| w.downgrade());
                if let Some(tasks) = &tasks
                    && let Some(project) = project
                {
                    task_context_task =
                        Self::build_tasks_context(&project, &buffer, buffer_row, tasks, cx);
                }

                cx.spawn_in(window, {
                    let buffer = buffer.clone();
                    async move |editor, cx| {
                        let task_context = match workspace {
                            Some(ws) => task_context_task
                                .await
                                .notify_workspace_async_err(ws, cx)
                                .flatten(),
                            None => task_context_task.await.ok().flatten(),
                        };

                        let resolved_tasks =
                            tasks
                                .zip(task_context.clone())
                                .map(|(tasks, task_context)| ResolvedTasks {
                                    templates: tasks.resolve(&task_context).collect(),
                                    position: snapshot.buffer_snapshot().anchor_before(Point::new(
                                        multibuffer_point.row,
                                        tasks.column,
                                    )),
                                });
                        let debug_scenarios = editor
                            .update(cx, |editor, cx| {
                                editor.debug_scenarios(&resolved_tasks, &buffer, cx)
                            })?
                            .await;
                        anyhow::Ok((resolved_tasks, debug_scenarios, task_context))
                    }
                })
            }
        };

        // A later selection may finish fetching while task/debug configuration
        // is being resolved. Only await the request that the user opened.
        let code_actions = match (&deployed_from, &self.code_actions_for_selection) {
            (Some(CodeActionSource::RunMenu(_)), _) | (_, CodeActionsForSelection::None) => None,
            (_, CodeActionsForSelection::Fetching { task, .. }) => Some(task.clone()),
            (_, CodeActionsForSelection::Ready(ready)) => {
                Some(Task::ready(Some(ready.clone())).shared())
            }
        };

        self.pending_code_action_menu = cx.spawn_in(window, async move |editor, cx| {
            let Some((resolved_tasks, debug_scenarios, task_context)) =
                runnable_task.await.log_err()
            else {
                return;
            };
            let code_actions = match code_actions {
                Some(code_actions) => code_actions
                    .await
                    .filter(|ready| {
                        if *ready.target != target {
                            return false;
                        }
                        let location = &ready.location;
                        let snapshot = location.buffer.read_with(cx, |buffer, _| buffer.snapshot());
                        let point_range = location.range.to_point(&snapshot);
                        (point_range.start.row..=point_range.end.row).contains(&buffer_row)
                    })
                    .map(|ActionFetchReady { actions, .. }| {
                        if deployed_from != Some(CodeActionSource::Refactor) {
                            return actions;
                        }
                        // Filter the provider entries together with their resolution handles.
                        // A displayed index must keep identifying the original provider action.
                        actions
                            .iter()
                            .filter(|entry| {
                                let project::LspAction::Action(action) = &entry.action.lsp_action
                                else {
                                    return false;
                                };
                                entry.lens.is_none()
                                    && action.disabled.is_none()
                                    && action.kind.as_ref().is_some_and(|kind| {
                                        let kind = kind.as_str();
                                        kind == "refactor" || kind.starts_with("refactor.")
                                    })
                            })
                            .cloned()
                            .collect::<Rc<[_]>>()
                    }),
                None => None,
            };

            editor
                .update_in(cx, |editor, window, cx| {
                    if !target.can_present(editor, &buffer, window, cx) {
                        return;
                    }
                    let spawn_straight_away = quick_launch
                        && resolved_tasks
                            .as_ref()
                            .is_some_and(|tasks| tasks.templates.len() == 1)
                        && code_actions
                            .as_ref()
                            .is_none_or(|actions| actions.is_empty())
                        && debug_scenarios.is_empty();

                    crate::hover_popover::hide_hover(editor, cx);
                    let actions = CodeActionContents::new(
                        resolved_tasks,
                        code_actions,
                        debug_scenarios,
                        task_context.unwrap_or_default(),
                    );

                    // Don't show the menu if there are no actions available
                    if actions.is_empty() {
                        if deployed_from == Some(CodeActionSource::Refactor)
                            && let Some(workspace) = editor.workspace()
                        {
                            workspace.update(cx, |workspace, cx| {
                                workspace.show_toast(
                                    Toast::new(
                                        NotificationId::unique::<actions::RefactorThis>(),
                                        ui::t("No refactorings are available for this selection."),
                                    )
                                    .autohide(),
                                    cx,
                                );
                            });
                        }
                        cx.notify();
                        return;
                    }

                    *editor.context_menu.borrow_mut() =
                        Some(CodeContextMenu::CodeActions(CodeActionsMenu {
                            target,
                            buffer,
                            actions: Rc::new(actions),
                            selected_item: Default::default(),
                            scroll_handle: UniformListScrollHandle::default(),
                            deployed_from,
                        }));
                    cx.notify();
                    if spawn_straight_away
                        && let Some(task) = editor.confirm_code_action(
                            &ConfirmCodeAction { item_ix: Some(0) },
                            window,
                            cx,
                        )
                    {
                        // Once confirmed, application outlives the presentation request.
                        editor.detach_code_action(task, window, cx);
                    }
                })
                .log_err();
        });
    }

    pub(super) fn detach_code_action(
        &self,
        task: Task<Result<()>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let notification = cx.spawn(async move |_, _| match task.await {
            Err(error) if error.is::<PresentedCodeActionError>() => Ok(()),
            result => result,
        });
        self.detach_and_notify_err(notification, window, cx);
    }

    pub(super) fn cancel_pending_code_action_menu(&mut self) -> bool {
        if self.pending_code_action_menu.is_ready() {
            return false;
        }
        self.pending_code_action_menu = Task::ready(());
        true
    }

    pub(super) fn confirm_rendered_code_action(
        &mut self,
        rendered: &Rc<CodeActionContents>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        // A click from the previous frame may arrive after the picker was rebuilt.
        let Some(CodeContextMenu::CodeActions(menu)) = self.context_menu.get_mut() else {
            return None;
        };
        if !Rc::ptr_eq(rendered, &menu.actions) {
            return None;
        }
        self.confirm_code_action(
            &ConfirmCodeAction {
                item_ix: Some(index),
            },
            window,
            cx,
        )
    }

    pub fn confirm_code_action(
        &mut self,
        action: &ConfirmCodeAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let actions_menu =
            if let CodeContextMenu::CodeActions(menu) = self.hide_context_menu(window, cx)? {
                menu
            } else {
                return None;
            };

        if !actions_menu
            .target
            .can_present(self, &actions_menu.buffer, window, cx)
        {
            return None;
        }
        let action_ix = action.item_ix.unwrap_or(actions_menu.selected_item);
        let action = actions_menu.actions.get(action_ix)?;
        let title = action.label();
        let runnable_task_key =
            self.runnable_task_key_for_source(&actions_menu.deployed_from, window, cx);
        let buffer = actions_menu.buffer;
        let workspace = self.workspace()?;

        match action {
            CodeActionsItem::Task(source, task) => Some(self.schedule_code_action_task(
                actions_menu.target,
                buffer,
                (source, task),
                runnable_task_key,
                window,
                cx,
            )),
            CodeActionsItem::CodeAction {
                action,
                provider,
                lens,
            } => {
                if let Some(id) = lens
                    && !self.current_lens_command(&buffer, id, &action, cx)
                {
                    return None;
                }
                if code_lens::try_handle_client_command(&action, lens, self, &workspace, window, cx)
                {
                    return Some(Task::ready(Ok(())));
                }

                if provider.id().as_ref() == "project"
                    && let Some(project) = self.project.clone()
                    && project.read(cx).is_java_refactoring(&action, cx)
                {
                    let invocation = project::java_refactoring::Invocation::Action {
                        title: action.lsp_action.title().to_owned(),
                        kind: action
                            .lsp_action
                            .action_kind()
                            .map(|kind| kind.as_str().to_owned())
                            .unwrap_or_default(),
                    };
                    let request = project.update(cx, |project, cx| {
                        project.java_refactor(
                            buffer,
                            action.range,
                            Some(action.server_id),
                            invocation,
                            cx,
                        )
                    });
                    java_refactoring::show(workspace, project, request, window, cx);
                    return Some(Task::ready(Ok(())));
                }
                let selections = self.selections.all_anchors(&self.display_snapshot(cx));
                let add_selections = self.add_selections_state.clone();
                let apply_code_action =
                    provider.apply_code_action(buffer.clone(), action, true, window, cx);
                let workspace = workspace.downgrade();
                Some(cx.spawn_in(window, async move |editor, cx| {
                    let project_transaction = apply_code_action.await?;
                    if let Some(transaction) = project_transaction.0.get(&buffer) {
                        editor.update(cx, |editor, cx| {
                            // The user may have moved on before the reply. Use the
                            // provider's transaction ID, never the current undo head.
                            if editor.buffer.read(cx).as_singleton().as_ref() == Some(&buffer)
                                && editor
                                    .selection_history
                                    .transaction(transaction.id)
                                    .is_none()
                            {
                                editor.selection_history.insert_transaction(
                                    transaction.id,
                                    selections.clone(),
                                    add_selections.clone(),
                                );
                                if let Some(entry) =
                                    editor.selection_history.transaction_mut(transaction.id)
                                {
                                    entry.redo = Some(selections);
                                    entry.redo_add_selections_state = add_selections;
                                }
                            }
                        })?;
                    }
                    Self::open_project_transaction(
                        &editor,
                        workspace,
                        project_transaction,
                        title,
                        cx,
                    )
                    .await
                }))
            }
            CodeActionsItem::DebugScenario(scenario) => {
                let context = actions_menu.actions.context.clone().into();

                Some(self.dispatch_code_action(
                    actions_menu.target,
                    buffer,
                    window,
                    cx,
                    move |_, buffer, workspace, window, cx| {
                        dap::send_telemetry(&scenario, TelemetrySpawnLocation::Gutter, cx);
                        workspace.start_debug_session(
                            scenario,
                            context,
                            Some(buffer),
                            None,
                            window,
                            cx,
                        );
                    },
                ))
            }
        }
    }

    pub(super) fn schedule_code_action_task(
        &self,
        target: CodeActionTarget,
        buffer: Entity<Buffer>,
        (source, task): (project::TaskSourceKind, task::ResolvedTask),
        indicator: Option<(BufferId, BufferRow)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.dispatch_code_action(
            target,
            buffer,
            window,
            cx,
            move |editor, buffer, workspace, window, cx| {
                if let Some((buffer_id, row)) = indicator {
                    editor.update(cx, |editor, cx| {
                        editor.set_runnable_task_status(
                            buffer_id,
                            row,
                            RunnableTaskStatus::Running,
                            cx,
                        );
                    });
                }
                let editor = editor.downgrade();
                workspace.schedule_buffer_task(
                    &buffer,
                    source,
                    task,
                    move |result, cx| {
                        if let Some((buffer_id, row)) = indicator
                            && let Some(editor) = editor.upgrade()
                        {
                            editor.update(cx, |editor, cx| {
                                editor.set_runnable_task_status(
                                    buffer_id,
                                    row,
                                    RunnableTaskStatus::from(result),
                                    cx,
                                );
                            });
                        }
                    },
                    window,
                    cx,
                );
            },
        )
    }

    fn dispatch_code_action(
        &self,
        target: CodeActionTarget,
        buffer: Entity<Buffer>,
        window: &mut Window,
        cx: &mut Context<Self>,
        dispatch: impl FnOnce(
            Entity<Self>,
            Entity<Buffer>,
            &mut Workspace,
            &mut Window,
            &mut Context<Workspace>,
        ) + 'static,
    ) -> Task<Result<()>> {
        // TaskLaunch may ask the active editor for its project path. Release
        // this editor's update borrow before entering the workspace.
        cx.spawn_in(window, async move |editor, cx| {
            cx.update(|window, cx| {
                let Some(editor) = editor.upgrade() else {
                    return;
                };
                if !target.can_present(editor.read(cx), &buffer, window, cx) {
                    return;
                }
                if let Some(workspace) = editor.read(cx).workspace() {
                    workspace.update(cx, |workspace, cx| {
                        dispatch(editor, buffer, workspace, window, cx);
                    });
                }
            })
        })
    }

    fn runnable_task_key_for_source(
        &self,
        source: &Option<CodeActionSource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(BufferId, BufferRow)> {
        let display_row = match source {
            Some(CodeActionSource::RunMenu(row)) => *row,
            _ => return None,
        };
        let snapshot = self.snapshot(window, cx);
        let multibuffer_row =
            MultiBufferRow(DisplayPoint::new(display_row, 0).to_point(&snapshot).row);
        let (buffer_snapshot, range) = snapshot
            .buffer_snapshot()
            .buffer_line_for_row(multibuffer_row)?;
        Some((buffer_snapshot.remote_id(), range.start.row))
    }

    pub fn code_actions_enabled_for_toolbar(&self, cx: &App) -> bool {
        !self.code_action_providers.is_empty()
            && EditorSettings::get_global(cx).toolbar.code_actions
    }

    pub fn has_available_code_actions_for_selection(&self) -> bool {
        if let CodeActionsForSelection::Ready(ready) = &self.code_actions_for_selection {
            !ready.actions.is_empty()
        } else {
            false
        }
    }

    pub fn context_menu(&self) -> &RefCell<Option<CodeContextMenu>> {
        &self.context_menu
    }

    pub(super) fn render_inline_code_actions(
        &self,
        icon_size: ui::IconSize,
        display_row: DisplayRow,
        is_active: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let show_tooltip = !self.context_menu_visible();
        IconButton::new("inline_code_actions", ui::IconName::BoltFilled)
            .icon_size(icon_size)
            .shape(ui::IconButtonShape::Square)
            .icon_color(ui::Color::Hidden)
            .toggle_state(is_active)
            .when(show_tooltip, |this| {
                this.tooltip({
                    let focus_handle = self.focus_handle.clone();
                    move |_window, cx| {
                        Tooltip::for_action_in(
                            ui::t("Toggle Code Actions"),
                            &ToggleCodeActions {
                                deployed_from: None,
                                quick_launch: false,
                            },
                            &focus_handle,
                            cx,
                        )
                    }
                })
            })
            .on_click(cx.listener(move |editor, _: &ClickEvent, window, cx| {
                window.focus(&editor.focus_handle(cx), cx);
                editor.toggle_code_actions(
                    &crate::actions::ToggleCodeActions {
                        deployed_from: Some(crate::actions::CodeActionSource::Indicator(
                            display_row,
                        )),
                        quick_launch: false,
                    },
                    window,
                    cx,
                );
            }))
            .into_any_element()
    }

    pub(super) fn refresh_code_actions_for_selection(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A menu may still hold a clone of the shared task after a new query
        // replaces it. Cancellation alone cannot prevent a late publication.
        self.invalidate_code_actions();
        if self.code_action_providers.is_empty() || self.read_only(cx) {
            return;
        }
        let generation = self.code_action_generation;
        let task = cx
            .spawn_in(window, async move |editor, cx| {
                cx.background_executor()
                    .timer(CODE_ACTIONS_DEBOUNCE_TIMEOUT)
                    .await;

                let result = Self::fetch_code_actions(&editor, generation, cx).await;
                editor
                    .update(cx, |editor, cx| {
                        if editor.code_action_generation != generation {
                            return None;
                        }
                        let ready = result.filter(|ready| {
                            ready.target.current(editor, &ready.location.buffer, cx)
                        });
                        editor.code_actions_for_selection = match &ready {
                            Some(ready) => CodeActionsForSelection::Ready(ready.clone()),
                            None => CodeActionsForSelection::None,
                        };
                        cx.notify();
                        ready
                    })
                    .ok()
                    .flatten()
            })
            .shared();
        self.code_actions_for_selection = CodeActionsForSelection::Fetching { task, target: None };
    }

    async fn fetch_code_actions(
        editor: &WeakEntity<Self>,
        generation: u64,
        cx: &mut AsyncWindowContext,
    ) -> Option<ActionFetchReady> {
        let (location, target, providers, tasks) = editor
            .update_in(cx, |editor, window, cx| {
                if editor.code_action_generation != generation
                    || editor
                        .selections
                        .newest_anchor()
                        .head()
                        .diff_base_anchor()
                        .is_some()
                {
                    return None;
                }
                let display_snapshot = editor.display_snapshot(cx);
                let selection = editor.selections.newest_adjusted(&display_snapshot);
                let buffer = editor.buffer.read(cx);
                let (start_buffer, start) = buffer.text_anchor_for_position(selection.start, cx)?;
                let (end_buffer, end) = buffer.text_anchor_for_position(selection.end, cx)?;
                if start_buffer != end_buffer {
                    return None;
                }

                let target = Rc::new(CodeActionTarget::capture(editor, &start_buffer, cx)?);
                // Capture server membership at issue time. By the time a
                // removal event runs, the server is gone from the live store.
                if let CodeActionsForSelection::Fetching {
                    target: pending, ..
                } = &mut editor.code_actions_for_selection
                {
                    *pending = Some(target.clone());
                } else {
                    return None;
                }
                let providers = editor.code_action_providers.clone();
                let tasks = providers
                    .iter()
                    .map(|provider| {
                        provider.code_action_entries(&start_buffer, start..end, window, cx)
                    })
                    .collect::<Vec<_>>();
                Some((
                    Location {
                        buffer: start_buffer,
                        range: start..end,
                    },
                    target,
                    providers,
                    tasks,
                ))
            })
            .ok()??;

        let mut actions = Vec::new();
        let mut failed = false;
        for (provider, result) in providers.into_iter().zip(future::join_all(tasks).await) {
            let Some(candidates) = result.log_err() else {
                failed = true;
                continue;
            };
            for (lens, action) in candidates {
                if lens.is_some() {
                    // A failed resolve leaves the original placeholder in the
                    // cache. It isn't an authoritative answer for this caret.
                    if !action.resolved {
                        failed = true;
                        continue;
                    }
                    if action.lsp_action.command().is_none() {
                        continue;
                    }
                }
                actions.push(AvailableCodeAction {
                    action,
                    provider: provider.clone(),
                    lens,
                });
            }
        }
        // Only an authoritative empty response should disable the action.
        // A transient provider failure must still permit a retry at the same caret.
        if failed && actions.is_empty() {
            return None;
        }
        Some(ActionFetchReady {
            target,
            location,
            actions: Rc::from(actions),
        })
    }

    fn debug_scenarios(
        &mut self,
        resolved_tasks: &Option<ResolvedTasks>,
        buffer: &Entity<Buffer>,
        cx: &mut App,
    ) -> Task<Vec<task::DebugScenario>> {
        maybe!({
            let project = self.project()?;
            let dap_store = project.read(cx).dap_store();
            let mut scenarios = vec![];
            let resolved_tasks = resolved_tasks.as_ref()?;
            let buffer = buffer.read(cx);
            let language = buffer.language()?;
            let debug_adapter = LanguageSettings::for_buffer(&buffer, cx)
                .debuggers
                .first()
                .map(SharedString::from)
                .or_else(|| language.config().debuggers.first().map(SharedString::from))?;

            dap_store.update(cx, |dap_store, cx| {
                for (_, task) in &resolved_tasks.templates {
                    let maybe_scenario = dap_store.debug_scenario_for_build_task(
                        task.original_task().clone(),
                        debug_adapter.clone().into(),
                        task.display_label().to_owned().into(),
                        cx,
                    );
                    scenarios.push(maybe_scenario);
                }
            });
            Some(cx.background_spawn(async move {
                futures::future::join_all(scenarios)
                    .await
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
            }))
        })
        .unwrap_or_else(|| Task::ready(vec![]))
    }
}

type ActionEntry = (
    Option<project::lsp_store::code_lens::CodeLensActionId>,
    CodeAction,
);

pub trait CodeActionProvider {
    fn id(&self) -> Arc<str>;

    fn code_actions(
        &self,
        buffer: &Entity<Buffer>,
        range: Range<text::Anchor>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<CodeAction>>>;

    /// Project lenses need a cache identity. Other providers keep their own
    /// validation and do not have to implement the menu-specific protocol.
    fn code_action_entries(
        &self,
        buffer: &Entity<Buffer>,
        range: Range<text::Anchor>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<ActionEntry>>> {
        let actions = self.code_actions(buffer, range, window, cx);
        cx.background_spawn(async move {
            Ok(actions
                .await?
                .into_iter()
                .map(|action| (None, action))
                .collect())
        })
    }

    fn apply_code_action(
        &self,
        buffer_handle: Entity<Buffer>,
        action: CodeAction,
        push_to_history: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<ProjectTransaction>>;
}

impl CodeActionProvider for Entity<Project> {
    fn id(&self) -> Arc<str> {
        "project".into()
    }

    fn code_actions(
        &self,
        buffer: &Entity<Buffer>,
        range: Range<text::Anchor>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<CodeAction>>> {
        let entries = self.code_action_entries(buffer, range, window, cx);
        cx.background_spawn(async move {
            Ok(entries
                .await?
                .into_iter()
                .map(|(_, action)| action)
                .collect())
        })
    }

    fn code_action_entries(
        &self,
        buffer: &Entity<Buffer>,
        range: Range<text::Anchor>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<ActionEntry>>> {
        self.update(cx, |project, cx| {
            let lenses = EditorSettings::get_global(cx)
                .code_lens
                .show_in_menu()
                .then(|| project.code_lens_entries(buffer, range.clone(), cx));
            let actions = project.code_actions(buffer, range, None, cx);
            cx.background_spawn(async move {
                let mut entries = Vec::new();
                if let Some(lenses) = lenses
                    && let Some(lenses) = lenses.await.context("code lens fetch")?
                {
                    entries.extend(lenses.into_iter().map(|(id, action)| (Some(id), action)));
                }
                if let Some(actions) = actions.await.context("code action fetch")? {
                    entries.extend(actions.into_iter().map(|action| (None, action)));
                }
                Ok(entries)
            })
        })
    }

    fn apply_code_action(
        &self,
        buffer_handle: Entity<Buffer>,
        action: CodeAction,
        push_to_history: bool,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<ProjectTransaction>> {
        self.update(cx, |project, cx| {
            project.apply_code_action(buffer_handle, action, push_to_history, cx)
        })
    }
}
