use super::*;
use crate::thread_metadata_store::ThreadMetadata;
use gpui::DismissEvent;
use ide_ai::{
    DbThread,
    history::{HistoryAttachment, HistoryRole, is_context_text, is_sensitive},
};
use std::ops::Range;
use workspace::ModalView;

fn display_field(text: &str) -> &str {
    if is_sensitive(text) {
        ui::t("Sensitive content hidden")
    } else {
        text
    }
}

#[derive(Default)]
struct HistoryPreview {
    header: String,
    relations: String,
    headings: Vec<(Range<usize>, String)>,
    text: String,
    exchange: Option<String>,
    drafts: Vec<String>,
    media: Vec<(String, SharedString)>,
}

impl HistoryPreview {
    fn heading(&mut self, level: &str, title: &str, sent_at: Option<DateTime<Utc>>) {
        let start = self.text.len();
        let title = display_field(title);
        let mut label = title.to_string();
        self.text.push_str(&format!("{level} {title}"));
        if let Some(time) = sent_at {
            self.text.push_str(&format!(" · {}", time.to_rfc3339()));
            label.push_str(&format!(
                " · {}",
                time.with_timezone(&chrono::Local).format("%m-%d %H:%M")
            ));
        }
        self.text.push_str("\n\n");
        self.headings.push((start..self.text.len(), label));
    }

    fn display_text(&self) -> (String, Vec<Range<usize>>) {
        // Only replace markup inserted by this projection. User-authored
        // Markdown (including headings inside quoted code) stays verbatim.
        let mut body = self.relations.replace("\r\n", "\n");
        let mut labels = Vec::new();
        let mut offset = 0;
        for (range, label) in &self.headings {
            if let Some(chunk) = self.text.get(offset..range.start) {
                body.push_str(&chunk.replace("\r\n", "\n"));
            }
            let start = body.len();
            body.push_str(&label.replace(['\n', '\r'], " "));
            labels.push(start..body.len());
            body.push('\n');
            offset = range.end;
        }
        if let Some(rest) = self.text.get(offset..) {
            body.push_str(rest);
        }
        (body, labels)
    }

    fn markdown_text(&self) -> String {
        format!("{}{}{}", self.header, self.relations, self.text)
    }

    fn from_thread(thread: &DbThread) -> Self {
        let mut preview = Self::default();
        for message in &thread.messages {
            let author = match &message.role {
                HistoryRole::User => {
                    preview.exchange = (!message.text.trim().is_empty())
                        .then(|| format!("{}\n{}", ui::t("Task"), message.text));
                    ui::t("You").to_string()
                }
                HistoryRole::Assistant => {
                    if let Some(exchange) = &mut preview.exchange
                        && !message.text.trim().is_empty()
                    {
                        exchange.push_str(&format!(
                            "\n\n{}\n{}",
                            ui::t("Previous response"),
                            message.text
                        ));
                    }
                    ide_ai::LEGACY_AGENT_NAME.to_string()
                }
                HistoryRole::Tool { name, is_error } => {
                    let status = if *is_error {
                        ui::t("Failed")
                    } else {
                        ui::t("Tool result")
                    };
                    format!("{status} · {name}")
                }
            };
            preview.heading("##", &author, message.sent_at);
            if !matches!(message.role, HistoryRole::Tool { .. })
                && (is_sensitive(&message.text) || is_context_text(&message.text))
            {
                preview.exchange = None;
            }
            preview.text.push_str(display_field(&message.text));
            preview.text.push_str("\n\n");
            for attachment in &message.attachments {
                match attachment {
                    HistoryAttachment::Text { name, content } => {
                        preview.add_attachment(name, content)
                    }
                    HistoryAttachment::Png(source) => {
                        preview.add_media("image/png", source.clone())
                    }
                }
            }
        }
        if let Some(plan) = &thread.work_plan {
            preview.heading("##", ui::t("Plan"), None);
            preview
                .text
                .push_str(&format!("{}\n\n", display_field(&plan.objective)));
            for (index, step) in plan.steps.iter().enumerate() {
                let step = display_field(step);
                preview.text.push_str(&format!("{}. {step}\n", index + 1));
                if let Some(progress) = plan.progress.get(index) {
                    if !progress.dependencies.is_empty() {
                        let steps = progress
                            .dependencies
                            .iter()
                            .map(|index| index.saturating_add(1))
                            .join(", ");
                        preview
                            .text
                            .push_str(&format!("   {} · {steps}\n", ui::t("Depends on")));
                    }
                    for attempt in &progress.attempts {
                        let status = match attempt.state.as_str() {
                            "Blocked" => ui::t("Blocked"),
                            "Ready" => ui::t("Ready"),
                            "Review" => ui::t("Review"),
                            "Failed" => ui::t("Failed"),
                            "Verified" => ui::t("Verified by you"),
                            _ => ui::t("Unknown"),
                        };
                        preview.text.push_str(&format!("   - {status}\n"));
                        if let Some(evidence) = &attempt.evidence {
                            let evidence = display_field(evidence);
                            preview
                                .text
                                .push_str(&format!("     {} · {evidence}\n", ui::t("Evidence")));
                        }
                    }
                    if let Some(remaining) = &progress.remaining {
                        let remaining = display_field(remaining);
                        preview
                            .text
                            .push_str(&format!("   {} · {remaining}\n", ui::t("Remaining")));
                    }
                }
            }
            preview.text.push('\n');
        }
        if let Some(blocks) = &thread.draft_prompt {
            preview.add_draft(blocks);
        }
        preview
    }

    fn add_attachment(&mut self, name: &str, content: &str) {
        let title = if name.is_empty() {
            ui::t("Attachments").to_string()
        } else {
            format!("{} · {name}", ui::t("Attachments"))
        };
        self.heading("###", &title, None);
        self.text.push_str(display_field(content));
        self.text.push_str("\n\n");
    }

    fn add_media(&mut self, mime: &str, source: SharedString) {
        if is_sensitive(mime) || is_sensitive(&source) {
            self.text.push_str(ui::t("Sensitive content hidden"));
            self.text.push_str("\n\n");
            return;
        }
        self.media.push((mime.to_string(), source));
        self.text.push_str(&format!(
            "[{} {} · {mime}]\n\n",
            ui::t("Attachments"),
            self.media.len()
        ));
    }

    fn add_draft(&mut self, blocks: &[acp_v2::ContentBlock]) {
        if blocks.is_empty() {
            return;
        }
        let heading = ui::t("Original draft");
        self.heading("##", &format!("{heading} {}", self.drafts.len() + 1), None);
        let mut fragments = Vec::new();
        let mut displayed = String::new();
        let blocks = crate::message_editor::MessageEditor::without_editor_context(blocks);
        for block in &blocks {
            if let acp_v2::ContentBlock::Text(block) = block
                && visible_handoff_text(block)
            {
                displayed.push_str(&block.text);
                fragments.push(block.text.clone());
            }
        }
        self.text.push_str(display_field(&displayed));
        self.text.push_str("\n\n");
        for block in blocks {
            let annotations = match &block {
                acp_v2::ContentBlock::Text(_) => continue,
                acp_v2::ContentBlock::ResourceLink(link) => link.annotations.as_ref(),
                acp_v2::ContentBlock::Resource(embedded) => embedded.annotations.as_ref(),
                acp_v2::ContentBlock::Image(image) => image.annotations.as_ref(),
                acp_v2::ContentBlock::Audio(audio) => audio.annotations.as_ref(),
                _ => continue,
            };
            if annotations
                .and_then(|annotations| annotations.audience.as_ref())
                .is_some_and(|audience| !audience.contains(&acp_v2::Role::User))
            {
                continue;
            }
            match block {
                acp_v2::ContentBlock::ResourceLink(link) => {
                    self.add_attachment(&link.name, &link.uri)
                }
                acp_v2::ContentBlock::Resource(embedded) => match embedded.resource {
                    acp_v2::EmbeddedResourceResource::TextResourceContents(resource) => {
                        self.add_attachment(&resource.uri, &resource.text)
                    }
                    acp_v2::EmbeddedResourceResource::BlobResourceContents(resource) => self
                        .add_media(
                            resource
                                .mime_type
                                .as_ref()
                                .map(|mime| mime.0.as_ref())
                                .unwrap_or("application/octet-stream"),
                            resource.blob.into(),
                        ),
                    _ => {}
                },
                acp_v2::ContentBlock::Image(image) => {
                    self.add_media(&image.mime_type.0, image.data.into())
                }
                acp_v2::ContentBlock::Audio(audio) => {
                    self.add_media(&audio.mime_type.0, audio.data.into())
                }
                _ => {}
            }
        }
        self.drafts
            .push(ide_ai::history::draft_handoff_text(fragments));
    }

    fn markdown(&self) -> String {
        // The preview shows compact labels. Only an explicit export includes
        // binary payloads, and never fetches a file or an external URL.
        let mut text = self.markdown_text();
        for (index, (mime, data)) in self.media.iter().enumerate() {
            let number = index + 1;
            text.push_str(&format!(
                "### {} {number} · {mime}\n\n",
                ui::t("Attachments")
            ));
            if data
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"+/=".contains(&byte))
            {
                if matches!(
                    mime.as_str(),
                    "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                ) {
                    text.push_str(&format!("![{number}](data:{mime};base64,{data})\n\n"));
                } else {
                    text.push_str(&format!("```base64\n{data}\n```\n\n"));
                }
            } else {
                text.push_str(ui::t("Image unavailable"));
            }
        }
        text
    }
}

impl Agent {
    pub fn legacy_history_text(thread: &DbThread) -> String {
        HistoryPreview::from_thread(thread).text
    }
}

impl AgentPanel {
    #[cfg(any(test, feature = "test-support"))]
    pub fn finish_fixture_search(&self, window: &mut Window, cx: &mut Context<Self>) -> Result<()> {
        let dialog = self
            .workspace
            .upgrade()
            .context("workspace")?
            .read(cx)
            .active_modal::<HistoryDialog>(cx)
            .context("read-only preview")?;
        let search = dialog
            .read(cx)
            .search_bar
            .clone()
            .context("history search")?;
        search.update(cx, |search, cx| {
            anyhow::ensure!(
                search.query(cx) == "幂等键" && search.match_exists(window, cx),
                "history search lost the query"
            );
            search.toggle(&DeployBufferSearch::find(), window, cx);
            Ok(())
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn preview_history_fixture(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let saved = serde_json::json!({
            "version":"0.3.0","title":"订单接口的超时重试","updated_at":"2026-11-18T09:15:00Z",
            "messages":[
                {"User":{"content":[{"Text":"订单创建失败后，客户端应该如何重试？"}]}},
                {"Agent":{"content":[{"Text":"复用首次请求的幂等键。超时后先查询原订单，再决定是否重试。"}],
                    "tool_results":{"check":{"tool_name":"Maven","content":{"Text":"OrderServiceTest · 4 tests passed"}}}}}
            ],
            "work_plan":{"objective":"验证重试不会重复下单","steps":["核对已有测试","补充超时场景"],"progress":[
                {"attempts":[{"state":"Verified","evidence":"四项测试通过"}]},
                {"dependencies":[0],"attempts":[{"state":"Running"}]}
            ]},
            "draft_prompt":[{"type":"text","text":"请补一条响应丢失后，使用相同幂等键重试的测试。"}]
        });
        let thread = DbThread::from_json(&serde_json::to_vec(&saved)?)?;
        let session = acp_v2::SessionId::new("fixture-legacy-orders");
        let paths = self.project.read(cx).default_path_list(cx);
        let metadata = ThreadMetadata {
            thread_id: ThreadId::new(),
            session_id: Some(session.clone()),
            agent_id: Agent::LegacyHistory.id(),
            title: Some(thread.title.clone()),
            title_override: None,
            updated_at: thread.updated_at,
            created_at: None,
            interacted_at: None,
            worktree_paths: project::WorktreePaths::from_folder_paths(&paths),
            remote_connection: None,
            archived: true,
        };
        let seed = self.thread_store.update(cx, |store, cx| {
            store.seed_for_test(session, thread, paths, cx)
        });
        let index = ThreadMetadataStore::global(cx);
        let ready = index.read(cx).reload_task();
        cx.spawn_in(window, async move |this, cx| {
            seed.await?;
            ready.await;
            index.update(cx, |store, cx| store.save(metadata.clone(), cx));
            this.update_in(cx, |panel, window, cx| {
                panel.read_legacy_history(metadata, window, cx)
            })
        })
        .detach_and_log_err(cx);
        Ok(())
    }

    pub(super) fn metadata_matches_project(&self, metadata: &ThreadMetadata, cx: &App) -> bool {
        let project = self.project.read(cx);
        metadata.matches_remote_connection(project.remote_connection_options(cx))
            && metadata.folder_paths().paths() == project.default_path_list(cx).paths()
            && (metadata.agent_id != *ide_ai::LEGACY_AGENT_ID
                || ThreadMetadataStore::global(cx)
                    .read(cx)
                    .may_share_legacy(metadata))
    }

    fn may_preview_history(&self, metadata: &ThreadMetadata, from_archive: bool, cx: &App) -> bool {
        let project = self.project.read(cx);
        metadata.agent_id == *ide_ai::LEGACY_AGENT_ID
            && !project.is_via_collab()
            && !project.is_shared()
            && metadata.matches_remote_connection(project.remote_connection_options(cx))
            && (metadata.folder_paths().is_empty()
                || metadata.folder_paths().paths() == project.default_path_list(cx).paths()
                || (from_archive && project.is_local() && metadata.remote_connection.is_none()))
            && ThreadMetadataStore::global(cx)
                .read(cx)
                .entry(metadata.thread_id)
                == Some(metadata)
    }

    pub(super) fn read_legacy_history(
        &self,
        metadata: ThreadMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_history_preview(metadata, false, window, cx);
    }

    pub(crate) fn preview_archived_history(
        &self,
        metadata: ThreadMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_history_preview(metadata, true, window, cx);
    }

    fn load_history_preview(
        &self,
        metadata: ThreadMetadata,
        from_archive: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        let missing = ui::t("No matching local history was found for this project.");
        if !self.may_preview_history(&metadata, from_archive, cx) {
            Self::show_deferred_toast(&workspace, missing, cx);
            return;
        }
        let store = self.thread_store.clone();
        let ready = store.read(cx).reload_task();
        cx.spawn_in(window, async move |this, cx| {
            ready.await;
            let mut parent = None;
            let mut children = Vec::new();
            let thread = if let Some(id) = &metadata.session_id {
                let load = store.update(cx, |store, cx| {
                    let entry = store.thread_from_session_id(id)?;
                    if &entry.folder_paths != metadata.folder_paths() {
                        return None;
                    }
                    parent = entry.parent_session_id.clone();
                    children = store
                        .entries()
                        .filter(|candidate| {
                            candidate.parent_session_id.as_ref() == Some(id)
                                && &candidate.folder_paths == metadata.folder_paths()
                        })
                        .map(|candidate| candidate.title)
                        .collect();
                    Some(store.load_thread(id.clone(), cx))
                });
                match load {
                    Some(task) => task.await,
                    None => Err(anyhow!(missing)),
                }
            } else {
                Ok(None)
            };
            this.update_in(cx, |panel, window, cx| {
                if !panel.may_preview_history(&metadata, from_archive, cx) {
                    Self::show_deferred_toast(&panel.workspace, missing, cx);
                    return;
                }
                let draft = crate::draft_prompt_store::read_checked(metadata.thread_id, cx);
                let mut preview = match &thread {
                    Ok(Some(thread)) => HistoryPreview::from_thread(thread),
                    _ => HistoryPreview::default(),
                };
                if metadata.session_id.is_some() && !matches!(&thread, Ok(Some(_))) {
                    preview.text.push_str(ui::t(
                        "Could not read the saved history. The original was kept.",
                    ));
                    preview.text.push_str("\n\n");
                }
                match draft {
                    Ok(Some(blocks)) => {
                        if thread
                            .as_ref()
                            .ok()
                            .and_then(Option::as_ref)
                            .and_then(|value| value.draft_prompt.as_ref())
                            != Some(&blocks)
                        {
                            preview.add_draft(&blocks);
                        }
                    }
                    Err(_) => preview.text.push_str(ui::t(
                        "Could not read the saved draft. The original was kept.",
                    )),
                    Ok(None) => {}
                }
                if preview.text.is_empty() && metadata.session_id.is_none() {
                    Self::show_deferred_toast(&panel.workspace, missing, cx);
                    return;
                }
                let title = metadata.display_title();
                let title = display_field(&title);
                let paths = metadata
                    .folder_paths()
                    .ordered_paths()
                    .map(|path| path.display())
                    .join(" · ");
                let mut header = format!("# {title}\n\n{}", metadata.updated_at.to_rfc3339());
                if !paths.is_empty() {
                    header.push_str(&format!(" · {}", display_field(&paths)));
                }
                header.push_str("\n\n");
                preview.header = header;
                if let Some(parent) = parent.or_else(|| {
                    thread
                        .ok()
                        .flatten()
                        .and_then(|thread| thread.parent_session_id)
                }) {
                    preview.relations.push_str(&format!(
                        "{} · {}\n\n",
                        ui::t("Parent session"),
                        display_field(&parent.0)
                    ));
                }
                if !children.is_empty() {
                    preview.relations.push_str(&format!(
                        "{} · {}\n\n",
                        ui::t("Subagents"),
                        children.iter().map(|name| display_field(name)).join(" · ")
                    ));
                }
                panel.show_history_preview(metadata, from_archive, preview, window, cx);
            })
            .log_err();
        })
        .detach();
    }

    fn show_history_preview(
        &self,
        metadata: ThreadMetadata,
        from_archive: bool,
        mut preview: HistoryPreview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = cx.weak_entity();
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            let Some(panel_handle) = panel.upgrade() else {
                return;
            };
            if !panel_handle
                .read(cx)
                .may_preview_history(&metadata, from_archive, cx)
            {
                return;
            }
            let preview_only = !panel_handle
                .read(cx)
                .metadata_matches_project(&metadata, cx);
            if preview_only {
                // The archive can show a local transcript after its worktree
                // was removed. A different project must not inherit its draft.
                preview.exchange = None;
                preview.drafts.clear();
            }
            workspace
                .update(cx, |workspace, cx| {
                    workspace.toggle_modal(window, cx, |window, cx| {
                        let editor = cx.new(|cx| {
                            let mut editor = Editor::multi_line(window, cx);
                            editor.set_show_gutter(false, cx);
                            editor.set_show_wrap_guides(false, cx);
                            editor.set_soft_wrap();
                            editor.set_show_indent_guides(false, cx);
                            editor.set_text_style_refinement(gpui::TextStyleRefinement {
                                font_family: Some(
                                    ThemeSettings::get_global(cx).ui_font.family.clone(),
                                ),
                                font_size: Some(rems(0.925).into()),
                                ..Default::default()
                            });
                            let (text, labels) = preview.display_text();
                            editor.set_text(text, window, cx);
                            let snapshot = editor.buffer().read(cx).snapshot(cx);
                            let ranges = labels
                                .into_iter()
                                .map(|range| {
                                    snapshot.anchor_after(editor::MultiBufferOffset(range.start))
                                        ..snapshot
                                            .anchor_before(editor::MultiBufferOffset(range.end))
                                })
                                .collect();
                            editor.highlight_text(
                                editor::HighlightKey::MarkdownStrong,
                                ranges,
                                gpui::HighlightStyle {
                                    font_weight: Some(gpui::FontWeight::SEMIBOLD),
                                    color: Some(Color::Accent.color(cx)),
                                    ..Default::default()
                                },
                                cx,
                            );
                            editor.set_read_only(true);
                            editor
                        });
                        HistoryDialog {
                            panel,
                            metadata,
                            preview_only,
                            search_bar: None,
                            editor,
                            preview: Arc::new(preview),
                            error: None,
                        }
                    });
                })
                .log_err();
        });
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
            workspace
                .update(cx, |workspace, cx| {
                    let title = format!(
                        "{} · {}",
                        display_field(&title),
                        ui::t("Legacy session · Read-only")
                    );
                    crate::ui::open_read_only_markdown_buffer(workspace, title, text, window, cx);
                })
                .log_err();
        });
    }
}

struct HistoryDialog {
    panel: WeakEntity<AgentPanel>,
    metadata: ThreadMetadata,
    preview_only: bool,
    search_bar: Option<Entity<BufferSearchBar>>,
    editor: Entity<Editor>,
    preview: Arc<HistoryPreview>,
    error: Option<&'static str>,
}

impl ModalView for HistoryDialog {}
impl EventEmitter<DismissEvent> for HistoryDialog {}
impl Focusable for HistoryDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl HistoryDialog {
    fn find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let search = self.search_bar.get_or_insert_with(|| {
            let search = cx.new(|cx| BufferSearchBar::new(None, window, cx));
            cx.observe(&search, |_, _, cx| cx.notify()).detach();
            search
        });
        search.update(cx, |search, cx| {
            search.set_active_pane_item(Some(&self.editor), window, cx);
            search.deploy(&DeployBufferSearch::find(), None, window, cx);
        });
        cx.notify();
    }

    fn with_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        callback: impl FnOnce(&mut AgentPanel, &mut Window, &mut Context<AgentPanel>) + 'static,
    ) {
        let Some(panel) = self.panel.upgrade() else {
            return;
        };
        let preview_only = self.preview_only;
        if !panel
            .read(cx)
            .may_preview_history(&self.metadata, preview_only, cx)
            || (!preview_only && !panel.read(cx).metadata_matches_project(&self.metadata, cx))
        {
            self.error = Some(ui::t("History changed. Reopen this session."));
            cx.notify();
            return;
        }
        cx.emit(DismissEvent);
        let metadata = self.metadata.clone();
        window.defer(cx, move |window, cx| {
            panel.update(cx, |panel, cx| {
                if panel.may_preview_history(&metadata, preview_only, cx)
                    && (preview_only || panel.metadata_matches_project(&metadata, cx))
                {
                    callback(panel, window, cx);
                }
            });
        });
    }

    fn export(&mut self, cx: &mut Context<Self>) {
        let destination = cx.prompt_for_new_path(
            &std::env::home_dir().unwrap_or_default(),
            Some("history.md"),
        );
        let preview = self.preview.clone();
        cx.spawn(async move |this, cx| {
            let result = async {
                if let Some(path) = destination.await?? {
                    cx.background_spawn(async move {
                        use std::io::Write as _;
                        std::fs::File::create_new(path)?.write_all(preview.markdown().as_bytes())
                    })
                    .await?;
                }
                anyhow::Ok(())
            }
            .await;
            if result.is_err() {
                this.update(cx, |dialog, cx| {
                    dialog.error = Some(ui::t("Failed to save"));
                    cx.notify();
                })
                .log_err();
            }
        })
        .detach();
    }
}

impl Render for HistoryDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let folders = self
            .metadata
            .folder_paths()
            .ordered_paths()
            .filter_map(|path| path.file_name())
            .map(|name| name.to_string_lossy())
            .join(" · ");
        let updated = self.metadata.updated_at.with_timezone(&chrono::Local);
        let mut detail = format!(
            "{} · {}",
            ui::t("Legacy session · Read-only"),
            updated.format("%Y-%m-%d %H:%M")
        );
        if !folders.is_empty() {
            detail.push_str(&format!(" · {}", display_field(&folders)));
        }
        let mut actions = h_flex()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .flex_wrap()
            .gap_1()
            .justify_end()
            .child(div().debug_selector(|| "copy-legacy-history".into()).child(
                Button::new("copy-history", ui::t("Copy")).on_click(cx.listener(
                    |this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(
                            this.preview.markdown_text(),
                        ));
                    },
                )),
            ))
            .child(
                div()
                    .debug_selector(|| "export-legacy-history".into())
                    .child(
                        Button::new("export-history", ui::t("Export Markdown…"))
                            .on_click(cx.listener(|this, _, _, cx| this.export(cx))),
                    ),
            )
            .child(
                div()
                    .debug_selector(|| "open-legacy-markdown".into())
                    .child(
                        Button::new("open-history", ui::t("Open as Markdown")).on_click(
                            cx.listener(|this, _, window, cx| {
                                let title = this.metadata.display_title();
                                let preview = this.preview.clone();
                                this.with_panel(window, cx, move |panel, window, cx| {
                                    panel.open_history_buffer(
                                        title,
                                        preview.markdown_text(),
                                        window,
                                        cx,
                                    )
                                });
                            }),
                        ),
                    ),
            );
        if let Some(exchange) = &self.preview.exchange {
            let exchange = exchange.clone();
            actions = actions.child(
                div()
                    .debug_selector(|| "handoff-legacy-exchange".into())
                    .child(
                        Button::new("handoff-history", ui::t("Create handoff draft")).on_click(
                            cx.listener(move |this, _, window, cx| {
                                let text = exchange.clone();
                                this.with_panel(window, cx, move |panel, window, cx| {
                                    panel.handoff_legacy(text, window, cx)
                                });
                            }),
                        ),
                    ),
            );
        }
        for (index, draft) in self.preview.drafts.iter().enumerate() {
            if draft.trim().is_empty() {
                continue;
            }
            let label = if self.preview.drafts.len() > 1 {
                format!("{} {}", ui::t("Hand off draft"), index + 1)
            } else {
                ui::t("Hand off draft").to_string()
            };
            let draft = draft.clone();
            actions = actions.child(
                div()
                    .debug_selector(move || format!("handoff-legacy-draft-{index}"))
                    .child(
                        Button::new(("handoff-draft", index), label)
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let text = draft.clone();
                                this.with_panel(window, cx, move |panel, window, cx| {
                                    panel.handoff_legacy(text, window, cx)
                                });
                            })),
                    ),
            );
        }
        v_flex()
            .debug_selector(|| "legacy-history-preview".into())
            .elevation_3(cx)
            .w(rems(50.))
            .max_w(relative(0.92))
            .max_h(window.viewport_size().height * 0.78)
            .p_3()
            .gap_2()
            .key_context("LegacyHistoryDialog")
            .on_action(
                cx.listener(|this, _: &DeployBufferSearch, window, cx| this.find(window, cx)),
            )
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .flex_shrink_0()
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .child(
                                Label::new(
                                    display_field(&self.metadata.display_title()).to_owned(),
                                )
                                .weight(gpui::FontWeight::SEMIBOLD)
                                .truncate(),
                            )
                            .child(
                                Label::new(detail)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            ),
                    )
                    .child(
                        div().debug_selector(|| "find-legacy-history".into()).child(
                            IconButton::new("find-history", IconName::MagnifyingGlass)
                                .tooltip(Tooltip::text(ui::t("Find")))
                                .on_click(cx.listener(|this, _, window, cx| this.find(window, cx))),
                        ),
                    )
                    .child(
                        div()
                            .debug_selector(|| "close-legacy-history".into())
                            .child(
                                IconButton::new("close-history", IconName::Close)
                                    .tooltip(Tooltip::text(ui::t("Close")))
                                    .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                            ),
                    ),
            )
            .when_some(
                self.search_bar
                    .as_ref()
                    .filter(|bar| !bar.read(cx).is_dismissed()),
                |dialog, bar| {
                    dialog.child(v_flex().group("toolbar").flex_shrink_0().child(bar.clone()))
                },
            )
            .child(
                div()
                    .w_full()
                    .min_h_0()
                    .px_2()
                    .py_2()
                    .h(window.viewport_size().height * 0.50)
                    .rounded_md()
                    .overflow_hidden()
                    .bg(cx.theme().colors().editor_background)
                    .child(self.editor.clone()),
            )
            .when_some(self.error, |dialog, error| {
                dialog.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
            })
            .child(actions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use serde_json::json;

    fn fixture() -> DbThread {
        let data = json!({
            "version":"0.3.0", "title":"Old title", "updated_at":"2025-01-01T00:00:00Z",
            "messages":[
                {"User":{"content":[{"Text":"Old question"}]}},
                {"User":{"content":[{"Text":"Latest question"},{"Image":{"source":"aW1hZ2U="}},{"Mention":{"uri":{"File":{"abs_path":"/main.rs"}},"content":"attachment body"}}]}},
                {"Agent":{"content":[{"Thinking":{"text":"hidden thinking"}},{"Text":"Visible answer"},{"RedactedThinking":"hidden payload"}],
                    "tool_results":{"tool":{"tool_name":"check","content":{"Text":"test result"},"output":"hidden output"}}}}
            ],
            "draft_prompt":[{"type":"text","text":"embedded draft"}],
            "work_plan":{"objective":"Goal","steps":["one","two"],"progress":[
                {"dependencies":[],"attempts":[{"state":"Verified","evidence":"checked locally"}]},
                {"dependencies":[0],"attempts":[{"state":"Running"}],"remaining":"check next"}
            ]},
            "sandbox_grants":{"unsandboxed":true}
        });
        DbThread::from_json(&serde_json::to_vec(&data).expect("encode")).expect("history")
    }

    #[test]
    fn preview_keeps_user_markdown_and_styles_only_generated_headings() {
        let mut preview = HistoryPreview::default();
        preview.heading("##", "Sender", None);
        preview
            .text
            .push_str("## User heading\r\n\r\n```\r\n# code\r\n```\r\n");
        preview.heading("###", "Attachment", None);
        let (text, ranges) = preview.display_text();
        assert!(text.starts_with("Sender\n## User heading\n"));
        assert!(text.contains("\n# code\n"));
        assert_eq!(
            ranges
                .iter()
                .map(|range| text.get(range.clone()))
                .collect::<Vec<_>>(),
            [Some("Sender"), Some("Attachment")]
        );
        assert!(
            preview
                .markdown()
                .starts_with("## Sender\n\n## User heading")
        );
    }

    #[test]
    fn only_the_selected_exchange_or_draft_is_handed_off() {
        let thread = fixture();
        let mut preview = HistoryPreview::from_thread(&thread);
        preview.add_draft(&[
            acp_v2::ContentBlock::Text(acp_v2::TextContent::new("sidebar draft")),
            acp_v2::ContentBlock::Text(
                acp_v2::TextContent::new("hidden text").annotations(
                    acp_v2::Annotations::new().audience(vec![acp_v2::Role::Assistant]),
                ),
            ),
            acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new(
                "sample",
                "file:///sample.txt",
            )),
        ]);
        let exported = preview.markdown();
        for visible in [
            "Old question",
            "Latest question",
            "Visible answer",
            "test result",
            "attachment body",
            "embedded draft",
            "sidebar draft",
            "file:///sample.txt",
            "Goal",
            "checked locally",
            "check next",
            "data:image/png;base64,aW1hZ2U=",
        ] {
            assert!(exported.contains(visible), "{visible}");
        }
        for private in ["hidden", "sandbox_grants", "unsandboxed", "Running"] {
            assert!(!exported.contains(private), "{private}");
        }
        assert_eq!(
            thread.handoff_text(),
            "Old question\n\nLatest question\n\nVisible answer"
        );
        assert_eq!(
            preview.exchange,
            Some(format!(
                "{}\nLatest question\n\n{}\nVisible answer",
                ui::t("Task"),
                ui::t("Previous response")
            ))
        );
        assert_eq!(preview.drafts, ["embedded draft", "sidebar draft"]);
    }

    #[test]
    fn preview_clipboard_export_and_handoff_keep_private_fields_out() {
        let saved = json!({
            "version":"0.3.0", "title":"password=private-title", "updated_at":"2025-01-01T00:00:00Z",
            "messages":[
                {"User":{"content":[{"Text":"Question"},{"Text":"[Editor cursor, unsaved v12 · sample.rs]\neditor snapshot"},
                    {"Text":"<skill_content name=\"demo\">sample skill</skill_content>"},
                    {"Text":"[local](file:///sample.log)"},
                    {"Mention":{"uri":{"File":{"abs_path":"/notes"}},"content":"password=private-file"}}]}},
                {"Agent":{"content":[{"Text":"Visible answer"}],"tool_results":{"t":{"tool_name":"read", "content":{"Text":"token=private-tool"}}}}},
                {"Agent":{"content":[{"Text":"pass"},{"Text":"word=private-answer"}]}}
            ],
            "work_plan":{"objective":"Goal","steps":["one"],"progress":[{"attempts":[{"state":"Verified","evidence":"secret=private-proof"}]}]},
            "draft_prompt":[{"type":"text","text":"pass"},{"type":"text","text":"word=private-draft"}]
        });
        let thread =
            DbThread::from_json(&serde_json::to_vec(&saved).expect("json")).expect("record");
        let mut preview = HistoryPreview::from_thread(&thread);
        preview.add_draft(&[
            acp_v2::ContentBlock::Text(acp_v2::TextContent::new("Draft text")),
            acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                "[Editor selection, saved v1 · x]\neditor snapshot",
            )),
            acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new(
                "attachment",
                "https://example.test/data?signature=private-query",
            )),
        ]);
        assert_eq!(preview.drafts, ["", "Draft text"]);
        assert!(preview.exchange.is_none());
        for view in [
            preview.display_text().0,
            preview.markdown_text(),
            preview.markdown(),
            Agent::legacy_history_text(&thread),
        ] {
            assert!(!view.contains("private-"));
            assert!(view.contains(ui::t("Sensitive content hidden")));
            assert!(
                view.contains("Visible answer")
                    && view.contains("editor snapshot")
                    && view.contains("sample skill")
            );
        }
        assert_eq!(
            display_field(&thread.title),
            ui::t("Sensitive content hidden")
        );
    }

    #[gpui::test]
    async fn matching_folder_is_not_authority_to_share_remote_or_ambiguous_history(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = crate::agent_panel::tests::setup_workspace_panel(cx).await;
        crate::agent_panel::tests::trust_fixture(&mut cx);
        let project = workspace.read_with(&cx, |workspace, _| workspace.project().clone());
        let paths = project.read_with(&cx, |project, cx| project.default_path_list(cx));
        let history = cx.update(|_, cx| ThreadStore::global(cx));
        for (source, remote, duplicate) in [
            ("local", false, false),
            ("remote", true, false),
            ("ambiguous", false, true),
        ] {
            let id = acp_v2::SessionId::new(source);
            history
                .update(&mut cx, |history, cx| {
                    history.seed_for_test(id.clone(), fixture(), paths.clone(), cx)
                })
                .await
                .expect("history");
            let metadata = ThreadMetadata {
                thread_id: ThreadId::new(),
                session_id: Some(id.clone()),
                agent_id: Agent::LegacyHistory.id(),
                title: Some("local".into()),
                title_override: None,
                updated_at: Utc::now(),
                created_at: None,
                interacted_at: None,
                worktree_paths: project::WorktreePaths::from_folder_paths(&paths),
                remote_connection: remote.then_some(remote::RemoteConnectionOptions::Mock(
                    remote::MockConnectionOptions { id: 1 },
                )),
                archived: false,
            };
            cx.update(|_, cx| {
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    store.save(metadata.clone(), cx);
                    if duplicate {
                        store.save(
                            ThreadMetadata {
                                thread_id: ThreadId::new(),
                                ..metadata.clone()
                            },
                            cx,
                        );
                    }
                });
                assert_eq!(
                    crate::message_editor::context::check_history_origin(&project, &id, cx).is_ok(),
                    !remote && !duplicate,
                    "{source}"
                );
                assert_eq!(
                    panel.read(cx).metadata_matches_project(&metadata, cx),
                    !remote && !duplicate,
                    "{source}"
                );
                assert_eq!(
                    panel.read(cx).may_preview_history(&metadata, false, cx),
                    !remote,
                    "{source}"
                );
            });
        }
    }

    #[gpui::test]
    async fn preview_preserves_both_original_drafts_and_never_connects(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = crate::agent_panel::tests::setup_workspace_panel(cx).await;
        crate::agent_panel::tests::trust_fixture(&mut cx);
        let thread_id = ThreadId::new();
        let session_id = acp_v2::SessionId::new("history-session");
        let paths = panel.read_with(&cx, |panel, cx| {
            panel.project.read(cx).default_path_list(cx)
        });
        let metadata = ThreadMetadata {
            thread_id,
            session_id: Some(session_id.clone()),
            agent_id: Agent::LegacyHistory.id(),
            title: Some("Original".into()),
            title_override: None,
            updated_at: Utc::now(),
            created_at: None,
            interacted_at: None,
            worktree_paths: project::WorktreePaths::from_folder_paths(&paths),
            remote_connection: None,
            archived: true,
        };
        let sidebar = vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            "sidebar draft",
        ))];
        let history = cx.update(|_, cx| ThreadStore::global(cx));
        history
            .update(&mut cx, |store, cx| {
                store.seed_for_test(session_id, fixture(), paths, cx)
            })
            .await
            .expect("fixture");
        cx.update(|_, cx| crate::draft_prompt_store::write(thread_id, &sidebar, cx))
            .await
            .expect("draft");
        panel.update_in(&mut cx, |panel, window, cx| {
            ThreadMetadataStore::global(cx)
                .update(cx, |store, cx| store.save(metadata.clone(), cx));
            panel.load_agent_thread(
                Agent::LegacyHistory,
                thread_id,
                None,
                None,
                true,
                AgentThreadSource::Sidebar,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let dialog = workspace
            .read_with(&cx, |workspace, cx| {
                workspace.active_modal::<HistoryDialog>(cx)
            })
            .expect("read-only dialog");
        let find = cx
            .debug_bounds("find-legacy-history")
            .expect("find")
            .center();
        cx.simulate_click(find, Default::default());
        cx.run_until_parked();
        let search = dialog
            .read_with(&cx, |dialog, _| dialog.search_bar.clone())
            .expect("search");
        cx.simulate_input("Visible answer");
        cx.run_until_parked();
        search.update_in(&mut cx, |search, window, cx| {
            assert_eq!(search.query(cx), "Visible answer");
            assert!(search.match_exists(window, cx));
            search.toggle(&DeployBufferSearch::find(), window, cx);
        });
        cx.run_until_parked();
        let copy = cx
            .debug_bounds("copy-legacy-history")
            .expect("copy")
            .center();
        cx.simulate_click(copy, Default::default());
        cx.run_until_parked();
        let copied = cx
            .update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
            .expect("preview");
        assert!(copied.contains("Visible answer") && !copied.contains("hidden"));
        let directory = tempfile::tempdir().expect("export directory");
        let target = directory.path().join("history.md");
        let export = cx
            .debug_bounds("export-legacy-history")
            .expect("export")
            .center();
        cx.simulate_click(export, Default::default());
        cx.run_until_parked();
        assert!(cx.did_prompt_for_new_path());
        cx.simulate_new_path_selection(|_| Some(target.clone()));
        cx.run_until_parked();
        let exported = std::fs::read_to_string(&target).expect("export");
        assert!(
            exported.contains("data:image/png;base64,aW1hZ2U=") && !exported.contains("hidden")
        );
        std::fs::write(&target, "another file").expect("existing destination");
        cx.simulate_click(export, Default::default());
        cx.run_until_parked();
        cx.simulate_new_path_selection(|_| Some(target.clone()));
        cx.run_until_parked();
        assert_eq!(
            std::fs::read_to_string(&target).expect("still there"),
            "another file"
        );
        dialog.read_with(&cx, |dialog, cx| {
            assert!(dialog.editor.read(cx).read_only(cx));
            assert_eq!(dialog.preview.drafts, ["embedded draft", "sidebar draft"]);
            assert_eq!(
                crate::draft_prompt_store::read(thread_id, cx),
                Some(sidebar.clone())
            );
            assert_eq!(
                ThreadMetadataStore::global(cx).read(cx).entry(thread_id),
                Some(&metadata)
            );
        });
        let handoff = cx
            .debug_bounds("handoff-legacy-draft-1")
            .expect("sidebar draft")
            .center();
        cx.simulate_click(handoff, Default::default());
        cx.run_until_parked();
        cx.simulate_prompt_answer("Codex");
        cx.run_until_parked();
        let recipient = Agent::NativeRuntime(NativeProvider::Codex);
        let editor = panel.read_with(&cx, |panel, cx| {
            let draft = panel
                .active_conversation_view()
                .expect("local draft")
                .read(cx);
            assert_eq!(draft.agent_key(), &recipient);
            assert!(draft.root_thread(cx).is_none());
            let editor = draft.local_draft_editor().expect("draft editor");
            assert!(!editor.read(cx).editor().read(cx).read_only(cx));
            assert_eq!(editor.read(cx).text(cx), "sidebar draft");
            editor.clone()
        });
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("edited draft", window, cx)
        });
        cx.run_until_parked();
        panel.read_with(&cx, |panel, cx| {
            assert_eq!(editor.read(cx).text(cx), "edited draft");
            assert_eq!(
                crate::draft_prompt_store::read(thread_id, cx),
                Some(sidebar)
            );
            assert_eq!(
                ThreadMetadataStore::global(cx).read(cx).entry(thread_id),
                Some(&metadata)
            );
            assert!(panel.active_agent_thread(cx).is_none());
            let connections = panel.connection_store.read(cx);
            assert!(connections.entry(&Agent::LegacyHistory).is_none());
            assert!(connections.entry(&recipient).is_none());
        });
    }
}
