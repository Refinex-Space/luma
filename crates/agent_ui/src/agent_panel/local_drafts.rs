use super::*;
use crate::message_editor::MessageEditor;

// No account, authorization or model state belongs to an unconnected draft.
// Keep these separate from the history index until a real session takes over.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub(super) struct LocalDraft {
    pub(super) agent: Agent,
    pub(super) folders: SerializedPathList,
    pub(super) blocks: Arc<[acp_v2::ContentBlock]>,
}

pub(super) struct LocalEditor {
    editor_id: gpui::EntityId,
    _subscription: Subscription,
    pending: Option<Task<()>>,
}

impl AgentPanel {
    pub(super) fn track_local_editor(
        &mut self,
        view: &Entity<ConversationView>,
        cx: &mut Context<Self>,
    ) {
        let conversation = view.read(cx);
        let id = conversation.thread_id;
        let Some(editor) = conversation.local_draft_editor().cloned() else {
            self.local_editors.remove(&id);
            // Keep the last validated local copy until the session draft
            // write succeeds, or the first sent turn has left draft state.
            if (conversation.local_draft_transferred
                || conversation
                    .root_thread(cx)
                    .is_some_and(|thread| !thread.read(cx).is_draft_thread()))
                && self.local_drafts.remove(&id).is_some()
            {
                self.serialize(cx);
            }
            return;
        };
        if self
            .local_editors
            .get(&id)
            .is_some_and(|seen| seen.editor_id == editor.entity_id())
        {
            return;
        }
        let project = self.project.read(cx);
        if !project.is_local() || project.is_shared() {
            return;
        }
        let agent = conversation.agent_key().clone();
        let folders = project.default_path_list(cx);
        let subscription = cx.subscribe(&editor, {
            let agent = agent.clone();
            let folders = folders.clone();
            move |panel, editor, event, cx| {
                if matches!(
                    event,
                    crate::MessageEditorEvent::Edited | crate::MessageEditorEvent::LostFocus
                ) {
                    panel.save_local_draft(id, &agent, &folders, editor, cx);
                    cx.emit(AgentPanelEvent::EntryChanged);
                }
            }
        });
        self.local_editors.insert(
            id,
            LocalEditor {
                editor_id: editor.entity_id(),
                _subscription: subscription,
                pending: None,
            },
        );
        self.save_local_draft(id, &agent, &folders, editor, cx);
    }

    fn save_local_draft(
        &mut self,
        id: ThreadId,
        agent: &Agent,
        folders: &PathList,
        editor: Entity<MessageEditor>,
        cx: &mut Context<Self>,
    ) {
        let Some(tracked) = self.local_editors.get_mut(&id) else {
            return;
        };
        tracked.pending.take();
        let project = self.project.read(cx);
        if self.workspace_id.is_none()
            || !project.is_local()
            || project.is_shared()
            || project.default_path_list(cx) != *folders
            || editor.read(cx).is_composing(cx)
        {
            return;
        }
        if editor.read(cx).is_empty(cx) {
            if self.local_drafts.remove(&id).is_some() {
                self.serialize(cx);
            }
            return;
        }

        // Wait for pending paste and mention resolution. A synchronous editor
        // snapshot could persist only the text portion of an incomplete draft.
        let agent = agent.clone();
        let folders = folders.clone();
        let revision = editor.read(cx).draft_revision(cx);
        let contents = editor.update(cx, |editor, cx| editor.draft_contents(cx));
        tracked.pending = Some(cx.spawn(async move |this, cx| {
            let Ok(blocks) = contents.await else {
                // A rejected attachment stays in memory for the user to remove.
                log::debug!("Skipping local draft persistence for an unresolved attachment");
                return;
            };
            let blocks = MessageEditor::without_editor_context(&blocks);
            if blocks.is_empty() {
                return;
            }
            this.update(cx, |panel, cx| {
                let project = panel.project.read(cx);
                if !project.is_local()
                    || project.is_shared()
                    || project.default_path_list(cx) != folders
                    || !editor.read(cx).matches_draft(&revision, cx)
                    || panel
                        .local_editors
                        .get(&id)
                        .is_none_or(|tracked| tracked.editor_id != editor.entity_id())
                {
                    return;
                }
                panel.local_drafts.insert(
                    id,
                    LocalDraft {
                        agent,
                        folders: folders.serialize(),
                        blocks: blocks.into(),
                    },
                );
                panel.serialize(cx);
                cx.emit(AgentPanelEvent::EntryChanged);
            })
            .log_err();
        }));
    }

    pub(super) fn restore_local_drafts(
        &mut self,
        serialized: &SerializedAgentPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = self.project.read(cx);
        if self.workspace_id.is_none() || !project.is_local() || project.is_shared() {
            return;
        }
        let folders = project.default_path_list(cx);
        for (id, draft) in &serialized.local_drafts {
            if PathList::deserialize(&draft.folders) != folders
                || draft.blocks.is_empty()
                || self.conversation_view_for_id(id, cx).is_some()
                || ThreadMetadataStore::global(cx)
                    .read(cx)
                    .entry(*id)
                    .is_some_and(|row| {
                        row.agent_id != draft.agent.id() || !row.is_draft() || row.archived
                    })
            {
                continue;
            }
            let Some(thread) = self.create_agent_thread_with_server(
                draft.agent.clone(),
                None,
                Some(*id),
                Some(folders.clone()),
                None,
                Some(AgentInitialContent::ContentBlock {
                    blocks: draft.blocks.to_vec(),
                    auto_submit: false,
                }),
                AgentThreadSource::Handoff,
                window,
                cx,
            ) else {
                continue;
            };
            let view = thread.conversation_view;
            if self.draft_thread.is_none() && serialized.new_draft_thread_id == Some(*id) {
                self.observe_draft_editor(&view, cx);
                self.draft_thread = Some(view.clone());
            }
            if serialized.active_local_draft == Some(*id)
                && matches!(self.base_view, BaseView::Uninitialized)
                && self.pending_terminal_spawn.is_none()
            {
                self.set_base_view(
                    BaseView::AgentThread {
                        conversation_view: view,
                    },
                    false,
                    window,
                    cx,
                );
            } else if serialized.new_draft_thread_id != Some(*id) {
                self.insert_retained_thread(*id, view, cx);
            }
        }
    }
}
