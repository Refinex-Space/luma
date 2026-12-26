use super::*;
use crate::thread_metadata_store::ThreadMetadata;

impl Agent {
    pub fn legacy_history_text(thread: &agent::DbThread) -> String {
        let mut transcript = String::new();
        for message in &thread.messages {
            let (author, text) = match message.as_ref() {
                agent::Message::User(user) => (
                    ui::t("You"),
                    user.content
                        .iter()
                        .filter_map(|content| match content {
                            agent::UserMessageContent::Text(text) => Some(text.as_str()),
                            _ => None,
                        })
                        .join(""),
                ),
                agent::Message::Agent(response) => {
                    (agent::NATIVE_AGENT_NAME, response.visible_text().join(""))
                }
                agent::Message::Resume | agent::Message::Compaction(_) => continue,
            };
            if !text.trim().is_empty() {
                transcript.push_str(&format!("## {author}\n\n{text}\n\n"));
            }
        }
        transcript
    }
}

impl AgentPanel {
    pub(super) fn metadata_matches_project(&self, metadata: &ThreadMetadata, cx: &App) -> bool {
        let project = self.project.read(cx);
        metadata.matches_remote_connection(project.remote_connection_options(cx))
            && metadata.folder_paths().paths() == project.default_path_list(cx).paths()
    }

    pub(super) fn read_legacy_history(
        &self,
        metadata: ThreadMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        let missing = ui::t("No matching local history was found for this project.");
        if !metadata.folder_paths().is_empty() && !self.metadata_matches_project(&metadata, cx) {
            Self::show_deferred_toast(&workspace, missing, cx);
            return;
        }
        let Some(id) = metadata.session_id.clone() else {
            let blocks =
                crate::draft_prompt_store::read(metadata.thread_id, cx).unwrap_or_default();
            let text = blocks
                .iter()
                .filter_map(|block| match block {
                    acp_v2::ContentBlock::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .join("");
            if text.is_empty() {
                Self::show_deferred_toast(&workspace, missing, cx);
            } else {
                self.open_history_buffer(metadata.display_title(), text, window, cx);
            }
            return;
        };
        let store = self.thread_store.clone();
        if store
            .read(cx)
            .thread_from_session_id(&id)
            .is_none_or(|entry| entry.folder_paths.paths() != metadata.folder_paths().paths())
        {
            Self::show_deferred_toast(&workspace, missing, cx);
            return;
        }
        let load = store.update(cx, |store, cx| store.load_thread(id, cx));
        cx.spawn_in(window, async move |this, cx| {
            let thread = load.await?.context(missing)?;
            let text = Agent::legacy_history_text(&thread);
            this.update_in(cx, |panel, window, cx| {
                if ThreadMetadataStore::global(cx)
                    .read(cx)
                    .entry(metadata.thread_id)
                    != Some(&metadata)
                    || (!metadata.folder_paths().is_empty()
                        && !panel.metadata_matches_project(&metadata, cx))
                {
                    Self::show_deferred_toast(&panel.workspace, missing, cx);
                    return;
                }
                panel.open_history_buffer(metadata.display_title(), text, window, cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_notify_err(workspace, window, cx);
    }

    pub(super) fn open_history_buffer(
        &self,
        title: SharedString,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    let title = format!("{title} · {}", ui::t("Read-only"));
                    crate::ui::open_read_only_markdown_buffer(workspace, title, text, window, cx);
                });
            }
        });
    }
}
