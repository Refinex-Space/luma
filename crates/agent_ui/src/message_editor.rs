mod attachments;
pub(crate) mod context;
mod enhancement;

pub(crate) use context::DraftRevision;
pub(crate) use enhancement::EnhancementDraft;

use crate::DEFAULT_THREAD_TITLE;
use crate::SendImmediately;
use crate::{
    ChatWithFollow,
    completion_provider::{
        AgentContextSelection, AvailableCommand, AvailableSkill, PromptCompletionProvider,
        PromptLocalCommand, SlashCommandCompletion,
    },
    mention_set::{Mention, MentionImage, MentionSet, insert_crease_for_mention},
};
use acp_thread::{AgentDescriptionFormat, MentionUri};
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::{Result, anyhow};
use base64::Engine as _;
use editor::{
    Addon, AnchorRangeExt, Editor, EditorElement, EditorEvent, EditorMode, EditorStyle, Inlay,
    MultiBuffer, MultiBufferOffset, MultiBufferSnapshot, ToOffset,
    actions::{Copy, Cut, Paste},
    code_context_menus::CodeContextMenu,
    display_map::{CreaseId, CreaseSnapshot},
    scroll::Autoscroll,
};
use futures::{
    FutureExt as _,
    future::{Shared, join_all},
};
use gpui::{
    AppContext, ClipboardEntry, ClipboardItem, Context, Entity, EventEmitter, FocusHandle,
    Focusable, Image, ImageFormat, KeyContext, SharedString, Subscription, Task, TaskExt,
    TextStyle, WeakEntity,
};
use ide_ai::ThreadStore;
use language::{Buffer, CodeLabel, language_settings::InlayHintKind};
use parking_lot::RwLock;
use project::AgentId;
use project::lsp_store::CompletionDocumentation;
use project::{
    Completion, CompletionIntent, InlayHint, InlayHintLabel, InlayId, Project, ProjectPath,
    Worktree,
};
use rope::Point;
use settings::Settings;
use std::{cmp::min, fmt::Write, ops::Range, rc::Rc, sync::Arc};
use text::LineEnding;
use theme_settings::ThemeSettings;
use ui::{ContextMenu, prelude::*};
use util::paths::PathStyle;
use util::{ResultExt, debug_panic};
use workspace::{CollaboratorId, Workspace};
use zed_actions::agent::{Chat, PasteRaw};

#[derive(Default)]
pub struct SessionCapabilities {
    description_format: AgentDescriptionFormat,
    prompt_capabilities: acp_v2::PromptCapabilities,
    available_commands: Vec<acp_v2::AvailableCommand>,
    available_skills: Vec<AvailableSkill>,
}

impl SessionCapabilities {
    pub fn new(
        description_format: AgentDescriptionFormat,
        prompt_capabilities: acp_v2::PromptCapabilities,
        available_commands: Vec<acp_v2::AvailableCommand>,
        available_skills: Vec<AvailableSkill>,
    ) -> Self {
        Self {
            description_format,
            prompt_capabilities,
            available_commands: slash_commands(available_commands),
            available_skills,
        }
    }

    pub fn from_acp_commands(
        prompt_capabilities: acp_v2::PromptCapabilities,
        available_commands: Vec<acp_v2::AvailableCommand>,
    ) -> Self {
        Self::new(
            AgentDescriptionFormat::PlainText,
            prompt_capabilities,
            available_commands,
            Vec::new(),
        )
    }

    pub fn prompt_capabilities(&self) -> &acp_v2::PromptCapabilities {
        &self.prompt_capabilities
    }

    pub fn supports_images(&self) -> bool {
        self.prompt_capabilities.image.is_some()
    }

    pub fn supports_embedded_context(&self) -> bool {
        self.prompt_capabilities.embedded_context.is_some()
    }

    pub fn available_commands(&self) -> &[acp_v2::AvailableCommand] {
        &self.available_commands
    }

    pub fn available_skills(&self) -> &[AvailableSkill] {
        &self.available_skills
    }

    pub fn has_slash_completions(&self) -> bool {
        !self.available_commands.is_empty() || !self.available_skills.is_empty()
    }

    pub(crate) fn claims_keyword(&self, keyword: &str) -> bool {
        self.available_commands
            .iter()
            .any(|command| command.name() == keyword)
            || self
                .available_skills
                .iter()
                .any(|skill| skill.name.as_ref() == keyword)
    }

    pub fn completion_commands(&self) -> Vec<AvailableCommand> {
        self.available_commands
            .iter()
            .map(|command| AvailableCommand {
                name: command.name().to_owned().into(),
                documentation: match self.description_format {
                    AgentDescriptionFormat::PlainText => {
                        CompletionDocumentation::MultiLinePlainText(command.description().into())
                    }
                    AgentDescriptionFormat::Markdown => {
                        CompletionDocumentation::NonInteractiveMarkdown(
                            command.description().into(),
                        )
                    }
                },
                requires_argument: matches!(
                    command_input(command),
                    Some(acp_v2::AvailableCommandInput::Text(_))
                ),
                category: acp_thread::command_category_from_meta(command.meta()),
                skill: command
                    .meta()
                    .and_then(|meta| meta.get("luma.dev/commandSource"))
                    .and_then(serde_json::Value::as_str)
                    == Some("skill"),
            })
            .collect()
    }

    pub fn completion_skills(&self) -> Vec<AvailableSkill> {
        self.available_skills.clone()
    }

    pub fn set_prompt_capabilities(&mut self, prompt_capabilities: acp_v2::PromptCapabilities) {
        self.prompt_capabilities = prompt_capabilities;
    }

    pub fn set_available_commands(&mut self, available_commands: Vec<acp_v2::AvailableCommand>) {
        self.available_commands = slash_commands(available_commands);
    }

    pub fn set_available_skills(&mut self, available_skills: Vec<AvailableSkill>) {
        self.available_skills = available_skills;
    }
}

pub type SharedSessionCapabilities = Arc<RwLock<SessionCapabilities>>;
type PendingPaste = Shared<Task<Result<(), String>>>;

pub(crate) struct QualityContext {
    pub buffer: Entity<Buffer>,
    pub uri: MentionUri,
    pub content: String,
    pub summary: String,
}

pub struct MessageEditor {
    pub(crate) in_transcript: bool,
    placeholder: SharedString,
    prediction: Option<SharedString>,
    typed_draft: Option<String>,
    attachments: attachments::AttachmentStrip,
    pending_paste: Option<PendingPaste>,
    paste_generation: usize,
    paste_edits: Vec<(DraftRevision, DraftRevision)>,
    context: context::EditorContext,
    project: WeakEntity<Project>,
    mention_set: Entity<MentionSet>,
    editor: Entity<Editor>,
    workspace: WeakEntity<Workspace>,
    session_capabilities: SharedSessionCapabilities,
    completion_provider: Rc<PromptCompletionProvider>,
    selected_command: Option<Arc<str>>,
    agent_id: AgentId,
    _subscriptions: Vec<Subscription>,
    _parse_slash_command_task: Task<()>,
}

#[derive(Clone, Debug)]
pub enum InputAttempt {
    Text(Arc<str>),
    Paste(ClipboardItem),
}

#[derive(Clone, Debug)]
pub enum MessageEditorEvent {
    Send,
    SendImmediately,
    Cancel,
    Focus,
    LostFocus,
    Edited,
    /// Emitted when the user opens slash-command autocomplete in this
    /// editor. Used by `ThreadView` to fire the global-skills scan
    /// trigger; see `ide_ai::observe_skills`.
    SlashAutocompleteOpened,
    /// Emitted when the user confirms a local slash command (scrolling,
    /// exporting, feedback) in this editor's completion popup. `ThreadView`
    /// handles it by running the corresponding action; see
    /// `handle_message_editor_event`.
    LocalCommandInvoked(PromptLocalCommand),
    InputAttempted {
        attempt: InputAttempt,
        cursor_offset: usize,
    },
}

impl EventEmitter<MessageEditorEvent> for MessageEditor {}

/// Each command type defines how its entries are invoked, and only `command` entries are
/// invoked as `/name`. ACP forbids showing any other type as a slash command, including
/// types Zed doesn't know. `AcpThread` keeps the complete list.
fn slash_commands(commands: Vec<acp_v2::AvailableCommand>) -> Vec<acp_v2::AvailableCommand> {
    commands
        .into_iter()
        .filter(|command| matches!(command, acp_v2::AvailableCommand::Command(_)))
        .collect()
}

fn command_input(command: &acp_v2::AvailableCommand) -> Option<&acp_v2::AvailableCommandInput> {
    match command {
        acp_v2::AvailableCommand::Command(command) => command.input.as_ref(),
        _ => None,
    }
}

const COMMAND_HINT_INLAY_ID: InlayId = InlayId::Hint(0);

fn insert_mention_for_project_path(
    project_path: &ProjectPath,
    editor: &Entity<Editor>,
    mention_set: &Entity<MentionSet>,
    project: &Entity<Project>,
    workspace: &Entity<Workspace>,
    supports_images: bool,
    window: &mut Window,
    cx: &mut App,
) -> Option<Task<()>> {
    let (file_name, mention_uri) = {
        let project = project.read(cx);
        let path_style = project.path_style(cx);
        let entry = project.entry_for_path(project_path, cx)?;
        let worktree = project.worktree_for_id(project_path.worktree_id, cx)?;
        let abs_path = worktree.read(cx).absolutize(&project_path.path);
        let (file_name, _) = crate::completion_provider::extract_file_name_and_directory(
            &project_path.path,
            worktree.read(cx).root_name(),
            path_style,
        );
        let mention_uri = if entry.is_dir() {
            MentionUri::Directory { abs_path }
        } else {
            MentionUri::File { abs_path }
        };
        (file_name, mention_uri)
    };

    let mention_text = mention_uri.as_link().to_string();
    let content_len = mention_text.len();

    let text_anchor = editor.update(cx, |editor, cx| {
        let buffer = editor.buffer().read(cx);
        let snapshot = buffer.snapshot(cx);
        let buffer_snapshot = snapshot.as_singleton()?;
        let text_anchor = snapshot
            .anchor_to_buffer_anchor(editor.selections.newest_anchor().start)?
            .0
            .bias_left(&buffer_snapshot);

        editor.insert(&mention_text, window, cx);
        editor.insert(" ", window, cx);

        Some(text_anchor)
    })?;

    Some(mention_set.update(cx, |mention_set, cx| {
        mention_set.confirm_mention_completion(
            file_name,
            text_anchor,
            content_len,
            mention_uri,
            None,
            supports_images,
            editor.clone(),
            workspace,
            window,
            cx,
        )
    }))
}

type ConfirmCallback = Arc<dyn Fn(CompletionIntent, &mut Window, &mut App) -> bool + Send + Sync>;

fn on_mention_confirmed(
    message_editor: WeakEntity<MessageEditor>,
    confirm: impl FnOnce(&MessageEditor, &mut Window, &mut Context<MessageEditor>)
    + Clone
    + Send
    + Sync
    + 'static,
) -> ConfirmCallback {
    Arc::new(move |_, window, cx| {
        let message_editor = message_editor.clone();
        let confirm = confirm.clone();
        window.defer(cx, move |window, cx| {
            if let Some(editor) = message_editor.upgrade() {
                editor.update(cx, |this, cx| confirm(this, window, cx));
            }
        });
        false
    })
}

fn completion_text_for_editor_selections(
    source_range: Range<text::Anchor>,
    message_editor: WeakEntity<MessageEditor>,
    editor_selections: Vec<(Entity<Buffer>, Range<text::Anchor>)>,
) -> (String, ConfirmCallback) {
    const EDITOR_PLACEHOLDER: &str = "selection ";

    let selections = editor_selections
        .into_iter()
        .enumerate()
        .map(|(ix, (buffer, range))| {
            (
                buffer,
                range,
                (EDITOR_PLACEHOLDER.len() * ix)..(EDITOR_PLACEHOLDER.len() * (ix + 1) - 1),
            )
        })
        .collect::<Vec<_>>();

    let new_text = EDITOR_PLACEHOLDER.repeat(selections.len());

    let callback = on_mention_confirmed(message_editor, move |this, window, cx| {
        if !selections.is_empty() {
            this.mention_set.update(cx, |store, cx| {
                store.confirm_mention_for_selection(
                    source_range,
                    selections,
                    this.editor.clone(),
                    this.workspace.clone(),
                    window,
                    cx,
                );
            });
        }
    });

    (new_text, callback)
}

fn completion_text_for_terminal_selections(
    source_range: Range<text::Anchor>,
    message_editor: WeakEntity<MessageEditor>,
    terminal_selections: Vec<String>,
) -> (String, ConfirmCallback) {
    const TERMINAL_PLACEHOLDER: &str = "terminal ";

    let mut new_text = String::new();
    let terminal_ranges: Vec<(String, std::ops::Range<usize>)> = terminal_selections
        .into_iter()
        .map(|text| {
            let start = new_text.len();
            new_text.push_str(TERMINAL_PLACEHOLDER);
            (text, start..(new_text.len() - 1))
        })
        .collect();

    let callback = on_mention_confirmed(message_editor, move |this, window, cx| {
        let editor = &this.editor;
        for (terminal_text, terminal_range) in terminal_ranges {
            let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
            let Some(start) = snapshot.anchor_in_excerpt(source_range.start) else {
                return;
            };
            let offset = start.to_offset(&snapshot);

            let line_count = terminal_text.lines().count() as u32;
            let mention_uri = MentionUri::TerminalSelection { line_count };
            let range = snapshot.anchor_after(offset + terminal_range.start)
                ..snapshot.anchor_after(offset + terminal_range.end);

            let crease = crate::mention_set::crease_for_mention(
                mention_uri.name().into(),
                mention_uri.icon_path(cx),
                None,
                None,
                None,
                range,
                editor.downgrade(),
            );

            let Some(crease_id) = editor.update(cx, |editor, cx| {
                let crease_ids = editor.insert_creases(vec![crease.clone()], cx);
                editor.fold_creases(vec![crease], false, window, cx);
                crease_ids.first().copied()
            }) else {
                log::error!("insert_creases returned no ids for terminal selection");
                continue;
            };

            this.mention_set.update(cx, |mention_set, cx| {
                mention_set.insert_mention(
                    crease_id,
                    mention_uri,
                    Task::ready(Ok(Mention::Text {
                        content: terminal_text,
                        tracked_buffers: vec![],
                        symbol_origin: None,
                    }))
                    .shared(),
                    None,
                    cx,
                );
            });
        }
    });

    (new_text, callback)
}

enum ResolvedPastedContextItem {
    Image(gpui::Image, gpui::SharedString),
    UnreadableImage,
    Restricted,
    ProjectPath(ProjectPath),
}

async fn resolve_pasted_context_items(
    project: Entity<Project>,
    project_is_local: bool,
    entries: Vec<ClipboardEntry>,
    cx: &mut gpui::AsyncWindowContext,
) -> Vec<ResolvedPastedContextItem> {
    let mut items = Vec::new();
    let default_image_name: SharedString = "Image".into();
    // A bitmap and image files in the clipboard are usually the same image (e.g. a
    // screenshot saved to a temporary file), so skip image files when there's a bitmap.
    let has_clipboard_image = entries
        .iter()
        .any(|entry| matches!(entry, ClipboardEntry::Image(_)));

    for entry in entries {
        match entry {
            ClipboardEntry::String(_) => {}
            ClipboardEntry::Image(image) => {
                items.push(ResolvedPastedContextItem::Image(
                    image,
                    default_image_name.clone(),
                ));
            }
            ClipboardEntry::ExternalPaths(paths) => {
                for path in paths.paths().iter() {
                    if project_is_local
                        && let Ok(Some(checked)) = cx.update(|_, cx| {
                            let inside = project
                                .read(cx)
                                .visible_worktrees(cx)
                                .any(|tree| path.starts_with(tree.read(cx).abs_path()));
                            inside.then(|| context::checked_path(&project, path, cx))
                        })
                    {
                        match checked {
                            Ok(_)
                                if has_clipboard_image
                                    && crate::mention_set::is_raster_image_path(path) => {}
                            Ok(path) => items.push(ResolvedPastedContextItem::ProjectPath(path)),
                            Err(_) => items.push(ResolvedPastedContextItem::Restricted),
                        }
                        continue;
                    }

                    // Explicitly picked screenshots can live outside the workspace.
                    // Share their pixels without creating a new, hidden worktree.
                    if !crate::mention_set::is_raster_image_path(path) && path.extension().is_some()
                    {
                        items.push(ResolvedPastedContextItem::Restricted);
                        continue;
                    }
                    if !has_clipboard_image {
                        let path = path.clone();
                        let default_image_name = default_image_name.clone();
                        let result = cx
                            .background_spawn(async move {
                                crate::mention_set::load_external_image_from_path(
                                    &path,
                                    &default_image_name,
                                )
                            })
                            .await;
                        match result {
                            Ok(Some((image, name))) => {
                                items.push(ResolvedPastedContextItem::Image(image, name))
                            }
                            Ok(None) | Err(_) => {
                                items.push(ResolvedPastedContextItem::UnreadableImage)
                            }
                        }
                    }
                }
            }
        }
    }

    items
}

fn insert_project_path_as_context(
    project_path: ProjectPath,
    editor: Entity<Editor>,
    mention_set: Entity<MentionSet>,
    workspace: WeakEntity<Workspace>,
    supports_images: bool,
    cx: &mut gpui::AsyncWindowContext,
) -> Option<Task<()>> {
    let workspace = workspace.upgrade()?;

    cx.update(move |window, cx| {
        let project = workspace.read(cx).project().clone();
        insert_mention_for_project_path(
            &project_path,
            &editor,
            &mention_set,
            &project,
            &workspace,
            supports_images,
            window,
            cx,
        )
    })
    .ok()
    .flatten()
}

async fn insert_resolved_pasted_context_items(
    items: Vec<ResolvedPastedContextItem>,
    editor: Entity<Editor>,
    mention_set: Entity<MentionSet>,
    workspace: WeakEntity<Workspace>,
    supports_images: bool,
    message: WeakEntity<MessageEditor>,
    cx: &mut gpui::AsyncWindowContext,
) -> Result<(), String> {
    let mut path_mention_tasks = Vec::new();
    let mut result = Ok(());

    for item in items {
        match item {
            ResolvedPastedContextItem::Restricted => {
                result = Err(context::unavailable().to_string());
            }
            ResolvedPastedContextItem::UnreadableImage => {
                result = Err(crate::mention_set::unreadable_image_message());
            }
            ResolvedPastedContextItem::Image(..) if !supports_images => {
                result = Err(crate::mention_set::unsupported_image_message());
            }
            ResolvedPastedContextItem::Image(image, name) => {
                if let Err(error) = crate::mention_set::insert_images_as_context(
                    vec![(image, name)],
                    editor.clone(),
                    mention_set.clone(),
                    workspace.clone(),
                    message.clone(),
                    cx,
                )
                .await
                {
                    result = Err(error);
                }
            }
            ResolvedPastedContextItem::ProjectPath(project_path) => {
                let before = message
                    .read_with(cx, |message, cx| message.draft_revision(cx))
                    .map_err(|err| err.to_string())?;
                if let Some(task) = insert_project_path_as_context(
                    project_path,
                    editor.clone(),
                    mention_set.clone(),
                    workspace.clone(),
                    supports_images,
                    cx,
                ) {
                    message
                        .update(cx, |message, cx| message.record_paste(before, cx))
                        .map_err(|err| err.to_string())?;
                    path_mention_tasks.push(task);
                }
            }
        }
    }

    join_all(path_mention_tasks).await;
    result
}

impl MessageEditor {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        project: WeakEntity<Project>,
        thread_store: Option<Entity<ThreadStore>>,
        session_capabilities: SharedSessionCapabilities,
        agent_id: AgentId,
        placeholder: &str,
        mode: EditorMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let language_registry = project
            .upgrade()
            .map(|project| project.read(cx).languages().clone());

        let editor = cx.new(|cx| {
            let buffer = cx.new(|cx| {
                let buffer = Buffer::local("", cx);
                if let Some(language_registry) = language_registry.as_ref() {
                    buffer.set_language_registry(language_registry.clone());
                }
                buffer
            });
            let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx));

            let mut editor = Editor::new(mode, buffer, None, window, cx);
            editor.set_placeholder_text(placeholder, window, cx);
            editor.set_show_indent_guides(false, cx);
            editor.set_show_wrap_guides(false, cx);
            editor.set_show_completions_on_input(Some(true));
            editor.set_markdown_slash_menu_enabled(false, cx);
            editor.set_soft_wrap();
            editor.disable_mouse_wheel_zoom();
            editor.set_use_modal_editing(true);
            editor.set_context_menu_entry_range(12..=12);
            editor.register_addon(MessageEditorAddon::new());

            editor.set_custom_context_menu(|editor, _point, window, cx| {
                let has_selection = editor.has_non_empty_selection(&editor.display_snapshot(cx));

                Some(ContextMenu::build(window, cx, |menu, _, _| {
                    menu.action(ui::t("Cut"), Box::new(editor::actions::Cut))
                        .action_disabled_when(
                            !has_selection,
                            ui::t("Copy"),
                            Box::new(editor::actions::Copy),
                        )
                        .action(ui::t("Paste"), Box::new(editor::actions::Paste))
                        .action(ui::t("Paste as Plain Text"), Box::new(PasteRaw))
                }))
            });

            editor
        });
        let mention_set = cx.new(|_cx| MentionSet::new(project.clone(), thread_store));
        let completion_provider = Rc::new(PromptCompletionProvider::new(
            cx.weak_entity(),
            session_capabilities.clone(),
            mention_set.clone(),
            workspace.clone(),
        ));
        editor.update(cx, |editor, _cx| {
            editor.set_completion_provider(Some(completion_provider.clone()))
        });

        cx.on_focus_in(&editor.focus_handle(cx), window, |_, _, cx| {
            cx.emit(MessageEditorEvent::Focus)
        })
        .detach();
        cx.on_focus_out(&editor.focus_handle(cx), window, |_, _, _, cx| {
            cx.emit(MessageEditorEvent::LostFocus)
        })
        .detach();

        let mut has_hint = false;
        let mut subscriptions = Vec::new();
        subscriptions.extend(Self::watch_context_trust(&project, cx));

        subscriptions.push(cx.observe(&mention_set, |_, _, cx| cx.notify()));
        subscriptions.push(cx.subscribe_in(&editor, window, {
            move |this, editor, event, window, cx| {
                if !this.in_transcript && !editor.read(cx).read_only(cx) {
                    match event {
                        EditorEvent::InputHandled { text, .. } => {
                            this.track_typed_draft(Some(text), cx)
                        }
                        EditorEvent::Edited { .. } => this.track_typed_draft(None, cx),
                        _ => {}
                    }
                }
                let input_attempted_text = match event {
                    EditorEvent::InputHandled { text, .. } => Some(text),
                    EditorEvent::InputIgnored { text } => Some(text),
                    _ => None,
                };
                if let Some(text) = input_attempted_text
                    && editor.read(cx).read_only(cx)
                    && !text.is_empty()
                {
                    let editor = editor.read(cx);
                    let cursor_anchor = editor.selections.newest_anchor().head();
                    let cursor_offset = cursor_anchor
                        .to_offset(&editor.buffer().read(cx).snapshot(cx))
                        .0;
                    cx.emit(MessageEditorEvent::InputAttempted {
                        attempt: InputAttempt::Text(text.clone()),
                        cursor_offset,
                    });
                }

                if let EditorEvent::Edited { .. } = event
                    && !editor.read(cx).read_only(cx)
                {
                    if let Some(keyword) = &this.selected_command
                        && editor
                            .read(cx)
                            .text(cx)
                            .strip_prefix('/')
                            .and_then(|text| text.split_whitespace().next())
                            != Some(keyword.as_ref())
                    {
                        this.selected_command = None;
                    }
                    cx.emit(MessageEditorEvent::Edited);
                    editor.update(cx, |editor, cx| {
                        let snapshot = editor.snapshot(window, cx);
                        this.mention_set
                            .update(cx, |mention_set, _cx| mention_set.remove_invalid(&snapshot));

                        let new_hints = this
                            .command_hint(snapshot.buffer())
                            .into_iter()
                            .collect::<Vec<_>>();
                        let has_new_hint = !new_hints.is_empty();
                        editor.splice_inlays(
                            if has_hint {
                                &[COMMAND_HINT_INLAY_ID]
                            } else {
                                &[]
                            },
                            new_hints,
                            cx,
                        );
                        has_hint = has_new_hint;
                    });
                    cx.notify();
                }
            }
        }));

        if let Some(language_registry) = language_registry {
            let editor = editor.clone();
            cx.spawn(async move |_, cx| {
                let markdown = language_registry.language_for_name("Markdown").await?;
                editor.update(cx, |editor, cx| {
                    if let Some(buffer) = editor.buffer().read(cx).as_singleton() {
                        buffer.update(cx, |buffer, cx| {
                            buffer.set_language(Some(markdown), cx);
                        });
                    }
                });
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
        }

        Self {
            in_transcript: false,
            placeholder: placeholder.to_owned().into(),
            prediction: None,
            typed_draft: None,
            attachments: Default::default(),
            pending_paste: None,
            paste_generation: 0,
            paste_edits: Vec::new(),
            context: context::EditorContext::new(&project, cx),
            project,
            editor,
            mention_set,
            workspace,
            session_capabilities,
            completion_provider,
            selected_command: None,
            agent_id,
            _subscriptions: subscriptions,
            _parse_slash_command_task: Task::ready(()),
        }
    }

    pub fn set_local_commands(&self, commands: Vec<PromptLocalCommand>) {
        self.completion_provider.set_local_commands(commands);
    }

    pub(super) fn confirm_agent_command(
        &mut self,
        keyword: Arc<str>,
        send: bool,
        cx: &mut Context<Self>,
    ) {
        if self.is_composing(cx)
            || self.editor.read(cx).read_only(cx)
            || self
                .text(cx)
                .strip_prefix('/')
                .and_then(|text| text.split_whitespace().next())
                != Some(keyword.as_ref())
            || !self
                .session_capabilities
                .read()
                .available_commands()
                .iter()
                .any(|command| command.name() == keyword.as_ref())
        {
            return;
        }
        self.selected_command = Some(keyword);
        if send {
            self.send(cx);
        }
    }

    fn validate_command_choice(&self, text: &str) -> Result<()> {
        let capabilities = self.session_capabilities.read();
        Self::validate_slash_commands(
            text,
            capabilities.available_commands(),
            capabilities.available_skills(),
            &self.agent_id,
        )?;
        let Some(keyword) = text
            .strip_prefix('/')
            .and_then(|text| text.split_whitespace().next())
        else {
            return Ok(());
        };
        let remote = capabilities
            .available_commands()
            .iter()
            .filter(|command| command.name() == keyword)
            .count();
        let skills = capabilities
            .available_skills()
            .iter()
            .filter(|skill| skill.name.as_ref() == keyword)
            .count();
        let local = usize::from(self.completion_provider.has_local_command(keyword));
        anyhow::ensure!(
            remote + skills + local <= 1
                || (remote == 1 && self.selected_command.as_deref() == Some(keyword)),
            ui::t("Choose the agent command, skill or IDE action from the slash menu.")
        );
        Ok(())
    }

    pub(crate) fn refresh_slash_completions(&self, window: &mut Window, cx: &mut App) {
        let editor = self.editor.read(cx);
        if editor.has_visible_completions_menu()
            && !self.is_composing(cx)
            && editor.text(cx).starts_with('/')
        {
            self.editor.update(cx, |editor, cx| {
                editor.show_completions(&editor::actions::ShowCompletions, window, cx);
            });
        }
    }

    fn command_hint(&self, snapshot: &MultiBufferSnapshot) -> Option<Inlay> {
        let session_capabilities = self.session_capabilities.read();
        let available_commands = session_capabilities.available_commands();
        if available_commands.is_empty() {
            return None;
        }

        let parsed_command = SlashCommandCompletion::try_parse(&snapshot.text(), 0)?;
        if parsed_command.argument.is_some() {
            return None;
        }

        let command_name = parsed_command.command?;
        let available_command = available_commands
            .iter()
            .find(|available_command| available_command.name() == command_name)?;

        let acp_v2::AvailableCommandInput::Text(input) = command_input(available_command)? else {
            return None;
        };
        let mut hint = input.hint.clone();

        let mut hint_pos = MultiBufferOffset(parsed_command.source_range.end) + 1usize;
        if hint_pos > snapshot.len() {
            hint_pos = snapshot.len();
            hint.insert(0, ' ');
        }

        let hint_pos = snapshot.anchor_after(hint_pos);

        Some(Inlay::hint(
            COMMAND_HINT_INLAY_ID,
            hint_pos,
            &InlayHint {
                position: snapshot.anchor_to_buffer_anchor(hint_pos)?.0,
                label: InlayHintLabel::String(hint),
                kind: Some(InlayHintKind::Parameter),
                padding_left: false,
                padding_right: false,
                tooltip: None,
                text_edits: None,
                resolve_state: project::ResolveState::Resolved,
            },
        ))
    }

    pub fn insert_thread_summary(
        &mut self,
        session_id: acp_v2::SessionId,
        title: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.mention_set.read(cx).has_thread_store() {
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let thread_title = title
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| SharedString::new_static(DEFAULT_THREAD_TITLE));
        let uri = MentionUri::Thread {
            id: session_id,
            name: thread_title.to_string(),
        };
        let content = format!("{}\n", uri.as_link());

        let content_len = content.len() - 1;

        let start = self.editor.update(cx, |editor, cx| {
            editor.set_text(content, window, cx);
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            snapshot
                .anchor_to_buffer_anchor(snapshot.anchor_before(Point::zero()))
                .unwrap()
                .0
        });

        self.confirm_mention(
            thread_title,
            start,
            content_len,
            uri,
            &workspace,
            window,
            cx,
        );
    }

    pub(super) fn confirm_completion_callback(
        message_editor: WeakEntity<Self>,
        crease_text: SharedString,
        start: text::Anchor,
        content_len: usize,
        uri: MentionUri,
    ) -> ConfirmCallback {
        on_mention_confirmed(message_editor, move |this, window, cx| {
            if let Some(workspace) = this.workspace.upgrade() {
                this.confirm_mention(crease_text, start, content_len, uri, &workspace, window, cx);
            }
        })
    }

    pub(super) fn confirm_symbol_callback(
        message_editor: WeakEntity<Self>,
        start: text::Anchor,
        original: String,
        uri: MentionUri,
        selection: crate::completion_provider::SymbolMatch,
        cx: &App,
    ) -> ConfirmCallback {
        // The editor is being updated when it calls confirm. Capture a weak
        // buffer now so we can identify that precise edit without reentry.
        let draft = message_editor
            .upgrade()
            .map(|message| message.read(cx).editor.read(cx).buffer().downgrade());
        Arc::new(move |_, window, cx| {
            let Some(buffer) = draft.as_ref().and_then(WeakEntity::upgrade) else {
                return false;
            };
            let edits = buffer.read(cx).read(cx).edit_count();
            let message_editor = message_editor.clone();
            let original = original.clone();
            let uri = uri.clone();
            let selection = selection.clone();
            window.defer(cx, move |window, cx| {
                let Some(message) = message_editor.upgrade() else {
                    return;
                };
                let message = message.read(cx);
                let Some(workspace) = message.workspace.upgrade() else {
                    return;
                };
                if message.editor.read(cx).buffer() != &buffer
                    || buffer.read(cx).read(cx).edit_count() != edits
                    || message.is_composing(cx)
                {
                    return;
                }
                let editor = message.editor.clone();
                message
                    .mention_set
                    .clone()
                    .update(cx, |mentions, cx| {
                        mentions.confirm_mention_completion(
                            uri.name().into(),
                            start,
                            uri.as_link().to_string().len(),
                            uri,
                            Some((selection, original)),
                            false,
                            editor,
                            &workspace,
                            window,
                            cx,
                        )
                    })
                    .detach();
            });
            false
        })
    }

    fn confirm_mention(
        &self,
        crease_text: SharedString,
        start: text::Anchor,
        content_len: usize,
        uri: MentionUri,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let supports_images = self.session_capabilities.read().supports_images();

        self.mention_set
            .update(cx, |mention_set, cx| {
                mention_set.confirm_mention_completion(
                    crease_text,
                    start,
                    content_len,
                    uri,
                    None,
                    supports_images,
                    self.editor.clone(),
                    workspace,
                    window,
                    cx,
                )
            })
            .detach();
    }

    pub(crate) fn editor(&self) -> &Entity<Editor> {
        &self.editor
    }

    pub fn is_empty(&self, cx: &App) -> bool {
        if self.pending_paste().is_some() {
            return false;
        }
        self.editor
            .read(cx)
            .buffer()
            .read(cx)
            .read(cx)
            .chars_at(MultiBufferOffset(0))
            .all(char::is_whitespace)
    }

    fn validate_slash_commands(
        text: &str,
        available_commands: &[acp_v2::AvailableCommand],
        available_skills: &[AvailableSkill],
        agent_id: &AgentId,
    ) -> Result<()> {
        if let Some(parsed_command) = SlashCommandCompletion::try_parse(text, 0) {
            if parsed_command.source_range.start != 0 {
                return Ok(());
            }
            if let Some(command_name) = parsed_command.command {
                // Two acceptance paths:
                //
                // 1. Direct name match. Covers bare slash commands
                //    (`/help`), MCP prompts that were prefixed at the
                //    agent because of a server-name collision
                //    (`/github.create_pr`), and skills (whose bare name
                //    is registered for the unqualified `/<name>` form).
                //
                // 2. Trusted native skill scope qualifier `/<scope>:<name>`. The popup
                //    inserts this colon-separated form to disambiguate
                //    same-named skills, so the validator splits on the
                //    LAST `:` to recover scope + bare name. Skill
                //    names are restricted to `[a-z0-9-]+` (no colons),
                //    so the rightmost colon is always the scope/name
                //    boundary — this lets scope labels (e.g. worktree
                //    root names) themselves contain colons. The
                //    scope is allowed to be empty: `/:<name>` is the
                //    qualified form for a global skill (see
                //    `SkillSource::scope_prefix`). The validator then
                //    checks the `available_skills` slice for an entry
                //    whose `skill.name` matches the bare name and
                //    whose `skill.source` equals the typed scope
                //    (including empty for globals). Without this
                //    branch, every autocomplete pick of a same-named
                //    skill would be rejected as "not supported"
                //    before reaching the resolver.
                let direct_match = available_commands
                    .iter()
                    .any(|available_command| available_command.name() == command_name)
                    || available_skills
                        .iter()
                        .any(|skill| skill.name.as_ref() == command_name);
                let scope_match = !direct_match
                    && command_name.rsplit_once(':').is_some_and(|(scope, bare)| {
                        !bare.is_empty()
                            && available_skills.iter().any(|skill| {
                                skill.name.as_ref() == bare && skill.source.as_ref() == scope
                            })
                    });

                if !direct_match && !scope_match {
                    return Err(anyhow!(indoc::formatdoc!(
                        "/{command_name} is not a recognized command in {agent_id}. \
                         Messages that start with `/` are interpreted as commands.

                         If you are trying to send a message and not run a command, \
                         try preceding the `/` with a space.

                         Available commands for {agent_id}: {commands}",
                        commands =
                            Self::format_available_commands(available_commands, available_skills),
                    )));
                }
            }
        }
        Ok(())
    }

    /// Render the available-commands list for error messages. Trusted native skills
    /// are shown in their qualified `/<scope>:<name>` form so users
    /// see the exact text the popup would insert — otherwise the
    /// listing would contain confusing duplicates like `/foo, /foo`
    /// when both a global and a project-local skill share a name.
    /// Globals carry an empty scope and so render as `/:<name>`.
    fn format_available_commands(
        commands: &[acp_v2::AvailableCommand],
        skills: &[AvailableSkill],
    ) -> String {
        if commands.is_empty() && skills.is_empty() {
            return "none".to_string();
        }
        skills
            .iter()
            .map(|skill| format!("/{}:{}", skill.source, skill.name))
            .chain(
                commands
                    .iter()
                    .map(|command| format!("/{}", command.name())),
            )
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn contents(
        &self,
        full_mention_content: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<(Vec<acp_v2::ContentBlock>, Vec<Entity<Buffer>>)>> {
        if self.is_composing(cx) {
            return Task::ready(Err(anyhow!(ui::t("Finish composing text before sending."))));
        }
        let original = self.draft_revision(cx);
        let text = self.editor.read(cx).text(cx);
        if let Err(error) = self.validate_command_choice(&text) {
            return Task::ready(Err(error));
        }
        let capabilities = self.session_capabilities.clone();
        let build_task = self.build_content_blocks(
            full_mention_content,
            self.session_capabilities.read().supports_embedded_context(),
            cx,
        );

        cx.spawn(async move |this, cx| {
            let (mut blocks, tracked_buffers) = build_task.await?;
            let mut seen = collections::HashSet::default();
            blocks.retain(|block| match block {
                acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource {
                    resource: acp_v2::EmbeddedResourceResource::TextResourceContents(resource),
                    ..
                }) => seen.insert((
                    resource.uri.clone(),
                    Some((
                        resource.text.clone(),
                        context::restored_origin(resource).map(str::to_owned),
                    )),
                )),
                acp_v2::ContentBlock::ResourceLink(link) => seen.insert((link.uri.clone(), None)),
                _ => true,
            });
            this.update(cx, |this, cx| {
                anyhow::ensure!(
                    this.matches_draft(&original, cx),
                    ui::t("The draft changed. Review it before sending.")
                );
                this.validate_command_choice(&text)?;
                this.append_editor_snapshot(&mut blocks, cx)?;
                this.validate_context(&blocks, cx)
            })??;
            for block in &blocks {
                if let acp_v2::ContentBlock::Image(image) = block {
                    if !capabilities.read().supports_images() {
                        return Err(anyhow!(crate::mention_set::unsupported_image_message()));
                    }
                    if image.data.is_empty()
                        || ImageFormat::from_mime_type(image.mime_type.as_ref()).is_none()
                    {
                        return Err(anyhow!(crate::mention_set::unreadable_image_message()));
                    }
                }
            }
            Ok((blocks, tracked_buffers))
        })
    }

    pub(crate) fn attach_session(
        &mut self,
        capabilities: SessionCapabilities,
        roots: Option<&util::path_list::PathList>,
        cx: &mut Context<Self>,
    ) -> SharedSessionCapabilities {
        *self.session_capabilities.write() = capabilities;
        self.bind_context_worktree(roots);
        cx.notify();
        self.session_capabilities.clone()
    }

    pub fn draft_contents(
        &self,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<acp_v2::ContentBlock>>> {
        let build_task = self.build_content_blocks(false, true, cx);
        cx.spawn(async move |this, cx| {
            let (blocks, _tracked_buffers) = build_task.await?;
            this.update(cx, |editor, cx| editor.validate_context(&blocks, cx))??;
            Ok(blocks)
        })
    }

    fn build_content_blocks(
        &self,
        full_mention_content: bool,
        supports_embedded_context: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<(Vec<acp_v2::ContentBlock>, Vec<Entity<Buffer>>)>> {
        let pending_paste = self.pending_paste();
        let mention_set = self.mention_set.clone();
        let editor = self.editor.clone();

        cx.spawn(async move |_, cx| {
            // File selection and paste insert their creases asynchronously. Resolving
            // mentions earlier could send just the editor's raw link for a new image.
            if let Some(pending) = pending_paste {
                pending.await.map_err(anyhow::Error::msg)?;
            }
            let mut contents = mention_set
                .update(cx, |store, cx| store.contents(full_mention_content, cx))
                .await?;
            Ok(editor.update(cx, |editor, cx| {
                let crease_snapshot = editor.display_map.read(cx).crease_snapshot();
                let buffer_snapshot = editor.buffer().read(cx).snapshot(cx);
                let text = editor.text(cx);
                build_chunks_from_creases(
                    &text,
                    &crease_snapshot,
                    &buffer_snapshot,
                    supports_embedded_context,
                    |crease_id| {
                        contents
                            .remove(crease_id)
                            .map(|(uri, mention)| (uri, Some(mention)))
                    },
                )
            }))
        })
    }

    /// Snapshots the editor's current draft into a list of `ContentBlock`s
    /// without awaiting any pending mention resolution.
    pub fn draft_content_blocks_snapshot(&self, cx: &App) -> Vec<acp_v2::ContentBlock> {
        let editor = self.editor.read(cx);
        let crease_snapshot = editor.display_map.read(cx).crease_snapshot();
        let buffer_snapshot = editor.buffer().read(cx).snapshot(cx);
        let text = editor.text(cx);
        let mention_set = self.mention_set.read(cx);
        let (chunks, _tracked_buffers) = build_chunks_from_creases(
            &text,
            &crease_snapshot,
            &buffer_snapshot,
            self.session_capabilities.read().supports_embedded_context(),
            |crease_id| {
                let (uri, mention) = mention_set.resolved_mention_for_crease(crease_id)?;
                let mention = mention.filter(|mention| self.can_store_mention(&uri, mention, cx));
                Some((uri, mention))
            },
        );
        chunks
    }

    pub fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.typed_draft = None;
        self.editor.update(cx, |editor, cx| {
            editor.clear(window, cx);
        });
        self.clear_mentions(cx);
    }

    fn clear_mentions(&mut self, cx: &mut Context<Self>) {
        self.selected_command = None;
        self.pending_paste.take();
        self.paste_edits.clear();
        self.editor.update(cx, |editor, cx| {
            editor.remove_creases(
                self.mention_set
                    .update(cx, |mention_set, _cx| mention_set.clear()),
                cx,
            )
        });
    }

    pub fn send(&mut self, cx: &mut Context<Self>) {
        if self.is_composing(cx) {
            return;
        }
        if !self.is_empty(cx) {
            self.editor.update(cx, |editor, cx| {
                editor.clear_inlay_hints(cx);
            });
        }
        cx.emit(MessageEditorEvent::Send)
    }

    pub fn insert_context_type(
        &mut self,
        context_keyword: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prefix = format!("@{}", context_keyword);
        self.insert_context_prefix(&prefix, window, cx);
    }

    fn insert_context_prefix(&mut self, prefix: &str, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.editor.clone();
        let prefix = prefix.to_string();

        cx.spawn_in(window, async move |_, cx| {
            editor
                .update_in(cx, |editor, window, cx| {
                    let menu_is_open =
                        editor.context_menu().borrow().as_ref().is_some_and(|menu| {
                            matches!(menu, CodeContextMenu::Completions(_)) && menu.visible()
                        });

                    let has_prefix = {
                        let snapshot = editor.display_snapshot(cx);
                        let cursor = editor.selections.newest::<text::Point>(&snapshot).head();
                        let offset = cursor.to_offset(&snapshot);
                        let buffer_snapshot = snapshot.buffer_snapshot();
                        let prefix_char_count = prefix.chars().count();
                        buffer_snapshot
                            .reversed_chars_at(offset)
                            .take(prefix_char_count)
                            .eq(prefix.chars().rev())
                    };

                    if menu_is_open && has_prefix {
                        return;
                    }

                    editor.insert(&prefix, window, cx);
                    editor.show_completions(&editor::actions::ShowCompletions, window, cx);
                })
                .log_err();
        })
        .detach();
    }

    fn chat(&mut self, _: &Chat, _: &mut Window, cx: &mut Context<Self>) {
        self.send(cx);
    }

    fn send_immediately(&mut self, _: &SendImmediately, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_empty(cx) || self.is_composing(cx) {
            return;
        }

        self.editor.update(cx, |editor, cx| {
            editor.clear_inlay_hints(cx);
        });

        cx.emit(MessageEditorEvent::SendImmediately)
    }

    fn chat_with_follow(
        &mut self,
        _: &ChatWithFollow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_composing(cx) {
            return;
        }
        self.workspace
            .update(cx, |this, cx| {
                this.follow(CollaboratorId::Agent, window, cx)
            })
            .log_err();

        self.send(cx);
    }

    fn cancel(&mut self, _: &editor::actions::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(MessageEditorEvent::Cancel)
    }

    pub fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };

        if self.editor.read(cx).read_only(cx) {
            let editor = self.editor.read(cx);
            let cursor_offset = editor
                .selections
                .newest_anchor()
                .head()
                .to_offset(&editor.buffer().read(cx).snapshot(cx))
                .0;
            cx.emit(MessageEditorEvent::InputAttempted {
                attempt: InputAttempt::Paste(clipboard),
                cursor_offset,
            });
            cx.stop_propagation();
            return;
        }

        cx.stop_propagation();
        self.paste_item(&clipboard, window, cx);
    }

    pub fn paste_item(
        &mut self,
        clipboard: &ClipboardItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let editor_clipboard_selections =
            clipboard.entries().iter().find_map(|entry| match entry {
                ClipboardEntry::String(text) => {
                    text.metadata_json::<Vec<editor::ClipboardSelection>>()
                }
                _ => None,
            });

        // The clipboard owns the selected bytes. Reopening the file can replace
        // them with newer lines, including edits the user never selected.
        let clipboard_text = clipboard.entries().iter().find_map(|entry| match entry {
            ClipboardEntry::String(text) => Some(text.text().to_string()),
            _ => None,
        });
        let should_insert_creases = editor_clipboard_selections
            .as_deref()
            .is_some_and(|entries| {
                matches!(entries, [selection] if selection.file_path.is_some()
                && selection.line_range.as_ref().is_some_and(|lines| lines.start() != lines.end()))
            });

        if should_insert_creases && let Some(selections) = editor_clipboard_selections {
            let snapshot = self.editor.read(cx).buffer().read(cx).snapshot(cx);
            let (insertion_target, _) = snapshot
                .anchor_to_buffer_anchor(self.editor.read(cx).selections.newest_anchor().start)
                .unwrap();

            let project = workspace.read(cx).project().clone();
            for selection in selections {
                if let (Some(file_path), Some(line_range)) =
                    (selection.file_path, selection.line_range)
                {
                    let Some(text) = clipboard_text.clone() else {
                        return;
                    };
                    if let Err(error) = context::checked_path(&project, &file_path, cx)
                        .and_then(|_| context::check_text(&text))
                    {
                        workspace.update(cx, |workspace, cx| {
                            workspace.show_error(error.to_string(), cx)
                        });
                        return;
                    }

                    let crease_text =
                        acp_thread::selection_name(Some(file_path.as_ref()), &line_range);

                    let mention_uri = MentionUri::Selection {
                        abs_path: Some(file_path),
                        line_range,
                        column: None,
                    };

                    let mention_text = mention_uri.as_link().to_string();
                    let (text_anchor, content_len) = self.editor.update(cx, |editor, cx| {
                        let buffer = editor.buffer().read(cx);
                        let snapshot = buffer.snapshot(cx);
                        let buffer_snapshot = snapshot.as_singleton().unwrap();
                        let text_anchor = insertion_target.bias_left(&buffer_snapshot);

                        editor.insert(&mention_text, window, cx);
                        editor.insert(" ", window, cx);

                        (text_anchor, mention_text.len())
                    });

                    let Some((crease_id, tx, crease_entity)) = insert_crease_for_mention(
                        text_anchor,
                        content_len,
                        crease_text.into(),
                        mention_uri.icon_path(cx),
                        mention_uri.tooltip_text(),
                        Some(mention_uri.clone()),
                        Some(self.workspace.clone()),
                        None,
                        self.editor.clone(),
                        window,
                        cx,
                    ) else {
                        continue;
                    };
                    drop(tx);

                    let mention_task = Task::ready(Ok(Mention::Text {
                        content: text,
                        tracked_buffers: Vec::new(),
                        symbol_origin: None,
                    }))
                    .shared();

                    self.mention_set.update(cx, |mention_set, cx| {
                        mention_set.insert_mention(
                            crease_id,
                            mention_uri.clone(),
                            mention_task,
                            crease_entity,
                            cx,
                        )
                    });
                }
            }
            return;
        }
        // Handle text paste with potential markdown mention links before
        // clipboard context entries so markdown text still pastes as text.
        if let Some(clipboard_text) = clipboard_text.as_deref() {
            if clipboard_text.contains("[@") {
                let selections_before = self.editor.update(cx, |editor, cx| {
                    let snapshot = editor.buffer().read(cx).snapshot(cx);
                    editor
                        .selections
                        .disjoint_anchors()
                        .iter()
                        .map(|selection| {
                            (
                                selection.start.bias_left(&snapshot),
                                selection.end.bias_right(&snapshot),
                            )
                        })
                        .collect::<Vec<_>>()
                });

                self.editor.update(cx, |editor, cx| {
                    editor.insert(clipboard_text, window, cx);
                });

                let snapshot = self.editor.read(cx).buffer().read(cx).snapshot(cx);
                let path_style = workspace.read(cx).project().read(cx).path_style(cx);

                let mut all_mentions = Vec::new();
                for (start_anchor, end_anchor) in selections_before {
                    let start_offset = start_anchor.to_offset(&snapshot);
                    let end_offset = end_anchor.to_offset(&snapshot);

                    // Get the actual inserted text from the buffer (may differ due to auto-indent)
                    let inserted_text: String =
                        snapshot.text_for_range(start_offset..end_offset).collect();

                    let parsed_mentions = parse_mention_links(&inserted_text, path_style);
                    for (range, mention_uri) in parsed_mentions {
                        let mention_start_offset = MultiBufferOffset(start_offset.0 + range.start);
                        let anchor = snapshot.anchor_before(mention_start_offset);
                        let content_len = range.end - range.start;
                        all_mentions.push((anchor, content_len, mention_uri));
                    }
                }

                if !all_mentions.is_empty() {
                    let supports_images = self.session_capabilities.read().supports_images();
                    let http_client = workspace.read(cx).client().http_client();

                    for (anchor, content_len, mention_uri) in all_mentions {
                        // Create the confirmation task based on the mention URI type.
                        // This properly loads file content, fetches URLs, etc.
                        let task = self.mention_set.update(cx, |mention_set, cx| {
                            mention_set.confirm_mention_for_uri(
                                mention_uri.clone(),
                                supports_images,
                                http_client.clone(),
                                cx,
                            )
                        });
                        let task = cx
                            .spawn(async move |_, _| task.await.map_err(|e| e.to_string()))
                            .shared();

                        let preview = match &mention_uri {
                            MentionUri::File { abs_path }
                                if supports_images
                                    && crate::mention_set::is_raster_image_path(abs_path) =>
                            {
                                let task = task.clone();
                                Some(
                                    cx.spawn(async move |_, _| {
                                        image_preview_task_for_mention(&task.await?)
                                            .ok_or_else(|| "Image preview unavailable".to_owned())?
                                            .await
                                    })
                                    .shared(),
                                )
                            }
                            _ => None,
                        };
                        let Some((crease_id, tx, crease_entity)) = insert_crease_for_mention(
                            snapshot.anchor_to_buffer_anchor(anchor).unwrap().0,
                            content_len,
                            mention_uri.name().into(),
                            mention_uri.icon_path(cx),
                            mention_uri.tooltip_text(),
                            Some(mention_uri.clone()),
                            Some(self.workspace.clone()),
                            preview,
                            self.editor.clone(),
                            window,
                            cx,
                        ) else {
                            continue;
                        };

                        self.mention_set.update(cx, |mention_set, cx| {
                            mention_set.insert_mention(
                                crease_id,
                                mention_uri.clone(),
                                task.clone(),
                                crease_entity,
                                cx,
                            )
                        });

                        // Drop the tx after inserting to signal the crease is ready
                        drop(tx);
                    }
                    return;
                }
            }
        }

        if self.handle_pasted_context(clipboard, window, cx) {
            return;
        }

        self.editor.update(cx, |editor, cx| {
            editor.paste_item(clipboard, window, cx);
        });
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let Some((text, _)) = self.serialize_selection_with_mentions(false, cx) else {
            cx.propagate();
            return;
        };

        cx.stop_propagation();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        let Some((text, ranges)) = self.serialize_selection_with_mentions(true, cx) else {
            cx.propagate();
            return;
        };

        cx.stop_propagation();
        self.editor.update(cx, |editor, cx| {
            editor.transact(window, cx, |editor, window, cx| {
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges(ranges);
                });
                editor.insert("", window, cx);
            });
        });
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    fn paste_raw(&mut self, _: &PasteRaw, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.editor.clone();
        window.defer(cx, move |window, cx| {
            editor.update(cx, |editor, cx| editor.paste(&Paste, window, cx));
        });
    }

    fn pending_paste(&self) -> Option<PendingPaste> {
        self.pending_paste
            .clone()
            .filter(|paste| paste.clone().now_or_never().is_none())
    }

    pub(crate) fn record_paste(&mut self, before: DraftRevision, cx: &App) {
        self.paste_edits.push((before, self.draft_revision(cx)));
    }

    fn handle_pasted_context(
        &mut self,
        clipboard: &ClipboardItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        // Windows can enumerate the file name ahead of a bitmap or file drop.
        // A path in plain text alone must never trigger a file read.
        match clipboard.entries() {
            [ClipboardEntry::String(name), ClipboardEntry::Image(_)]
                if name.metadata.is_none()
                    && !name.text().contains(char::is_whitespace)
                    && !name.text().contains(['/', '\\', '<', '>', ':'])
                    && crate::mention_set::is_raster_image_path(std::path::Path::new(
                        name.text(),
                    )) => {}
            [
                ClipboardEntry::String(name),
                ClipboardEntry::ExternalPaths(paths),
            ] if name.metadata.is_none()
                && let [path] = paths.paths()
                && crate::mention_set::is_raster_image_path(path)
                && (path == std::path::Path::new(name.text())
                    || path.file_name() == Some(std::ffi::OsStr::new(name.text()))) => {}
            [] | [ClipboardEntry::String(_), ..] => return false,
            _ => {}
        }

        let Some(workspace) = self.workspace.upgrade() else {
            return false;
        };
        let project = workspace.read(cx).project().clone();
        let project_is_local = project.read(cx).is_local();
        let supports_images = self.session_capabilities.read().supports_images();
        if !project_is_local && !supports_images {
            let has_image = clipboard.entries().iter().any(|entry| match entry {
                ClipboardEntry::Image(_) => true,
                ClipboardEntry::ExternalPaths(paths) => paths
                    .paths()
                    .iter()
                    .any(|path| crate::mention_set::is_raster_image_path(path)),
                ClipboardEntry::String(_) => false,
            });
            if has_image {
                workspace.update(cx, |workspace, cx| {
                    workspace.show_error(crate::mention_set::unsupported_image_message(), cx);
                });
            }
            return has_image;
        }
        let editor = self.editor.clone();
        let mention_set = self.mention_set.clone();
        let workspace = self.workspace.clone();
        let entries = clipboard.clone().into_entries().collect::<Vec<_>>();

        let previous = self.pending_paste();
        self.paste_generation += 1;
        self.paste_edits.clear();
        let message = cx.weak_entity();
        self.pending_paste = Some(
            window
                .spawn(cx, async move |cx| {
                    let previous_result = match previous {
                        Some(paste) => paste.await,
                        None => Ok(()),
                    };
                    let items =
                        resolve_pasted_context_items(project, project_is_local, entries, cx).await;
                    let result = insert_resolved_pasted_context_items(
                        items,
                        editor,
                        mention_set,
                        workspace.clone(),
                        supports_images,
                        message,
                        cx,
                    )
                    .await;
                    if let Err(error) = &result {
                        workspace
                            .update(cx, |workspace, cx| workspace.show_error(error.clone(), cx))
                            .log_err();
                    }
                    result.and(previous_result)
                })
                .shared(),
        );

        true
    }

    pub fn insert_dragged_files(
        &mut self,
        paths: Vec<project::ProjectPath>,
        added_worktrees: Vec<Entity<Worktree>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let project = workspace.read(cx).project().clone();
        let supports_images = self.session_capabilities.read().supports_images();
        let mut tasks = Vec::new();
        for path in paths {
            if let Some(task) = insert_mention_for_project_path(
                &path,
                &self.editor,
                &self.mention_set,
                &project,
                &workspace,
                supports_images,
                window,
                cx,
            ) {
                tasks.push(task);
            }
        }
        cx.spawn(async move |_, _| {
            join_all(tasks).await;
            drop(added_worktrees);
        })
        .detach();
    }

    pub fn insert_branch_diff_crease(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };

        let project = workspace.read(cx).project().clone();

        let Some(repo) = project.read(cx).active_repository(cx) else {
            return;
        };

        let default_branch_receiver = repo.update(cx, |repo, _| repo.default_branch(false));
        let editor = self.editor.clone();
        let mention_set = self.mention_set.clone();
        let weak_workspace = self.workspace.clone();

        window
            .spawn(cx, async move |cx| {
                let base_ref: SharedString = default_branch_receiver
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .flatten()
                    .ok_or_else(|| anyhow!("Could not determine default branch"))?;

                cx.update(|window, cx| {
                    let mention_uri = MentionUri::GitDiff {
                        base_ref: base_ref.to_string(),
                    };
                    let mention_text = mention_uri.as_link().to_string();

                    let (text_anchor, content_len) = editor.update(cx, |editor, cx| {
                        let buffer = editor.buffer().read(cx);
                        let snapshot = buffer.snapshot(cx);
                        let buffer_snapshot = snapshot.as_singleton().unwrap();
                        let text_anchor = snapshot
                            .anchor_to_buffer_anchor(editor.selections.newest_anchor().start)
                            .unwrap()
                            .0
                            .bias_left(&buffer_snapshot);

                        editor.insert(&mention_text, window, cx);
                        editor.insert(" ", window, cx);

                        (text_anchor, mention_text.len())
                    });

                    let Some((crease_id, tx, crease_entity)) = insert_crease_for_mention(
                        text_anchor,
                        content_len,
                        mention_uri.name().into(),
                        mention_uri.icon_path(cx),
                        mention_uri.tooltip_text(),
                        Some(mention_uri.clone()),
                        Some(weak_workspace),
                        None,
                        editor,
                        window,
                        cx,
                    ) else {
                        return;
                    };
                    drop(tx);

                    let confirm_task = mention_set.update(cx, |mention_set, cx| {
                        mention_set.confirm_mention_for_git_diff(base_ref, cx)
                    });

                    let mention_task = cx
                        .spawn(async move |_cx| confirm_task.await.map_err(|e| e.to_string()))
                        .shared();

                    mention_set.update(cx, |mention_set, cx| {
                        mention_set.insert_mention(
                            crease_id,
                            mention_uri,
                            mention_task,
                            crease_entity,
                            cx,
                        );
                    });
                })
            })
            .detach_and_log_err(cx);
    }

    pub fn insert_skill_crease(
        &mut self,
        skill: &AvailableSkill,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };

        let mention_uri = MentionUri::Skill {
            name: skill.name.to_string(),
            source: skill.source.to_string(),
            skill_file_path: skill.skill_file_path.clone(),
        };

        let link_text = mention_uri.as_link().to_string();
        let content_len = link_text.len();
        let mention_text = format!("{} ", link_text);
        let crease_text: SharedString = mention_uri.name().into();

        let start_anchor = self.editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let buffer_snapshot = snapshot.as_singleton()?;
            let cursor = editor.selections.newest_anchor().start;
            let text_anchor = snapshot
                .anchor_to_buffer_anchor(cursor)?
                .0
                .bias_left(buffer_snapshot);

            editor.insert(&mention_text, window, cx);
            Some(text_anchor)
        });

        let Some(start_anchor) = start_anchor else {
            return;
        };

        self.confirm_mention(
            crease_text,
            start_anchor,
            content_len,
            mention_uri,
            &workspace,
            window,
            cx,
        );
    }

    pub(crate) fn insert_selections(
        &mut self,
        selection: AgentContextSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = self.editor.read(cx);
        let editor_buffer = editor.buffer().read(cx);
        let Some(buffer) = editor_buffer.as_singleton() else {
            return;
        };
        let cursor_anchor = editor.selections.newest_anchor().head();
        let cursor_offset = cursor_anchor.to_offset(&editor_buffer.snapshot(cx));
        let anchor = buffer.update(cx, |buffer, _cx| {
            buffer.anchor_before(cursor_offset.0.min(buffer.len()))
        });
        let completion =
            Self::completion_for_selection(cx.weak_entity(), anchor..anchor, selection);

        self.editor.update(cx, |message_editor, cx| {
            message_editor.edit([(cursor_anchor..cursor_anchor, completion.new_text)], cx);
            message_editor.request_autoscroll(Autoscroll::fit(), cx);
        });
        if let Some(confirm) = completion.confirm {
            confirm(CompletionIntent::Complete, window, cx);
        }
    }

    pub(super) fn completion_for_selection(
        message_editor: WeakEntity<Self>,
        source_range: Range<text::Anchor>,
        selection: AgentContextSelection,
    ) -> Completion {
        let (new_text, confirm) = match selection {
            AgentContextSelection::Editor(selections) => completion_text_for_editor_selections(
                source_range.clone(),
                message_editor,
                selections,
            ),
            AgentContextSelection::Terminal(selections) => completion_text_for_terminal_selections(
                source_range.clone(),
                message_editor,
                selections,
            ),
        };
        Completion {
            replace_range: source_range,
            new_text,
            label: CodeLabel::plain(ui::t("Selection").into(), None),
            icon_path: Some(IconName::Reader.path().into()),
            icon_color: None,
            documentation: None,
            source: project::CompletionSource::Custom,
            match_start: None,
            snippet_deduplication_key: None,
            insert_text_mode: None,
            confirm: Some(confirm),
            group: None,
        }
    }

    pub fn add_attachments_from_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let local = workspace.read(cx).project().read(cx).is_local();
        if self.editor.read(cx).read_only(cx)
            || (!local && !self.session_capabilities.read().supports_images())
        {
            return;
        }
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(
                if local {
                    ui::t("Attach files")
                } else {
                    ui::t("Select Images")
                }
                .into(),
            ),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Some(paths) = paths.await?? {
                this.update_in(cx, |this, window, cx| {
                    if !this.editor.read(cx).read_only(cx) {
                        let selected = ClipboardItem {
                            entries: vec![ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                                paths.into(),
                            ))],
                        };
                        this.handle_pasted_context(&selected, window, cx);
                    }
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    pub fn set_read_only(&mut self, read_only: bool, cx: &mut Context<Self>) {
        self.editor.update(cx, |message_editor, cx| {
            message_editor.set_read_only(read_only);
            cx.notify()
        })
    }

    pub fn set_mode(&mut self, mode: EditorMode, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            if *editor.mode() != mode {
                editor.set_mode(mode);
                cx.notify()
            }
        });
    }

    pub fn set_message(
        &mut self,
        message: Vec<acp_v2::ContentBlock>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.typed_draft = None;
        // This also replaces read-only transcript content; input actions such as
        // Editor::clear intentionally cannot modify those buffers.
        self.editor
            .update(cx, |editor, cx| editor.set_text("", window, cx));
        self.clear_mentions(cx);
        self.insert_message_blocks(message, false, window, cx);
    }

    pub fn set_source_message(
        &mut self,
        source_blocks: Vec<acp_v2::ContentBlock>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if source_blocks
            .iter()
            .all(acp_thread::content::can_convert_to_v1)
        {
            self.set_message(source_blocks, window, cx);
            return;
        }

        let mut visible = Vec::new();
        for block in source_blocks {
            if acp_thread::content::can_convert_to_v1(&block)
                || matches!(&block, acp_v2::ContentBlock::Text(_))
            {
                visible.push(block);
            }
        }
        visible.push(acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            "\n[Unsupported message content — this message cannot be edited or resent]",
        )));
        self.set_message(visible, window, cx);
    }

    pub fn append_message(
        &mut self,
        message: Vec<acp_v2::ContentBlock>,
        separator: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if message.is_empty() {
            return;
        }
        self.typed_draft = None;

        if let Some(separator) = separator
            && !separator.is_empty()
            && !self.is_empty(cx)
        {
            self.editor.update(cx, |editor, cx| {
                editor.insert(separator, window, cx);
            });
        }

        self.insert_message_blocks(message, true, window, cx);
    }

    fn insert_message_blocks(
        &mut self,
        message: Vec<acp_v2::ContentBlock>,
        append_to_existing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };

        let path_style = workspace.read(cx).project().read(cx).path_style(cx);
        let mut text = String::new();
        let mut mentions = Vec::new();
        let append_normalized = |text: &mut String, mut segment: String| {
            LineEnding::normalize(&mut segment);
            text.push_str(&segment);
        };

        for chunk in message {
            match chunk {
                acp_v2::ContentBlock::Text(text_content) => {
                    if !self.in_transcript && self.restore_editor_snapshot(&text_content) {
                        continue;
                    }
                    append_normalized(&mut text, text_content.text);
                }
                acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource {
                    resource: acp_v2::EmbeddedResourceResource::TextResourceContents(resource),
                    ..
                }) => {
                    let Some(mention_uri) = MentionUri::parse(&resource.uri, path_style).log_err()
                    else {
                        continue;
                    };
                    let start = text.len();
                    append_normalized(&mut text, mention_uri.as_link().to_string());
                    let end = text.len();
                    mentions.push((
                        start..end,
                        mention_uri,
                        Mention::Text {
                            symbol_origin: context::restored_origin(&resource).map(str::to_owned),
                            content: resource.text,
                            tracked_buffers: Vec::new(),
                        },
                    ));
                }
                acp_v2::ContentBlock::ResourceLink(resource) => {
                    if let Some(mention_uri) =
                        MentionUri::parse(&resource.uri, path_style).log_err()
                    {
                        let start = text.len();
                        append_normalized(&mut text, mention_uri.as_link().to_string());
                        let end = text.len();
                        mentions.push((start..end, mention_uri, Mention::Link));
                    }
                }
                acp_v2::ContentBlock::Image(acp_v2::ImageContent {
                    uri,
                    data,
                    mime_type,
                    ..
                }) => {
                    let mention_uri = uri
                        .as_deref()
                        .and_then(|uri| MentionUri::parse(uri, path_style).ok())
                        .filter(|uri| {
                            matches!(
                                uri,
                                MentionUri::File { .. } | MentionUri::PastedImage { .. }
                            )
                        })
                        .unwrap_or_else(|| MentionUri::PastedImage {
                            name: "Image".to_string(),
                        });
                    let start = text.len();
                    append_normalized(&mut text, mention_uri.as_link().to_string());
                    let end = text.len();
                    mentions.push((
                        start..end,
                        mention_uri,
                        Mention::Image(MentionImage {
                            data: data.into(),
                            mime_type,
                        }),
                    ));
                }
                _ => {}
            }
        }

        self.insert_text_with_mentions(text, mentions, append_to_existing, window, cx);
    }

    pub(crate) fn append_quality_context(
        &mut self,
        context: QualityContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let end = self.text(cx).len();
        self.set_cursor_offset(end, window, cx);
        let mut text = if end == 0 {
            String::new()
        } else {
            "\n\n".to_owned()
        };
        let start = text.len();
        text.push_str(&context.uri.as_link().to_string());
        let range = start..text.len();
        text.push(' ');
        text.push_str(&context.summary);
        LineEnding::normalize(&mut text);
        let mention = Mention::Text {
            content: context.content,
            tracked_buffers: vec![context.buffer],
            symbol_origin: None,
        };
        self.insert_text_with_mentions(text, vec![(range, context.uri, mention)], true, window, cx);
    }

    fn insert_text_with_mentions(
        &mut self,
        text: String,
        mentions: Vec<(Range<usize>, MentionUri, Mention)>,
        append_to_existing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if text.is_empty() && mentions.is_empty() {
            return;
        }

        let insertion_start = if append_to_existing {
            self.editor.read(cx).text(cx).len()
        } else {
            0
        };

        let snapshot = if append_to_existing {
            self.editor.update(cx, |editor, cx| {
                editor.insert(&text, window, cx);
                editor.buffer().read(cx).snapshot(cx)
            })
        } else {
            self.editor.update(cx, |editor, cx| {
                editor.set_text(text, window, cx);
                editor.buffer().read(cx).snapshot(cx)
            })
        };

        for (range, mention_uri, mention) in mentions {
            let adjusted_start = insertion_start + range.start;
            let anchor = snapshot.anchor_before(MultiBufferOffset(adjusted_start));
            let image_preview = image_preview_task_for_mention(&mention);
            let Some((crease_id, tx, crease_entity)) = insert_crease_for_mention(
                snapshot.anchor_to_buffer_anchor(anchor).unwrap().0,
                range.end - range.start,
                mention_uri.name().into(),
                mention_uri.icon_path(cx),
                mention_uri.tooltip_text(),
                Some(mention_uri.clone()),
                Some(self.workspace.clone()),
                image_preview,
                self.editor.clone(),
                window,
                cx,
            ) else {
                continue;
            };
            drop(tx);

            // Only a new user selection can bind a symbol. A restored block
            // without a valid origin stays removable but has no usable payload.
            let resolved = if matches!(mention_uri, MentionUri::Symbol { .. })
                && !self.can_store_mention(&mention_uri, &mention, cx)
            {
                Err(context::reselect_symbol().to_owned())
            } else {
                Ok(mention)
            };
            self.mention_set.update(cx, |mention_set, cx| {
                mention_set.insert_mention(
                    crease_id,
                    mention_uri.clone(),
                    Task::ready(resolved).shared(),
                    crease_entity,
                    cx,
                )
            });
        }

        cx.notify();
    }

    pub fn text(&self, cx: &App) -> String {
        self.editor.read(cx).text(cx)
    }

    // The same editor receives link prefills, saved drafts, selected text and
    // generated suggestions. A send gesture alone cannot attest their source.
    fn track_typed_draft(&mut self, input: Option<&str>, cx: &App) {
        let editor = self.editor.read(cx);
        if editor.is_empty(cx) || editor.buffer().read(cx).read(cx).len().0 > 32 * 1024 {
            self.typed_draft = None;
            return;
        }
        let current = editor.text(cx);
        let previous = self.typed_draft.as_deref().unwrap_or_default();
        if current == previous {
            return;
        }
        // IME commits replace a span of the previous draft. Only the newly
        // inserted portion may originate in the current input event.
        let prefix = previous
            .chars()
            .zip(current.chars())
            .take_while(|(old, new)| old == new)
            .map(|(character, _)| character.len_utf8())
            .sum::<usize>();
        let suffix = previous[prefix..]
            .chars()
            .rev()
            .zip(current[prefix..].chars().rev())
            .take_while(|(old, new)| old == new)
            .map(|(character, _)| character.len_utf8())
            .sum::<usize>();
        let added = &current[prefix..current.len() - suffix];
        self.typed_draft = (added.trim().is_empty()
            || input.is_some_and(|text| text.contains(added)))
        .then_some(current);
    }

    pub(crate) fn ssh_prompt(&self, cx: &App) -> Option<String> {
        let draft = self.typed_draft.as_ref()?;
        (!self.in_transcript
            && !draft.trim().is_empty()
            && self.pending_paste().is_none()
            && self.mention_set.read(cx).is_empty()
            && self.text(cx) == *draft)
            .then(|| draft.clone())
    }

    pub fn set_cursor_offset(
        &mut self,
        offset: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let offset = snapshot.clip_offset(MultiBufferOffset(offset), text::Bias::Left);
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([offset..offset]);
            });
        });
    }

    pub fn insert_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }

        self.typed_draft = None;
        self.editor.update(cx, |editor, cx| {
            editor.insert(text, window, cx);
        });
    }

    pub fn set_placeholder_text(
        &mut self,
        placeholder: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.placeholder = placeholder.to_owned().into();
        if self.prediction.is_none() {
            self.editor.update(cx, |editor, cx| {
                editor.set_placeholder_text(placeholder, window, cx);
            });
        }
    }

    pub(crate) fn accepts_prediction(&self, cx: &App) -> bool {
        let editor = self.editor.read(cx);
        !self.in_transcript
            && !editor.read_only(cx)
            && editor.is_empty(cx)
            && editor.selections.count() == 1
            && !editor.context_menu_visible()
            && editor
                .text_highlights(editor::HighlightKey::InputComposition, cx)
                .is_none()
            && self.pending_paste().is_none()
            && self.mention_set.read(cx).is_empty()
    }

    pub fn prediction(&self) -> Option<&SharedString> {
        self.prediction.as_ref()
    }

    pub(crate) fn set_prediction(
        &mut self,
        text: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.prediction = text;
        let placeholder = self.prediction.as_ref().unwrap_or(&self.placeholder);
        self.editor.update(cx, |editor, cx| {
            editor.set_placeholder_text(placeholder, window, cx);
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            editor.set_text(text, window, cx);
        });
    }

    fn serialize_selection_with_mentions(
        &self,
        expand_empty_to_line: bool,
        cx: &mut App,
    ) -> Option<(String, Vec<Range<MultiBufferOffset>>)> {
        if self.mention_set.read(cx).is_empty() {
            return None;
        }

        let display_snapshot = self
            .editor
            .update(cx, |editor, cx| editor.display_snapshot(cx));
        let editor = self.editor.read(cx);
        if !expand_empty_to_line && !editor.has_non_empty_selection(&display_snapshot) {
            return None;
        }

        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let mention_set = self.mention_set.read(cx);
        let mention_ranges = display_snapshot
            .crease_snapshot
            .crease_items_with_offsets(&snapshot)
            .into_iter()
            .filter_map(|(crease_id, range)| {
                mention_set.mention_uri_for_crease(&crease_id).map(|uri| {
                    (
                        range.start.to_offset(&snapshot),
                        range.end.to_offset(&snapshot),
                        uri,
                    )
                })
            })
            .collect::<Vec<_>>();

        let line_mode = editor.selections.line_mode();
        let max_point = snapshot.max_point();
        let point_selections = editor.selections.all::<Point>(&display_snapshot);

        let mut text = String::new();
        let mut ranges = Vec::with_capacity(point_selections.len());
        let mut has_mentions = false;
        let mut is_first = true;
        let mut prev_was_entire_line = false;

        for mut selection in point_selections {
            let is_entire_line = (selection.is_empty() && expand_empty_to_line) || line_mode;
            if is_entire_line {
                selection.start = Point::new(selection.start.row, 0);
                if !selection.is_empty() && selection.end.column == 0 {
                    selection.end = min(max_point, selection.end);
                } else {
                    selection.end = min(max_point, Point::new(selection.end.row + 1, 0));
                }
            }
            let range = selection.start.to_offset(&snapshot)..selection.end.to_offset(&snapshot);

            if is_first {
                is_first = false;
            } else if !prev_was_entire_line {
                text.push('\n');
            }
            prev_was_entire_line = is_entire_line;

            let mut cursor = range.start;
            for (start, end, uri) in mention_ranges
                .iter()
                .filter(|(start, end, _)| *start < range.end && range.start < *end)
            {
                if cursor < *start {
                    text.extend(snapshot.text_for_range(cursor..*start));
                }
                write!(text, "{}", uri.as_link()).unwrap();
                cursor = *end;
                has_mentions = true;
            }
            if cursor < range.end {
                text.extend(snapshot.text_for_range(cursor..range.end));
            }

            ranges.push(range);
        }

        has_mentions.then_some((text, ranges))
    }
}

impl Focusable for MessageEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl MessageEditor {
    fn text_style(cx: &App) -> TextStyle {
        let settings = ThemeSettings::get_global(cx);
        let font = settings.agent_message_font();
        TextStyle {
            color: cx.theme().colors().text,
            font_family: font.family,
            font_fallbacks: font.fallbacks,
            font_features: font.features,
            font_size: settings.agent_buffer_font_size(cx).into(),
            font_weight: font.weight,
            line_height: relative(1.48),
            ..Default::default()
        }
    }

    pub(crate) fn transcript_text_width(text: &str, window: &Window, cx: &App) -> Option<Pixels> {
        if text.len() > 2048 || text.contains('\t') || text.contains("](") {
            return None;
        }
        let style = Self::text_style(cx);
        let font_size = style.font_size.to_pixels(window.rem_size());
        let system = window.text_system();
        let longest = text
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                system
                    .shape_line(
                        line.to_owned().into(),
                        font_size,
                        &[style.to_run(line.len())],
                        None,
                    )
                    .width
            })
            .max()?;
        // Match AutoHeight's leading gutter and trailing scroll/cursor space.
        let font = system.resolve_font(&style.font());
        let gutter = -system.descent(font, font_size);
        let em = system.em_width(font, font_size).ok()?;
        Some((longest + gutter + em * 2.).ceil() + px(2.))
    }
}

impl Render for MessageEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let attachments = if self.in_transcript {
            None
        } else {
            self.attachment_strip(cx.weak_entity(), true, cx)
        };
        let editor = div()
            .key_context("MessageEditor")
            .on_action(cx.listener(Self::chat))
            .on_action(cx.listener(Self::send_immediately))
            .on_action(cx.listener(Self::chat_with_follow))
            .on_action(cx.listener(Self::cancel))
            .capture_action(cx.listener(Self::copy))
            .capture_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste_raw))
            .capture_action(cx.listener(Self::paste))
            .flex_1()
            .child({
                EditorElement::new(
                    &self.editor,
                    EditorStyle {
                        background: gpui::transparent_black(),
                        local_player: cx.theme().players().local(),
                        text: Self::text_style(cx),
                        syntax: cx.theme().syntax().clone(),
                        inlay_hints_style: editor::make_inlay_hints_style(cx),
                        ..Default::default()
                    },
                )
                .with_placeholder_color(crate::ui::placeholder_color(
                    cx.theme().colors().panel_background,
                    cx,
                ))
            });
        let context = self.editor_context_strip(cx);
        let details = self.attachment_details(cx);
        if attachments.is_some() || context.is_some() || details.is_some() {
            v_flex()
                .w_full()
                .min_w_0()
                .flex_1()
                .gap_1()
                .children(context)
                .children(details)
                .when_some(attachments, |column, strip| {
                    column.child(div().w_full().min_w_0().flex_none().pr_3().child(strip))
                })
                .child(editor)
                .into_any_element()
        } else {
            editor.into_any_element()
        }
    }
}

pub struct MessageEditorAddon {}

impl MessageEditorAddon {
    pub fn new() -> Self {
        Self {}
    }
}

impl Addon for MessageEditorAddon {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }

    fn to_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    fn extend_key_context(&self, key_context: &mut KeyContext, cx: &App) {
        let settings = agent_settings::AgentSettings::get_global(cx);
        if settings.use_modifier_to_send {
            key_context.add("use_modifier_to_send");
        }
    }
}

/// Walks the editor's creases in order, interleaving plain-text chunks from
/// `text` with mention blocks produced from `resolve`.
fn build_chunks_from_creases(
    text: &str,
    crease_snapshot: &CreaseSnapshot,
    buffer_snapshot: &MultiBufferSnapshot,
    supports_embedded_context: bool,
    mut resolve: impl FnMut(&CreaseId) -> Option<(MentionUri, Option<Mention>)>,
) -> (Vec<acp_v2::ContentBlock>, Vec<Entity<Buffer>>) {
    let mut ix = text
        .char_indices()
        .find(|(_, c)| !c.is_whitespace())
        .map_or(text.len(), |(i, _)| i);
    let mut chunks = Vec::new();
    let mut tracked_buffers = Vec::new();

    for (crease_id, crease) in crease_snapshot.creases() {
        let Some((uri, mention)) = resolve(&crease_id) else {
            continue;
        };
        let crease_range = crease.range().to_offset(buffer_snapshot);
        if crease_range.start.0 > ix {
            chunks.push(text[ix..crease_range.start.0].into());
        }
        if let Some(mention) = mention.as_ref() {
            chunks.push(mention_to_content_block(
                &uri,
                mention,
                supports_embedded_context,
                &mut tracked_buffers,
            ));
        }
        ix = crease_range.end.0;
    }

    if ix < text.len() {
        let last_chunk = text[ix..].trim_end().to_owned();
        if !last_chunk.is_empty() {
            chunks.push(last_chunk.into());
        }
    }
    (chunks, tracked_buffers)
}

fn image_preview_task_for_mention(
    mention: &Mention,
) -> Option<futures::future::Shared<Task<Result<Arc<Image>, String>>>> {
    let Mention::Image(mention_image) = mention else {
        return None;
    };
    let format = ImageFormat::from_mime_type(mention_image.mime_type.as_ref())?;

    let bytes =
        match base64::engine::general_purpose::STANDARD.decode(mention_image.data.as_bytes()) {
            Ok(bytes) => bytes,
            Err(error) => {
                log::error!("failed to decode image mention: {error}");
                return None;
            }
        };

    Some(
        Task::ready(Ok::<Arc<Image>, String>(Arc::new(Image::from_bytes(
            format, bytes,
        ))))
        .shared(),
    )
}

fn mention_to_content_block(
    uri: &MentionUri,
    mention: &Mention,
    supports_embedded_context: bool,
    tracked_buffers: &mut Vec<Entity<Buffer>>,
) -> acp_v2::ContentBlock {
    match mention {
        Mention::Text {
            content,
            tracked_buffers: mention_tracked_buffers,
            symbol_origin,
        } => {
            tracked_buffers.extend(mention_tracked_buffers.iter().cloned());
            if supports_embedded_context {
                acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource::new(
                    acp_v2::EmbeddedResourceResource::TextResourceContents(
                        acp_v2::TextResourceContents::new(
                            content.clone(),
                            uri.to_uri().to_string(),
                        )
                        .meta(symbol_origin.as_ref().map(|origin| {
                            acp_v2::Meta::from_iter([(
                                context::SYMBOL_ORIGIN_KEY.to_owned(),
                                serde_json::Value::String(origin.clone()),
                            )])
                        })),
                    ),
                ))
            } else {
                acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new(
                    uri.name(),
                    uri.to_uri().to_string(),
                ))
            }
        }
        Mention::Image(mention_image) => acp_v2::ContentBlock::Image(
            acp_v2::ImageContent::new(mention_image.data.clone(), mention_image.mime_type.clone())
                .uri(match uri {
                    MentionUri::File { .. } | MentionUri::PastedImage { .. } => {
                        Some(uri.to_uri().to_string())
                    }
                    other => {
                        debug_panic!("unexpected mention uri for image: {:?}", other);
                        None
                    }
                }),
        ),
        Mention::Link => acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new(
            uri.name(),
            uri.to_uri().to_string(),
        )),
    }
}

/// Parses markdown mention links in the format `[@name](uri)` from text.
/// Returns a vector of (range, MentionUri) pairs where range is the byte range in the text.
fn parse_mention_links(text: &str, path_style: PathStyle) -> Vec<(Range<usize>, MentionUri)> {
    let mut mentions = Vec::new();
    let mut search_start = 0;

    while let Some(link_start) = text[search_start..].find("[@") {
        let absolute_start = search_start + link_start;

        // Find the matching closing bracket for the name, handling nested brackets.
        // Start at the '[' character so find_matching_bracket can track depth correctly.
        let Some(name_end) = find_matching_bracket(&text[absolute_start..], '[', ']') else {
            search_start = absolute_start + 2;
            continue;
        };
        let name_end = absolute_start + name_end;

        // Check for opening parenthesis immediately after
        if text.get(name_end + 1..name_end + 2) != Some("(") {
            search_start = name_end + 1;
            continue;
        }

        // Find the matching closing parenthesis for the URI, handling nested parens
        let uri_start = name_end + 2;
        let Some(uri_end_relative) = find_matching_bracket(&text[name_end + 1..], '(', ')') else {
            search_start = uri_start;
            continue;
        };
        let uri_end = name_end + 1 + uri_end_relative;
        let link_end = uri_end + 1;

        let uri_str = &text[uri_start..uri_end];

        // Try to parse the URI as a MentionUri
        if let Ok(mention_uri) = MentionUri::parse(uri_str, path_style) {
            mentions.push((absolute_start..link_end, mention_uri));
        }

        search_start = link_end;
    }

    mentions
}

/// Finds the position of the matching closing bracket, handling nested brackets.
/// The input `text` should start with the opening bracket.
/// Returns the index of the matching closing bracket relative to `text`.
fn find_matching_bracket(text: &str, open: char, close: char) -> Option<usize> {
    let mut depth = 0;
    for (index, character) in text.char_indices() {
        if character == open {
            depth += 1;
        } else if character == close {
            depth -= 1;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::{ops::Range, path::Path, path::PathBuf, rc::Rc, sync::Arc};

    use super::PromptLocalCommand;
    use acp_thread::{AgentDescriptionFormat, MentionUri};
    use agent_client_protocol::v2::schema as acp_v2;
    use base64::Engine as _;
    use editor::{
        AnchorRangeExt as _, Editor, EditorMode, MultiBufferOffset, SelectionEffects,
        actions::{Cut, Paste, Redo, Undo},
    };
    use ide_ai::{ThreadStore, outline};

    use fs::FakeFs;
    use futures::{FutureExt as _, StreamExt as _};
    use gpui::{
        AppContext, ClipboardEntry, ClipboardItem, Entity, EntityInputHandler, EventEmitter,
        ExternalPaths, FocusHandle, Focusable, Task, TestAppContext, VisualContext,
        VisualTestContext,
    };
    use language_model::LanguageModelRegistry;
    use lsp::{CompletionContext, CompletionTriggerKind};
    use parking_lot::RwLock;
    use project::{AgentId, CompletionIntent, Project, ProjectPath};
    use serde_json::{Value, json};

    use text::Point;
    use ui::{App, Context, IntoElement, Render, SharedString, Window};
    use util::{path, paths::PathStyle, rel_path::rel_path};
    use workspace::{AppState, Item, MultiWorkspace, Workspace};

    use crate::completion_provider::{AgentContextSelection, AvailableSkill, PromptContextType};
    use crate::{
        conversation_view::tests::init_test,
        mention_set::insert_crease_for_mention,
        message_editor::{
            Mention, MessageEditor, MessageEditorEvent, SessionCapabilities, parse_mention_links,
        },
    };

    #[gpui::test]
    fn composer_respects_agent_buffer_font_overrides(cx: &mut TestAppContext) {
        use gpui::{UpdateGlobal as _, px};
        init_test(cx);
        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content.theme.agent_buffer_font_family =
                        Some("Luma Test Mono".to_string().into());
                    content.theme.agent_buffer_font_size = Some(19_f32.into());
                });
            });
            let style = MessageEditor::text_style(cx);
            assert_eq!(style.font_family, "Luma Test Mono");
            assert_eq!(style.font_size.to_pixels(px(16.)), px(19.));
        });
    }

    #[test]
    fn test_session_capabilities_keep_commands_and_skills_separate() {
        let skill_file_path = PathBuf::from("/tmp/SKILL.md");
        let skill = AvailableSkill {
            name: "deploy".into(),
            description: "Deploy the app".into(),
            source: "".into(),
            skill_file_path: skill_file_path.clone(),
            warning: None,
        };
        let session_capabilities = SessionCapabilities::new(
            AgentDescriptionFormat::PlainText,
            acp_v2::PromptCapabilities::default(),
            vec![acp_v2::AvailableCommand::Command(acp_v2::Command::new(
                "help", "Get help",
            ))],
            vec![skill],
        );

        assert_eq!(session_capabilities.completion_commands().len(), 1);
        assert!(session_capabilities.claims_keyword("help"));
        assert!(session_capabilities.claims_keyword("deploy"));
        assert!(!session_capabilities.claims_keyword("helpful"));
        let skills = session_capabilities.completion_skills();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name.as_ref(), "deploy");
        assert_eq!(skills[0].skill_file_path, skill_file_path);
    }

    #[test]
    fn replaced_command_descriptions_keep_the_connections_format() {
        use project::lsp_store::CompletionDocumentation;

        for format in [
            AgentDescriptionFormat::PlainText,
            AgentDescriptionFormat::Markdown,
        ] {
            let mut capabilities =
                SessionCapabilities::new(format, Default::default(), vec![], vec![]);
            let source = "**Read** [docs](https://example.org)";
            capabilities.set_available_commands(vec![acp_v2::AvailableCommand::Command(
                acp_v2::Command::new("read", source),
            )]);
            let commands = capabilities.completion_commands();
            let [command] = commands.as_slice() else {
                panic!("one command")
            };
            match (format, &command.documentation) {
                (
                    AgentDescriptionFormat::Markdown,
                    CompletionDocumentation::NonInteractiveMarkdown(text),
                )
                | (
                    AgentDescriptionFormat::PlainText,
                    CompletionDocumentation::MultiLinePlainText(text),
                ) => assert_eq!(text, source),
                _ => panic!("incorrect completion documentation format"),
            }
        }
    }

    #[test]
    fn test_completion_commands_derive_category_from_meta() {
        let session_capabilities = SessionCapabilities::new(
            AgentDescriptionFormat::PlainText,
            acp_v2::PromptCapabilities::default(),
            vec![
                acp_v2::AvailableCommand::Command(
                    acp_v2::Command::new("compact", "Built-in").meta(
                        acp_thread::meta_with_command_category(acp_thread::CommandCategory::Native),
                    ),
                ),
                acp_v2::AvailableCommand::Command(acp_v2::Command::new("deploy", "MCP").meta(
                    acp_thread::meta_with_command_category(acp_thread::CommandCategory::Mcp),
                )),
                // No category meta: this is how external ACP agents' commands
                // arrive, and they should group on their own.
                acp_v2::AvailableCommand::Command(acp_v2::Command::new("help", "External")),
            ],
            Vec::new(),
        );

        let commands = session_capabilities.completion_commands();
        let category = |name: &str| {
            commands
                .iter()
                .find(|command| command.name.as_ref() == name)
                .unwrap()
                .category
        };
        assert_eq!(
            category("compact"),
            Some(acp_thread::CommandCategory::Native)
        );
        assert_eq!(category("deploy"), Some(acp_thread::CommandCategory::Mcp));
        assert_eq!(category("help"), None);
    }

    #[test]
    fn test_only_command_entries_are_slash_commands() {
        let commands: Vec<acp_v2::AvailableCommand> = serde_json::from_value(json!([
            {"type": "command", "name": "help", "description": "Get help"},
            {"type": "_future_kind", "name": "future", "description": "Future command",
                "input": {"type": "text", "hint": "not a known input"}},
            {"type": "skill", "name": "pdf", "description": "Read PDFs"},
        ]))
        .expect("unknown command kinds parse");
        let mut session_capabilities = SessionCapabilities::new(
            AgentDescriptionFormat::Markdown,
            acp_v2::PromptCapabilities::default(),
            commands.clone(),
            Vec::new(),
        );

        let [command] = session_capabilities
            .completion_commands()
            .try_into()
            .unwrap_or_else(|commands: Vec<_>| {
                panic!("expected one command, got {}", commands.len())
            });
        assert_eq!(command.name.as_ref(), "help");

        session_capabilities.set_available_commands(commands[1..].to_vec());
        assert!(session_capabilities.completion_commands().is_empty());
        assert!(!session_capabilities.has_slash_completions());
        MessageEditor::validate_slash_commands(
            "/future",
            session_capabilities.available_commands(),
            session_capabilities.available_skills(),
            &AgentId::from("Zed"),
        )
        .expect_err("other command kinds are not invoked as slash commands");
    }

    #[test]
    fn test_validate_slash_commands_accepts_scope_qualified_skill() {
        let agent_id = AgentId::from("Zed");
        let make_skill = |name: &str, source: &str| AvailableSkill {
            name: name.into(),
            description: "desc".into(),
            source: source.into(),
            skill_file_path: PathBuf::from(format!("/tmp/{source}-{name}/SKILL.md")),
            warning: None,
        };

        // Global skills carry an empty scope (so the popup inserts
        // `/:<name>`); project-local skills carry their worktree root
        // name. The empty-scope encoding means a worktree literally
        // named `global` no longer collides with the global source.
        let commands = vec![acp_v2::AvailableCommand::Command(acp_v2::Command::new(
            "help", "Get help",
        ))];
        let skills = vec![make_skill("deploy", ""), make_skill("deploy", "zed")];
        let no_skills = Vec::new();

        // Bare name still works (current behavior — the resolver
        // applies project-overrides-global for unqualified commands).
        MessageEditor::validate_slash_commands("/deploy", &commands, &skills, &agent_id)
            .expect("bare /deploy should validate when a skill named `deploy` exists");
        MessageEditor::validate_slash_commands("/zed:deploy", &commands, &no_skills, &agent_id)
            .expect_err("scope-qualified skills should require a first-class available skill");

        // Scope-qualified forms both validate, each pointing at the
        // matching source. `/:<name>` is the qualified form for a
        // global skill; `/<worktree>:<name>` is the qualified form
        // for a project-local skill.
        MessageEditor::validate_slash_commands("/:deploy", &commands, &skills, &agent_id)
            .expect("/:deploy should validate when a global skill named `deploy` exists");
        MessageEditor::validate_slash_commands("/zed:deploy", &commands, &skills, &agent_id).expect(
            "/zed:deploy should validate when a project skill named `deploy` exists in the `zed` worktree",
        );

        // Hand-typed `/global:<name>` is NOT an alias for `/:<name>`.
        // It looks for a project-local skill from a worktree named
        // `global`, and fails when no such worktree skill exists.
        MessageEditor::validate_slash_commands("/global:deploy", &commands, &skills, &agent_id)
            .expect_err(
                "/global:deploy should fail when no worktree named `global` has a `deploy` skill",
            );

        // The `:` separator is what distinguishes a skill scope from
        // an MCP server prefix — the dotted form `/zed.deploy` is an
        // MCP-style lookup, which doesn't match here.
        MessageEditor::validate_slash_commands("/zed.deploy", &commands, &skills, &agent_id)
            .expect_err("/zed.deploy (dotted) should be treated as an MCP-style prefix and fail");

        // Wrong scope is rejected so the resolver doesn't silently
        // fall through when the user meant a skill. `zed:help` looks
        // like a skill scope qualifier but no skill named `help`
        // exists in the `zed` worktree (it's an MCP command).
        let err =
            MessageEditor::validate_slash_commands("/zed:help", &commands, &skills, &agent_id)
                .expect_err(
                    "/zed:help should fail — `help` is an MCP command, not a worktree skill",
                );
        let err_message = err.to_string();
        assert!(
            err_message.contains("/zed:help"),
            "error should mention the typed command: {err_message}"
        );
        // Error listing shows qualified forms for skills so users see
        // the exact text the popup would have inserted. Globals
        // render with an empty scope as `/:<name>`.
        assert!(
            err_message.contains("/:deploy"),
            "error listing should show qualified global form: {err_message}"
        );
        assert!(
            err_message.contains("/zed:deploy"),
            "error listing should show qualified worktree form: {err_message}"
        );
        assert!(
            err_message.contains("/help"),
            "error listing should still show bare MCP commands: {err_message}"
        );

        // Slashes that appear mid-text (paths, URLs, pasted logs)
        // should NOT be validated as commands.
        MessageEditor::validate_slash_commands(
            "check /docs for info",
            &commands,
            &skills,
            &agent_id,
        )
        .expect("mid-text /docs should not be treated as a slash command");

        MessageEditor::validate_slash_commands(
            "see /usr/local/bin/foo",
            &commands,
            &skills,
            &agent_id,
        )
        .expect("file paths containing slashes should not trigger validation");
    }

    #[test]
    fn test_parse_mention_links() {
        // Single file mention
        let text = "[@bundle-mac](file:///Users/test/zed/script/bundle-mac)";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 1);
        assert_eq!(mentions[0].0, 0..text.len());
        assert!(matches!(mentions[0].1, MentionUri::File { .. }));

        // Multiple mentions
        let text = "Check [@file1](file:///path/to/file1) and [@file2](file:///path/to/file2)!";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 2);

        // Text without mentions
        let text = "Just some regular text without mentions";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 0);

        // Malformed mentions (should be skipped)
        let text = "[@incomplete](invalid://uri) and [@missing](";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 0);

        // Mixed content with valid mention
        let text = "Before [@valid](file:///path/to/file) after";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 1);
        assert_eq!(mentions[0].0.start, 7);

        // HTTP URL mention (Fetch)
        let text = "Check out [@docs](https://example.com/docs) for more info";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 1);
        assert!(matches!(mentions[0].1, MentionUri::Fetch { .. }));

        // Directory mention (trailing slash)
        let text = "[@src](file:///path/to/src/)";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 1);
        assert!(matches!(mentions[0].1, MentionUri::Directory { .. }));

        // Multiple different mention types
        let text = "File [@f](file:///a) and URL [@u](https://b.com) and dir [@d](file:///c/)";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 3);
        assert!(matches!(mentions[0].1, MentionUri::File { .. }));
        assert!(matches!(mentions[1].1, MentionUri::Fetch { .. }));
        assert!(matches!(mentions[2].1, MentionUri::Directory { .. }));

        // Adjacent mentions without separator
        let text = "[@a](file:///a)[@b](file:///b)";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 2);

        // Regular markdown link (not a mention) should be ignored
        let text = "[regular link](https://example.com)";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 0);

        // Incomplete mention link patterns
        let text = "[@name] without url and [@name( malformed";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 0);

        // Nested brackets in name portion
        let text = "[@name [with brackets]](file:///path/to/file)";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 1);
        assert_eq!(mentions[0].0, 0..text.len());

        // Deeply nested brackets
        let text = "[@outer [inner [deep]]](file:///path)";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 1);

        // Unbalanced brackets should fail gracefully
        let text = "[@unbalanced [bracket](file:///path)";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 0);

        // Nested parentheses in URI (common in URLs with query params)
        let text = "[@wiki](https://en.wikipedia.org/wiki/Rust_(programming_language))";
        let mentions = parse_mention_links(text, PathStyle::local());
        assert_eq!(mentions.len(), 1);
        if let MentionUri::Fetch { url } = &mentions[0].1 {
            assert!(url.as_str().contains("Rust_(programming_language)"));
        } else {
            panic!("Expected Fetch URI");
        }
    }

    #[gpui::test]
    async fn test_at_mention_removal(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file": ""})).await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        super::context::trust_for_test(&project, cx);

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = None;

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                )
            })
        });
        let editor = message_editor.update(cx, |message_editor, _| message_editor.editor.clone());

        cx.run_until_parked();

        let completions = editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello @file ", window, cx);
            let buffer = editor.buffer().read(cx).as_singleton().unwrap();
            let completion_provider = editor.completion_provider().unwrap();
            completion_provider.completions(
                &buffer,
                text::Anchor::max_for_buffer(buffer.read(cx).remote_id()),
                CompletionContext {
                    trigger_kind: CompletionTriggerKind::TRIGGER_CHARACTER,
                    trigger_character: Some("@".into()),
                },
                window,
                cx,
            )
        });
        let [_, completion]: [_; 2] = completions
            .await
            .unwrap()
            .into_iter()
            .flat_map(|response| response.completions)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();

        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let range = snapshot
                .buffer_anchor_range_to_anchor_range(completion.replace_range)
                .unwrap();
            editor.edit([(range, completion.new_text)], cx);
            (completion.confirm.unwrap())(CompletionIntent::Complete, window, cx);
        });

        cx.run_until_parked();

        // Backspace over the inserted crease (and the following space).
        editor.update_in(cx, |editor, window, cx| {
            editor.backspace(&Default::default(), window, cx);
            editor.backspace(&Default::default(), window, cx);
        });

        let (content, _) = message_editor
            .update(cx, |message_editor, cx| message_editor.contents(false, cx))
            .await
            .unwrap();

        // We don't send a resource link for the deleted crease.
        pretty_assertions::assert_matches!(content.as_slice(), [acp_v2::ContentBlock::Text { .. }]);
    }

    #[gpui::test]
    async fn test_slash_command_validation(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/test",
            json!({
                ".zed": {
                    "tasks.json": r#"[{"label": "test", "command": "echo"}]"#
                },
                "src": {
                    "main.rs": "fn main() {}",
                },
            }),
        )
        .await;

        let project = Project::test(fs.clone(), ["/test".as_ref()], cx).await;
        let thread_store = None;
        let session_capabilities = Arc::new(RwLock::new(SessionCapabilities::from_acp_commands(
            acp_v2::PromptCapabilities::default(),
            vec![],
        )));

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let workspace_handle = workspace.downgrade();
        let message_editor = workspace.update_in(cx, |_, window, cx| {
            cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle.clone(),
                    project.downgrade(),
                    thread_store.clone(),
                    session_capabilities.clone(),
                    "Claude Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                )
            })
        });
        let editor = message_editor.update(cx, |message_editor, _| message_editor.editor.clone());

        // Test that slash commands fail when no available_commands are set (empty list means no commands supported)
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("/file test.txt", window, cx);
        });

        let contents_result = message_editor
            .update(cx, |message_editor, cx| message_editor.contents(false, cx))
            .await;

        // Should fail because available_commands is empty (no commands supported)
        assert!(contents_result.is_err());
        let error_message = contents_result.unwrap_err().to_string();
        assert!(error_message.contains("is not a recognized command in Claude Agent"));
        assert!(error_message.contains("Available commands for Claude Agent: none"));

        // Now simulate Claude providing its list of available commands (which doesn't include file)
        session_capabilities.write().set_available_commands(vec![
            acp_v2::AvailableCommand::Command(acp_v2::Command::new("help", "Get help")),
        ]);

        // Test that unsupported slash commands trigger an error when we have a list of available commands
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("/file test.txt", window, cx);
        });

        let contents_result = message_editor
            .update(cx, |message_editor, cx| message_editor.contents(false, cx))
            .await;

        assert!(contents_result.is_err());
        let error_message = contents_result.unwrap_err().to_string();
        assert!(error_message.contains("is not a recognized command in Claude Agent"));
        assert!(error_message.contains("/file"));
        assert!(error_message.contains("Available commands for Claude Agent: /help"));

        // Test that supported commands work fine
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("/help", window, cx);
        });

        let contents_result = message_editor
            .update(cx, |message_editor, cx| message_editor.contents(false, cx))
            .await;

        // Should succeed because /help is in available_commands
        assert!(contents_result.is_ok());

        // Test that regular text works fine
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello Claude!", window, cx);
        });

        let (content, _) = message_editor
            .update(cx, |message_editor, cx| message_editor.contents(false, cx))
            .await
            .unwrap();

        assert_eq!(content.len(), 1);
        if let acp_v2::ContentBlock::Text(text) = &content[0] {
            assert_eq!(text.text, "Hello Claude!");
        } else {
            panic!("Expected ContentBlock::Text");
        }

        // Test that @ mentions still work
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Check this @", window, cx);
        });

        // The @ mention functionality should not be affected
        let (content, _) = message_editor
            .update(cx, |message_editor, cx| message_editor.contents(false, cx))
            .await
            .unwrap();

        assert_eq!(content.len(), 1);
        if let acp_v2::ContentBlock::Text(text) = &content[0] {
            assert_eq!(text.text, "Check this @");
        } else {
            panic!("Expected ContentBlock::Text");
        }
    }

    struct MessageEditorItem(Entity<MessageEditor>);

    impl Item for MessageEditorItem {
        type Event = ();

        fn include_in_nav_history() -> bool {
            false
        }

        fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
            "Test".into()
        }
    }

    impl EventEmitter<()> for MessageEditorItem {}

    impl Focusable for MessageEditorItem {
        fn focus_handle(&self, cx: &App) -> FocusHandle {
            self.0.read(cx).focus_handle(cx)
        }
    }

    impl Render for MessageEditorItem {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.0.clone().into_any_element()
        }
    }

    #[gpui::test]
    async fn test_completion_provider_commands(cx: &mut TestAppContext) {
        init_test(cx);

        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        let project = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        let thread_store = None;
        let session_capabilities = Arc::new(RwLock::new(SessionCapabilities::from_acp_commands(
            acp_v2::PromptCapabilities::default(),
            vec![
                acp_v2::AvailableCommand::Command(acp_v2::Command::new(
                    "quick-math",
                    "2 + 2 = 4 - 1 = 3",
                )),
                acp_v2::AvailableCommand::Command(
                    acp_v2::Command::new("say-hello", "Say hello to whoever you want").input(
                        acp_v2::AvailableCommandInput::Text(acp_v2::TextCommandInput::new(
                            "<name>",
                        )),
                    ),
                ),
            ],
        )));

        let editor = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    thread_store.clone(),
                    session_capabilities.clone(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        max_lines: None,
                        min_lines: 1,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            message_editor.read(cx).editor().clone()
        });

        cx.simulate_input("/");

        editor.update_in(&mut cx, |editor, window, cx| {
            assert_eq!(editor.text(cx), "/");
            assert!(editor.has_visible_completions_menu());

            assert_eq!(
                current_completion_labels_with_documentation(editor),
                &[
                    ("quick-math".into(), "2 + 2 = 4 - 1 = 3".into()),
                    ("say-hello".into(), "Say hello to whoever you want".into())
                ]
            );
            editor.set_text("", window, cx);
        });

        cx.simulate_input("/qui");

        editor.update_in(&mut cx, |editor, window, cx| {
            assert_eq!(editor.text(cx), "/qui");
            assert!(editor.has_visible_completions_menu());

            assert_eq!(
                current_completion_labels_with_documentation(editor),
                &[("quick-math".into(), "2 + 2 = 4 - 1 = 3".into())]
            );
            editor.set_text("", window, cx);
        });

        editor.update_in(&mut cx, |editor, window, cx| {
            assert!(editor.has_visible_completions_menu());
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        cx.run_until_parked();

        editor.update_in(&mut cx, |editor, window, cx| {
            assert_eq!(editor.display_text(cx), "/quick-math ");
            assert!(!editor.has_visible_completions_menu());
            editor.set_text("", window, cx);
        });

        cx.simulate_input("/say");

        editor.update_in(&mut cx, |editor, _window, cx| {
            assert_eq!(editor.display_text(cx), "/say");
            assert!(editor.has_visible_completions_menu());

            assert_eq!(
                current_completion_labels_with_documentation(editor),
                &[("say-hello".into(), "Say hello to whoever you want".into())]
            );
        });

        editor.update_in(&mut cx, |editor, window, cx| {
            assert!(editor.has_visible_completions_menu());
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        cx.run_until_parked();

        editor.update_in(&mut cx, |editor, _window, cx| {
            assert_eq!(editor.text(cx), "/say-hello ");
            assert_eq!(editor.display_text(cx), "/say-hello <name>");
            assert!(!editor.has_visible_completions_menu());
        });

        cx.simulate_input("GPT5");

        cx.run_until_parked();

        editor.update_in(&mut cx, |editor, window, cx| {
            assert_eq!(editor.text(cx), "/say-hello GPT5");
            assert_eq!(editor.display_text(cx), "/say-hello GPT5");
            assert!(!editor.has_visible_completions_menu());

            // Delete argument
            for _ in 0..5 {
                editor.backspace(&editor::actions::Backspace, window, cx);
            }
        });

        cx.run_until_parked();

        editor.update_in(&mut cx, |editor, window, cx| {
            assert_eq!(editor.text(cx), "/say-hello");
            // Hint is visible because argument was deleted
            assert_eq!(editor.display_text(cx), "/say-hello <name>");

            // Delete last command letter
            editor.backspace(&editor::actions::Backspace, window, cx);
        });

        cx.run_until_parked();

        editor.update_in(&mut cx, |editor, _window, cx| {
            // Hint goes away once command no longer matches an available one
            assert_eq!(editor.text(cx), "/say-hell");
            assert_eq!(editor.display_text(cx), "/say-hell");
            assert!(!editor.has_visible_completions_menu());
        });
    }

    /// Local commands set via `set_local_commands` must surface in the
    /// slash-command popup, and confirming one must emit
    /// `MessageEditorEvent::LocalCommandInvoked` (so `ThreadView` can run the
    /// corresponding action) without leaving the `/keyword` in the editor.
    #[gpui::test]
    async fn test_local_commands_complete_and_emit_event(cx: &mut TestAppContext) {
        init_test(cx);

        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        let project = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        let session_capabilities = Arc::new(RwLock::new(SessionCapabilities::from_acp_commands(
            acp_v2::PromptCapabilities::default(),
            Vec::new(),
        )));

        let (message_editor, editor) = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    None,
                    session_capabilities.clone(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        max_lines: None,
                        min_lines: 1,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            let editor = message_editor.read(cx).editor().clone();
            (message_editor, editor)
        });

        message_editor.read_with(&cx, |message_editor, _| {
            message_editor.set_local_commands(vec![
                PromptLocalCommand::ThumbsUp,
                PromptLocalCommand::ThumbsDown,
            ]);
        });

        let invoked = Rc::new(std::cell::RefCell::new(Vec::new()));
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&message_editor, {
                let invoked = invoked.clone();
                move |_editor, event, _cx| {
                    if let MessageEditorEvent::LocalCommandInvoked(command) = event {
                        invoked.borrow_mut().push(*command);
                    }
                }
            })
        });

        // `/helpful` would fuzzy-match both commands ("helpful" is a
        // subsequence of "not-helpful"), so drive the unambiguous keyword.
        cx.simulate_input("/not-helpful");
        cx.run_until_parked();

        editor.read_with(&cx, |editor, _| {
            assert!(editor.has_visible_completions_menu());
            assert_eq!(
                current_completion_labels(editor),
                &[PromptLocalCommand::ThumbsDown.menu_label()],
            );
        });

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        cx.run_until_parked();

        editor.read_with(&cx, |editor, cx| {
            // The `/keyword` text is removed when a local command is confirmed.
            assert_eq!(editor.text(cx), "");
            assert!(!editor.has_visible_completions_menu());
        });

        assert_eq!(
            invoked.borrow().as_slice(),
            &[PromptLocalCommand::ThumbsDown],
        );
    }

    /// Opening slash-command autocomplete must emit
    /// [`MessageEditorEvent::SlashAutocompleteOpened`]. `ThreadView`
    /// subscribes to that event to fire the global-skills scan trigger
    /// (see `ide_ai::observe_skills`); without the
    /// event the trigger never runs and lazily-discovered skills never
    /// appear in autocomplete.
    #[gpui::test]
    async fn test_slash_autocomplete_emits_opened_event(cx: &mut TestAppContext) {
        init_test(cx);

        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        let project = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
        let markdown = language::markdown_lang();
        project.read_with(cx, |project, _| project.languages().add(markdown.clone()));
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        let session_capabilities = Arc::new(RwLock::new(SessionCapabilities::new(
            AgentDescriptionFormat::PlainText,
            acp_v2::PromptCapabilities::default(),
            vec![acp_v2::AvailableCommand::Command(acp_v2::Command::new(
                "hello",
                "Say hello",
            ))],
            vec![AvailableSkill {
                name: "deploy".into(),
                description: "Deploy the app".into(),
                source: "".into(),
                skill_file_path: PathBuf::from("SKILL.md"),
                warning: None,
            }],
        )));

        // Track every event emitted by the message editor across the
        // lifetime of the test. We expect to see Focus (from the focus
        // call below) and SlashAutocompleteOpened (from typing "/").
        let received_events: Arc<parking_lot::Mutex<Vec<MessageEditorEvent>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));

        let collapsed = EditorMode::AutoHeight {
            max_lines: None,
            min_lines: 1,
        };
        let message_editor = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    None,
                    session_capabilities.clone(),
                    "Test Agent".into(),
                    "Test",
                    collapsed.clone(),
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });

            let received_events = received_events.clone();
            cx.subscribe(
                &message_editor,
                move |_editor: &mut Workspace, _, event: &MessageEditorEvent, _cx| {
                    received_events.lock().push(event.clone());
                },
            )
            .detach();

            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            message_editor
        });

        let editor =
            message_editor.read_with(&cx, |message_editor, _| message_editor.editor().clone());
        cx.run_until_parked();
        for mode in [collapsed.clone(), EditorMode::full(), collapsed] {
            message_editor.update(&mut cx, |message_editor, cx| {
                message_editor.set_mode(mode.clone(), cx)
            });
            cx.simulate_input("/");
            editor.update_in(&mut cx, |editor, window, cx| {
                assert_eq!(editor.mode(), &mode);
                assert!(
                    editor
                        .language_at(Point::default(), cx)
                        .is_some_and(|language| Arc::ptr_eq(&language, &markdown))
                );
                assert_eq!(editor.text(cx), "/");
                assert!(
                    !editor
                        .key_context(window, cx)
                        .contains("markdown_slash_menu"),
                    "{mode:?}"
                );
                assert!(editor.has_visible_completions_menu());
                let mut labels = current_completion_labels(editor);
                labels.sort();
                assert_eq!(labels, ["deploy", "hello"]);
                editor.cancel(&editor::actions::Cancel, window, cx);
                editor.clear(window, cx);
            });
        }

        let events = received_events.lock();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, MessageEditorEvent::SlashAutocompleteOpened)),
            "expected SlashAutocompleteOpened to have been emitted; saw events: {events:?}",
        );
    }

    async fn offline_symbol_editor(
        cx: &mut TestAppContext,
        prefix: &str,
    ) -> (
        Entity<MessageEditor>,
        Entity<Editor>,
        Entity<Project>,
        VisualTestContext,
    ) {
        init_test(cx);
        let (message, editor, mut cx) = setup_paste_test_message_editor(
            json!({"queue.rs": "pub struct DeliveryQueue; pub struct Adjacent;\n"}),
            cx,
        )
        .await;
        let project = message.update(&mut cx, |message, _| {
            message
                .session_capabilities
                .write()
                .set_prompt_capabilities(
                    acp_v2::PromptCapabilities::new()
                        .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                );
            message.project.upgrade().expect("local project")
        });
        project.read_with(&cx, |project, _| {
            project.languages().add(language::rust_lang())
        });
        let _index =
            cx.update(|_, cx| project::symbol_index::SymbolIndex::shared(project.clone(), cx));
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(400));
        cx.run_until_parked();
        cx.simulate_input(&format!("{prefix}@symbol DeliveryQueue"));
        editor.read_with(&cx, |editor, _| {
            assert_eq!(
                current_completion_labels(editor),
                &["DeliveryQueue queue.rs L1"]
            );
        });
        (message, editor, project, cx)
    }

    fn symbol_resource(blocks: &mut [acp_v2::ContentBlock]) -> &mut acp_v2::TextResourceContents {
        let Some(acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource {
            resource: acp_v2::EmbeddedResourceResource::TextResourceContents(resource),
            ..
        })) = blocks.last_mut()
        else {
            panic!("expected symbol resource");
        };
        resource
    }

    #[gpui::test]
    async fn symbol_attachment_pins_exact_declaration_and_rejects_replacement(
        cx: &mut TestAppContext,
    ) {
        let (message, editor, project, mut cx) = offline_symbol_editor(cx, "说明 ").await;
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });
        cx.run_until_parked();
        let (mut queued, buffers) = message
            .update(&mut cx, |message, cx| message.contents(false, cx))
            .await
            .expect("offline attachment");
        assert_eq!(queued.len(), 2);
        assert_eq!(
            symbol_resource(&mut queued).text,
            "pub struct DeliveryQueue;"
        );
        let source = buffers.first().expect("source buffer");
        source.update(&mut cx, |buffer, cx| {
            buffer.edit([(0..buffer.len(), "pub struct RevisedQueue;")], None, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            message
                .update(&mut cx, |message, cx| message.contents(false, cx))
                .await
                .expect("frozen after edit")
                .0,
            queued
        );
        message.update_in(&mut cx, |message, window, cx| {
            let mut stripped = queued.clone();
            symbol_resource(&mut stripped).meta = None;
            assert!(
                message.validate_context(&stripped, cx).is_err(),
                "a queued symbol cannot lose all provenance"
            );
            let mut altered = queued.clone();
            symbol_resource(&mut altered).text.push_str("unexpected");
            assert!(message.validate_context(&altered, cx).is_err());
            let mut renamed = queued.clone();
            let resource = symbol_resource(&mut renamed);
            resource.uri = resource.uri.replace("DeliveryQueue", "Adjacent");
            assert!(message.validate_context(&renamed, cx).is_err());
            let mut damaged = queued.clone();
            symbol_resource(&mut damaged)
                .meta
                .as_mut()
                .expect("symbol provenance")
                .insert(super::context::SYMBOL_ORIGIN_KEY.into(), Value::Null);
            assert!(message.validate_context(&damaged, cx).is_err());
            message.set_source_message(damaged, window, cx);
            assert_eq!(
                message.draft_content_blocks_snapshot(cx),
                vec!["说明 ".into()]
            );
            message.set_source_message(queued.clone(), window, cx);
            assert_eq!(message.draft_content_blocks_snapshot(cx), queued);
        });
        let fs = project.read_with(&cx, |project, _| project.fs().clone());
        fs.as_fake()
            .insert_file(
                path!("/project/queue.rs"),
                b"pub struct DeliveryQueue; pub struct Adjacent;\n".to_vec(),
            )
            .await;
        cx.run_until_parked();
        message.update(&mut cx, |message, cx| {
            assert!(
                message.validate_context(&queued, cx).is_err(),
                "same name and text, new inode"
            );
            assert_eq!(
                message.draft_content_blocks_snapshot(cx),
                vec!["说明 ".into()]
            );
        });
    }

    #[gpui::test]
    async fn symbol_attachment_rejects_stale_completion_without_losing_query(
        cx: &mut TestAppContext,
    ) {
        let (message, editor, project, mut cx) = offline_symbol_editor(cx, "说明 ").await;
        let buffer = project
            .update(&mut cx, |project, cx| {
                project.open_local_buffer(path!("/project/queue.rs"), cx)
            })
            .await
            .expect("source");
        editor.update_in(&mut cx, |editor, window, cx| {
            buffer.update(cx, |buffer, cx| {
                buffer.edit([(0..buffer.len(), "pub struct OtherQueue;")], None, cx);
            });
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
            assert!(editor.text(cx).contains("[@DeliveryQueue]"));
        });
        cx.run_until_parked();
        assert_eq!(
            message.read_with(&cx, |message, cx| message.text(cx)),
            "说明 @symbol DeliveryQueue"
        );
        assert!(mention_contents(&message, &mut cx).await.is_empty());
    }

    #[gpui::test]
    async fn test_paste_editor_selection_preserves_clipboard_bytes_without_symbol_origin(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (message, _, mut cx) =
            setup_paste_test_message_editor(json!({"queue.rs": "new file\nnew contents"}), cx)
                .await;
        let original = "先前复制的\n选区内容";
        let clipboard = ClipboardItem::new_string_with_json_metadata(
            original.to_owned(),
            vec![editor::ClipboardSelection {
                len: original.len(),
                is_entire_line: false,
                first_line_indent: 0,
                file_path: Some(path!("/project/queue.rs").into()),
                line_range: Some(0..=1),
            }],
        );
        let blocks = message
            .update_in(&mut cx, |message, window, cx| {
                message.paste_item(&clipboard, window, cx);
                message.draft_contents(cx)
            })
            .await
            .expect("explicit clipboard selection");
        let [
            acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource {
                resource: acp_v2::EmbeddedResourceResource::TextResourceContents(resource),
                ..
            }),
        ] = blocks.as_slice()
        else {
            panic!("clipboard selection");
        };
        assert_eq!(resource.text, original);
        assert!(resource.meta.is_none());
        assert!(matches!(
            MentionUri::parse(&resource.uri, PathStyle::local()),
            Ok(MentionUri::Selection { .. })
        ));
    }

    #[gpui::test]
    async fn symbol_attachment_manual_paste_retains_original_line_range(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, _, mut cx) =
            setup_paste_test_message_editor(json!({"queue.rs": "first\nsecond\nlast"}), cx).await;
        let uri = MentionUri::Symbol {
            abs_path: path!("/project/queue.rs").into(),
            name: "ManuallySelected".into(),
            line_range: 1..=1,
        };
        cx.write_to_clipboard(ClipboardItem::new_string(uri.as_link().to_string()));
        message.update_in(&mut cx, |message, window, cx| {
            message
                .session_capabilities
                .write()
                .set_prompt_capabilities(
                    acp_v2::PromptCapabilities::new()
                        .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                );
            message.paste(&Paste, window, cx);
        });
        cx.run_until_parked();
        let mut blocks = message
            .update(&mut cx, |message, cx| message.contents(false, cx))
            .await
            .expect("manual symbol")
            .0;
        assert_eq!(blocks.len(), 1);
        let resource = symbol_resource(&mut blocks);
        assert_eq!(resource.text, "second\n");
        assert!(
            super::context::restored_origin(resource).is_some(),
            "a pasted symbol must bind its own source"
        );
        let serialized = serde_json::to_value(&blocks).expect("serialize pasted symbol");
        message.update_in(&mut cx, |message, window, cx| {
            assert_eq!(message.text(cx), uri.as_link().to_string());
            message.set_source_message(
                serde_json::from_value(serialized).expect("restore pasted symbol"),
                window,
                cx,
            );
            assert_eq!(message.draft_content_blocks_snapshot(cx), blocks);
            message
                .validate_context(&blocks, cx)
                .expect("current pasted symbol");
        });
        let resource = symbol_resource(&mut blocks);
        resource.meta = None;
        assert!(resource.meta.is_none());
        let stripped = serde_json::to_value(&blocks).expect("legacy draft");
        message.update_in(&mut cx, |message, window, cx| {
            assert!(message.validate_context(&blocks, cx).is_err());
            message.set_source_message(
                serde_json::from_value(stripped).expect("draft without source"),
                window,
                cx,
            );
            assert!(message.draft_content_blocks_snapshot(cx).is_empty());
        });
        message
            .update(&mut cx, |message, cx| message.draft_contents(cx))
            .await
            .expect_err("restoring an old block cannot mint a new origin");
        message
            .update(&mut cx, |message, cx| message.contents(false, cx))
            .await
            .expect_err("a legacy symbol must be selected again");
    }

    fn pause_symbol_confirmation(
        editor: &Entity<Editor>,
        project: &Entity<Project>,
        cx: &mut VisualTestContext,
    ) -> futures::channel::oneshot::Sender<()> {
        let fs = project.read_with(cx, |project, _| project.fs().clone());
        let (resume, paused) = futures::channel::oneshot::channel();
        fs.as_fake().before_load_bytes(
            path!("/project/queue.rs"),
            Box::pin(async move {
                paused.await.expect("read resumed");
            }),
        );
        editor.update_in(cx, |editor, window, cx| {
            editor.finalize_last_transaction(cx);
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
            editor.finalize_last_transaction(cx);
        });
        cx.run_until_parked();
        resume
    }

    #[gpui::test]
    async fn symbol_attachment_failed_read_preserves_newer_input(cx: &mut TestAppContext) {
        let (message, editor, project, mut cx) = offline_symbol_editor(cx, "").await;
        let resume = pause_symbol_confirmation(&editor, &project, &mut cx);
        let fs = project.read_with(&cx, |project, _| project.fs().clone());
        let changed = editor.update_in(&mut cx, |editor, window, cx| {
            editor.insert("后续问题", window, cx);
            editor.text(cx)
        });
        assert!(changed.ends_with(" 后续问题"));
        fs.as_fake()
            .insert_file(
                path!("/project/queue.rs"),
                b"pub struct OtherQueue;".to_vec(),
            )
            .await;
        cx.run_until_parked();
        resume.send(()).expect("read still pending");
        cx.run_until_parked();
        assert_eq!(
            message.read_with(&cx, |message, cx| message.text(cx)),
            changed
        );
        message
            .update(&mut cx, |message, cx| message.contents(false, cx))
            .await
            .expect_err("a failed symbol cannot be sent");
    }

    #[gpui::test]
    async fn symbol_attachment_does_not_revive_undone_completion(cx: &mut TestAppContext) {
        let (message, editor, project, mut cx) = offline_symbol_editor(cx, "").await;
        let resume = pause_symbol_confirmation(&editor, &project, &mut cx);
        editor.update_in(&mut cx, |editor, window, cx| editor.undo(&Undo, window, cx));
        cx.run_until_parked();
        resume.send(()).expect("read still pending");
        cx.run_until_parked();
        assert_eq!(
            message.read_with(&cx, |message, cx| message.text(cx)),
            "@symbol DeliveryQueue"
        );
        assert!(mention_contents(&message, &mut cx).await.is_empty());
    }

    #[gpui::test]
    async fn symbol_attachment_delayed_callback_does_not_edit_a_replaced_draft(
        cx: &mut TestAppContext,
    ) {
        let (message, editor, _, mut cx) = offline_symbol_editor(cx, "说明 ").await;
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
            editor.set_text("已替换", window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            message.read_with(&cx, |message, cx| message.text(cx)),
            "已替换"
        );
        assert!(mention_contents(&message, &mut cx).await.is_empty());
    }

    #[gpui::test]
    async fn symbol_attachment_retyped_link_is_not_a_confirmed_selection(cx: &mut TestAppContext) {
        let (message, editor, _, mut cx) = offline_symbol_editor(cx, "").await;
        let replacement = editor.update_in(&mut cx, |editor, window, cx| {
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
            let inserted = editor.text(cx);
            assert!(inserted.starts_with("[@DeliveryQueue]"));
            editor.set_text("", window, cx);
            editor.set_text(inserted.clone(), window, cx);
            inserted
        });
        cx.run_until_parked();
        assert_eq!(
            message.read_with(&cx, |message, cx| message.text(cx)),
            replacement
        );
        assert!(
            mention_contents(&message, &mut cx).await.is_empty(),
            "the callback must not take ownership of a new draft"
        );
    }

    #[gpui::test]
    async fn symbol_attachment_requires_uninterrupted_trust_after_restore(cx: &mut TestAppContext) {
        use project::trusted_worktrees::{PathTrust, TrustedWorktrees};
        init_test(cx);
        let (message, editor, mut cx) =
            setup_paste_test_message_editor(json!({"one.txt": "1"}), cx).await;
        let project = message.update(&mut cx, |message, _| {
            message
                .session_capabilities
                .write()
                .set_prompt_capabilities(
                    acp_v2::PromptCapabilities::new()
                        .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                );
            message.project.upgrade().expect("local project")
        });
        let languages = project.read_with(&cx, |project, _| project.languages().clone());
        languages.add(Arc::new(language::Language::new(
            language::LanguageConfig {
                name: "Plain Text".into(),
                matcher: language::LanguageMatcher {
                    path_suffixes: vec!["txt".into()],
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            },
            None,
        )));
        let mut servers = languages.register_fake_lsp(
            "Plain Text",
            language::FakeLspAdapter {
                capabilities: lsp::ServerCapabilities {
                    workspace_symbol_provider: Some(lsp::OneOf::Left(true)),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let buffer = project
            .update(&mut cx, |project, cx| {
                project.open_local_buffer(path!("/project/one.txt"), cx)
            })
            .await
            .expect("source buffer");
        let _registration = project.update(&mut cx, |project, cx| {
            project.register_buffer_with_language_servers(&buffer, cx)
        });
        cx.run_until_parked();
        let server = servers.next().await.expect("local fixture");
        server.set_request_handler::<lsp::WorkspaceSymbolRequest, _, _>(|_, _| async move {
            Ok(Some(lsp::WorkspaceSymbolResponse::Flat(vec![
                #[allow(deprecated)]
                lsp::SymbolInformation {
                    name: "MySymbol".into(),
                    location: lsp::Location {
                        uri: lsp::Uri::from_file_path(path!("/project/one.txt")).expect("URI"),
                        range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 1)),
                    },
                    kind: lsp::SymbolKind::CONSTANT,
                    tags: None,
                    container_name: None,
                    deprecated: None,
                },
            ])))
        });
        cx.simulate_input("@symbol MySymbol");
        editor.update_in(&mut cx, |editor, window, cx| {
            assert_eq!(current_completion_labels(editor), &["MySymbol one.txt L1"]);
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });
        cx.run_until_parked();
        let mut queued = message
            .update(&mut cx, |message, cx| message.contents(false, cx))
            .await
            .expect("selected symbol")
            .0;
        assert_eq!(queued.len(), 1);
        let resource = symbol_resource(&mut queued);
        assert_eq!(resource.text, "1");
        assert_eq!(resource.meta.as_ref().expect("metadata").len(), 1);
        let origin = super::context::restored_origin(resource).expect("origin");
        assert_eq!(origin.len(), 16);
        assert!(origin.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let persisted = serde_json::to_value(&queued).expect("serialize the local draft");
        message.update_in(&mut cx, |message, window, cx| {
            message.clear(window, cx);
            message.set_source_message(
                serde_json::from_value(persisted).expect("restore the local draft"),
                window,
                cx,
            );
            assert_eq!(message.draft_content_blocks_snapshot(cx), queued);
            message.validate_context(&queued, cx).expect("same source");
            let store = project.read(cx).worktree_store();
            let tree = project
                .read(cx)
                .visible_worktrees(cx)
                .next()
                .expect("tree")
                .read(cx)
                .id();
            TrustedWorktrees::try_get_global(cx)
                .expect("trust store")
                .update(cx, |trust, cx| {
                    trust.clear_trusted_paths(cx);
                    trust.trust(
                        &store,
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    );
                });
            assert!(
                message.validate_context(&queued, cx).is_err(),
                "a grant cannot revive a queued symbol"
            );
            assert!(message.draft_content_blocks_snapshot(cx).is_empty());
        });
        cx.run_until_parked();
        message
            .update(&mut cx, |message, cx| message.contents(false, cx))
            .await
            .expect_err("restored draft must request a fresh selection");
    }

    #[gpui::test]
    async fn test_context_completion_provider_mentions(cx: &mut TestAppContext) {
        init_test(cx);

        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/dir"),
                json!({
                    "editor": "",
                    "a": {
                        "one.txt": "1",
                        "two.txt": "2",
                        "three.txt": "3",
                        "four.txt": "4"
                    },
                    "b": {
                        "five.txt": "5",
                        "six.txt": "6",
                        "seven.txt": "7",
                        "eight.txt": "8",
                    },
                    "x.png": "",
                }),
            )
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
        super::context::trust_for_test(&project, cx);
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let worktree = project.update(cx, |project, cx| {
            let mut worktrees = project.worktrees(cx).collect::<Vec<_>>();
            assert_eq!(worktrees.len(), 1);
            worktrees.pop().unwrap()
        });
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        let paths = vec![
            rel_path("a/one.txt"),
            rel_path("a/two.txt"),
            rel_path("a/three.txt"),
            rel_path("a/four.txt"),
            rel_path("b/five.txt"),
            rel_path("b/six.txt"),
            rel_path("b/seven.txt"),
            rel_path("b/eight.txt"),
        ];

        let slash = PathStyle::local().primary_separator();

        let mut opened_editors = Vec::new();
        for path in paths {
            let buffer = workspace
                .update_in(&mut cx, |workspace, window, cx| {
                    workspace.open_path(
                        ProjectPath {
                            worktree_id,
                            path: path.into(),
                        },
                        None,
                        false,
                        window,
                        cx,
                    )
                })
                .await
                .unwrap();
            opened_editors.push(buffer);
        }

        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let session_capabilities = Arc::new(RwLock::new(SessionCapabilities::from_acp_commands(
            acp_v2::PromptCapabilities::default(),
            vec![],
        )));

        let (message_editor, editor) = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    Some(thread_store),
                    session_capabilities.clone(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        max_lines: None,
                        min_lines: 1,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            let editor = message_editor.read(cx).editor().clone();
            (message_editor, editor)
        });

        cx.simulate_input("Lorem @");

        editor.update_in(&mut cx, |editor, window, cx| {
            assert_eq!(editor.text(cx), "Lorem @");
            assert!(editor.has_visible_completions_menu());

            assert_eq!(
                current_completion_labels(editor),
                &[
                    format!("eight.txt b{slash}"),
                    format!("seven.txt b{slash}"),
                    format!("six.txt b{slash}"),
                    format!("five.txt b{slash}"),
                    "Files & Directories".into(),
                    "Symbols".into()
                ]
            );
            editor.set_text("", window, cx);
        });

        message_editor.update(&mut cx, |editor, _cx| {
            editor.session_capabilities.write().set_prompt_capabilities(
                acp_v2::PromptCapabilities::new()
                    .image(acp_v2::PromptImageCapabilities::new())
                    .audio(acp_v2::PromptAudioCapabilities::new())
                    .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
            );
        });

        cx.simulate_input("Lorem ");

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), "Lorem ");
            assert!(!editor.has_visible_completions_menu());
        });

        cx.simulate_input("@");

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), "Lorem @");
            assert!(editor.has_visible_completions_menu());
            assert_eq!(
                current_completion_labels(editor),
                &[
                    format!("eight.txt b{slash}"),
                    format!("seven.txt b{slash}"),
                    format!("six.txt b{slash}"),
                    format!("five.txt b{slash}"),
                    "Files & Directories".into(),
                    "Symbols".into(),
                    "Threads".into(),
                    "Fetch".into()
                ]
            );
        });

        // Select and confirm "File"
        editor.update_in(&mut cx, |editor, window, cx| {
            assert!(editor.has_visible_completions_menu());
            editor.context_menu_next(&editor::actions::ContextMenuNext, window, cx);
            editor.context_menu_next(&editor::actions::ContextMenuNext, window, cx);
            editor.context_menu_next(&editor::actions::ContextMenuNext, window, cx);
            editor.context_menu_next(&editor::actions::ContextMenuNext, window, cx);
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        cx.run_until_parked();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), "Lorem @file ");
            assert!(editor.has_visible_completions_menu());
        });

        cx.simulate_input("one");

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), "Lorem @file one");
            assert!(editor.has_visible_completions_menu());
            assert_eq!(
                current_completion_labels(editor),
                vec![format!("one.txt a{slash}")]
            );
        });

        editor.update_in(&mut cx, |editor, window, cx| {
            assert!(editor.has_visible_completions_menu());
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        let url_one = MentionUri::File {
            abs_path: path!("/dir/a/one.txt").into(),
        }
        .to_uri()
        .to_string();
        editor.update(&mut cx, |editor, cx| {
            let text = editor.text(cx);
            assert_eq!(text, format!("Lorem [@one.txt]({url_one}) "));
            assert!(!editor.has_visible_completions_menu());
            assert_eq!(fold_ranges(editor, cx).len(), 1);
        });

        let contents = message_editor
            .update(&mut cx, |message_editor, cx| {
                message_editor
                    .mention_set
                    .update(cx, |mention_set, cx| mention_set.contents(false, cx))
            })
            .await
            .unwrap()
            .into_values()
            .collect::<Vec<_>>();

        {
            let [(uri, Mention::Text { content, .. })] = contents.as_slice() else {
                panic!("Unexpected mentions");
            };
            pretty_assertions::assert_eq!(content, "1");
            pretty_assertions::assert_eq!(
                uri,
                &MentionUri::parse(&url_one, PathStyle::local()).unwrap()
            );
        }

        cx.simulate_input(" ");

        editor.update(&mut cx, |editor, cx| {
            let text = editor.text(cx);
            assert_eq!(text, format!("Lorem [@one.txt]({url_one})  "));
            assert!(!editor.has_visible_completions_menu());
            assert_eq!(fold_ranges(editor, cx).len(), 1);
        });

        cx.simulate_input("Ipsum ");

        editor.update(&mut cx, |editor, cx| {
            let text = editor.text(cx);
            assert_eq!(text, format!("Lorem [@one.txt]({url_one})  Ipsum "),);
            assert!(!editor.has_visible_completions_menu());
            assert_eq!(fold_ranges(editor, cx).len(), 1);
        });

        cx.simulate_input("@file ");

        editor.update(&mut cx, |editor, cx| {
            let text = editor.text(cx);
            assert_eq!(text, format!("Lorem [@one.txt]({url_one})  Ipsum @file "),);
            assert!(editor.has_visible_completions_menu());
            assert_eq!(fold_ranges(editor, cx).len(), 1);
        });

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        cx.run_until_parked();

        let contents = message_editor
            .update(&mut cx, |message_editor, cx| {
                message_editor
                    .mention_set
                    .update(cx, |mention_set, cx| mention_set.contents(false, cx))
            })
            .await
            .unwrap()
            .into_values()
            .collect::<Vec<_>>();

        let url_eight = MentionUri::File {
            abs_path: path!("/dir/b/eight.txt").into(),
        }
        .to_uri()
        .to_string();

        {
            let [_, (uri, Mention::Text { content, .. })] = contents.as_slice() else {
                panic!("Unexpected mentions");
            };
            pretty_assertions::assert_eq!(content, "8");
            pretty_assertions::assert_eq!(
                uri,
                &MentionUri::parse(&url_eight, PathStyle::local()).unwrap()
            );
        }

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!("Lorem [@one.txt]({url_one})  Ipsum [@eight.txt]({url_eight}) ")
            );
            assert!(!editor.has_visible_completions_menu());
            assert_eq!(fold_ranges(editor, cx).len(), 2);
        });

        let plain_text_language = Arc::new(language::Language::new(
            language::LanguageConfig {
                name: "Plain Text".into(),
                matcher: (language::LanguageMatcher {
                    path_suffixes: vec!["txt".into()],
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            },
            None,
        ));

        // Register the language and fake LSP
        let language_registry = project.read_with(&cx, |project, _| project.languages().clone());
        language_registry.add(plain_text_language);

        let mut fake_language_servers = language_registry.register_fake_lsp(
            "Plain Text",
            language::FakeLspAdapter {
                capabilities: lsp::ServerCapabilities {
                    workspace_symbol_provider: Some(lsp::OneOf::Left(true)),
                    ..Default::default()
                },
                ..Default::default()
            },
        );

        // Open the buffer to trigger LSP initialization
        let buffer = project
            .update(&mut cx, |project, cx| {
                project.open_local_buffer(path!("/dir/a/one.txt"), cx)
            })
            .await
            .unwrap();

        // Register the buffer with language servers
        let _handle = project.update(&mut cx, |project, cx| {
            project.register_buffer_with_language_servers(&buffer, cx)
        });

        cx.run_until_parked();

        let fake_language_server = fake_language_servers.next().await.unwrap();
        fake_language_server.set_request_handler::<lsp::WorkspaceSymbolRequest, _, _>(
            move |_, _| async move {
                Ok(Some(lsp::WorkspaceSymbolResponse::Flat(vec![
                    #[allow(deprecated)]
                    lsp::SymbolInformation {
                        name: "MySymbol".into(),
                        location: lsp::Location {
                            uri: lsp::Uri::from_file_path(path!("/dir/a/one.txt")).unwrap(),
                            range: lsp::Range::new(
                                lsp::Position::new(0, 0),
                                lsp::Position::new(0, 1),
                            ),
                        },
                        kind: lsp::SymbolKind::CONSTANT,
                        tags: None,
                        container_name: None,
                        deprecated: None,
                    },
                ])))
            },
        );

        cx.simulate_input("@symbol ");

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!("Lorem [@one.txt]({url_one})  Ipsum [@eight.txt]({url_eight}) @symbol ")
            );
            assert!(editor.has_visible_completions_menu());
            assert_eq!(current_completion_labels(editor), &["MySymbol one.txt L1"]);
        });

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        let symbol = MentionUri::Symbol {
            abs_path: path!("/dir/a/one.txt").into(),
            name: "MySymbol".into(),
            line_range: 0..=0,
        };

        let contents = message_editor
            .update(&mut cx, |message_editor, cx| {
                message_editor
                    .mention_set
                    .update(cx, |mention_set, cx| mention_set.contents(false, cx))
            })
            .await
            .unwrap()
            .into_values()
            .collect::<Vec<_>>();

        {
            let [_, _, (uri, Mention::Text { content, .. })] = contents.as_slice() else {
                panic!("Unexpected mentions");
            };
            pretty_assertions::assert_eq!(content, "1");
            pretty_assertions::assert_eq!(uri, &symbol);
        }

        cx.run_until_parked();

        editor.read_with(&cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!(
                    "Lorem [@one.txt]({url_one})  Ipsum [@eight.txt]({url_eight}) [@MySymbol]({}) ",
                    symbol.to_uri(),
                )
            );
        });

        // Try to mention an "image" file that will fail to load
        cx.simulate_input("@file x.png");

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!("Lorem [@one.txt]({url_one})  Ipsum [@eight.txt]({url_eight}) [@MySymbol]({}) @file x.png", symbol.to_uri())
            );
            assert!(editor.has_visible_completions_menu());
            assert_eq!(current_completion_labels(editor), &["x.png "]);
        });

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        // Getting the message contents fails
        message_editor
            .update(&mut cx, |message_editor, cx| {
                message_editor
                    .mention_set
                    .update(cx, |mention_set, cx| mention_set.contents(false, cx))
            })
            .await
            .expect_err("Should fail to load x.png");

        cx.run_until_parked();

        // Mention was removed
        editor.read_with(&cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!(
                    "Lorem [@one.txt]({url_one})  Ipsum [@eight.txt]({url_eight}) [@MySymbol]({}) ",
                    symbol.to_uri()
                )
            );
        });

        // Once more
        cx.simulate_input("@file x.png");

        editor.update(&mut cx, |editor, cx| {
                    assert_eq!(
                        editor.text(cx),
                        format!("Lorem [@one.txt]({url_one})  Ipsum [@eight.txt]({url_eight}) [@MySymbol]({}) @file x.png", symbol.to_uri())
                    );
                    assert!(editor.has_visible_completions_menu());
                    assert_eq!(current_completion_labels(editor), &["x.png "]);
                });

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        // This time don't immediately get the contents, just let the confirmed completion settle
        cx.run_until_parked();

        // Mention was removed
        editor.read_with(&cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!(
                    "Lorem [@one.txt]({url_one})  Ipsum [@eight.txt]({url_eight}) [@MySymbol]({}) ",
                    symbol.to_uri()
                )
            );
        });

        // Now getting the contents succeeds, because the invalid mention was removed
        let contents = message_editor
            .update(&mut cx, |message_editor, cx| {
                message_editor
                    .mention_set
                    .update(cx, |mention_set, cx| mention_set.contents(false, cx))
            })
            .await
            .unwrap();
        assert_eq!(contents.len(), 3);
    }

    fn fold_ranges(editor: &Editor, cx: &mut App) -> Vec<Range<Point>> {
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        editor.display_map.update(cx, |display_map, cx| {
            display_map
                .snapshot(cx)
                .folds_in_range(MultiBufferOffset(0)..snapshot.len())
                .map(|fold| fold.range.to_point(&snapshot))
                .collect()
        })
    }

    fn current_completion_labels(editor: &Editor) -> Vec<String> {
        let completions = editor.current_completions().expect("Missing completions");
        completions
            .into_iter()
            .map(|completion| completion.label.text)
            .collect::<Vec<_>>()
    }

    fn current_completion_labels_with_documentation(editor: &Editor) -> Vec<(String, String)> {
        let completions = editor.current_completions().expect("Missing completions");
        completions
            .into_iter()
            .map(|completion| {
                (
                    completion.label.text,
                    completion
                        .documentation
                        .map(|d| d.text().to_string())
                        .unwrap_or_default(),
                )
            })
            .collect::<Vec<_>>()
    }

    #[gpui::test]
    async fn test_large_file_mention_fallback(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        // Create a large file that exceeds AUTO_OUTLINE_SIZE
        // Using plain text without a configured language, so no outline is available
        const LINE: &str = "This is a line of text in the file\n";
        let large_content = LINE.repeat(2 * (outline::AUTO_OUTLINE_SIZE / LINE.len()));
        assert!(large_content.len() > outline::AUTO_OUTLINE_SIZE);

        // Create a small file that doesn't exceed AUTO_OUTLINE_SIZE
        let small_content = "fn small_function() { /* small */ }\n";
        assert!(small_content.len() < outline::AUTO_OUTLINE_SIZE);

        fs.insert_tree(
            "/project",
            json!({
                "large_file.txt": large_content.clone(),
                "small_file.txt": small_content,
            }),
        )
        .await;

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        super::context::trust_for_test(&project, cx);

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = Some(cx.new(|cx| ThreadStore::new(cx)));

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                let editor = MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                );
                // Enable embedded context so files are actually included
                editor.session_capabilities.write().set_prompt_capabilities(
                    acp_v2::PromptCapabilities::new()
                        .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                );
                editor
            })
        });

        // Test large file mention
        // Get the absolute path using the project's worktree
        let large_file_abs_path = project.read_with(cx, |project, cx| {
            let worktree = project.worktrees(cx).next().unwrap();
            let worktree_root = worktree.read(cx).abs_path();
            worktree_root.join("large_file.txt")
        });
        let large_file_task = message_editor.update(cx, |editor, cx| {
            editor.mention_set.update(cx, |set, cx| {
                set.confirm_mention_for_file(large_file_abs_path, true, cx)
            })
        });

        let large_file_mention = large_file_task.await.unwrap();
        match large_file_mention {
            Mention::Text { content, .. } => {
                // Should contain some of the content but not all of it
                assert!(
                    content.contains(LINE),
                    "Should contain some of the file content"
                );
                assert!(
                    !content.contains(&LINE.repeat(100)),
                    "Should not contain the full file"
                );
                // Should be much smaller than original
                assert!(
                    content.len() < large_content.len() / 10,
                    "Should be significantly truncated"
                );
            }
            _ => panic!("Expected Text mention for large file"),
        }

        // Test small file mention
        // Get the absolute path using the project's worktree
        let small_file_abs_path = project.read_with(cx, |project, cx| {
            let worktree = project.worktrees(cx).next().unwrap();
            let worktree_root = worktree.read(cx).abs_path();
            worktree_root.join("small_file.txt")
        });
        let small_file_task = message_editor.update(cx, |editor, cx| {
            editor.mention_set.update(cx, |set, cx| {
                set.confirm_mention_for_file(small_file_abs_path, true, cx)
            })
        });

        let small_file_mention = small_file_task.await.unwrap();
        match small_file_mention {
            Mention::Text { content, .. } => {
                // Should contain the full actual content
                assert_eq!(content, small_content);
            }
            _ => panic!("Expected Text mention for small file"),
        }
    }

    #[gpui::test]
    async fn test_insert_thread_summary(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(LanguageModelRegistry::test);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file": ""})).await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = Some(cx.new(|cx| ThreadStore::new(cx)));

        let session_id = acp_v2::SessionId::new("thread-123");
        let title = Some("Previous Conversation".into());

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                let mut editor = MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                );
                editor.insert_thread_summary(session_id.clone(), title.clone(), window, cx);
                editor
            })
        });

        // Construct expected values for verification
        let expected_uri = MentionUri::Thread {
            id: session_id.clone(),
            name: title.as_ref().unwrap().to_string(),
        };
        let expected_title = title.as_ref().unwrap();
        let expected_link = format!("[@{}]({})", expected_title, expected_uri.to_uri());

        message_editor.read_with(cx, |editor, cx| {
            let text = editor.text(cx);

            assert!(
                text.contains(&expected_link),
                "Expected editor text to contain thread mention link.\nExpected substring: {}\nActual text: {}",
                expected_link,
                text
            );

            let mentions = editor.mention_set.read(cx).mentions();
            assert_eq!(
                mentions.len(),
                1,
                "Expected exactly one mention after inserting thread summary"
            );

            assert!(
                mentions.contains(&expected_uri),
                "Expected mentions to contain the thread URI"
            );
        });
    }

    #[gpui::test]
    async fn test_insert_thread_summary_skipped_for_external_agents(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(LanguageModelRegistry::test);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file": ""})).await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = None;

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                let mut editor = MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                );
                editor.insert_thread_summary(
                    acp_v2::SessionId::new("thread-123"),
                    Some("Previous Conversation".into()),
                    window,
                    cx,
                );
                editor
            })
        });

        message_editor.read_with(cx, |editor, cx| {
            assert!(
                editor.text(cx).is_empty(),
                "Expected thread summary to be skipped for external agents"
            );
            assert!(
                editor.mention_set.read(cx).mentions().is_empty(),
                "Expected no mentions when thread summary is skipped"
            );
        });
    }

    #[gpui::test]
    async fn test_thread_mode_hidden_when_disabled(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file": ""})).await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = None;

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                )
            })
        });

        message_editor.update(cx, |editor, _cx| {
            editor.session_capabilities.write().set_prompt_capabilities(
                acp_v2::PromptCapabilities::new()
                    .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
            );
        });

        let supports_threads = message_editor.read_with(cx, |editor, cx| {
            editor
                .completion_provider
                .supports_context(PromptContextType::Thread, cx)
        });
        assert!(
            !supports_threads,
            "Expected thread mode to be hidden when thread mentions are disabled"
        );
    }

    #[gpui::test]
    async fn test_thread_mode_visible_when_enabled(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file": ""})).await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = Some(cx.new(|cx| ThreadStore::new(cx)));

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                )
            })
        });

        message_editor.update(cx, |editor, _cx| {
            editor.session_capabilities.write().set_prompt_capabilities(
                acp_v2::PromptCapabilities::new()
                    .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
            );
        });

        let supports_threads = message_editor.read_with(cx, |editor, cx| {
            editor
                .completion_provider
                .supports_context(PromptContextType::Thread, cx)
        });
        assert!(
            supports_threads,
            "Expected thread mode to be visible when enabled"
        );
    }

    #[gpui::test]
    async fn test_whitespace_trimming(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file.rs": "fn main() {}"}))
            .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = Some(cx.new(|cx| ThreadStore::new(cx)));

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                )
            })
        });
        let editor = message_editor.update(cx, |message_editor, _| message_editor.editor.clone());

        cx.run_until_parked();

        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("  \u{A0}してhello world  ", window, cx);
        });

        let (content, _) = message_editor
            .update(cx, |message_editor, cx| message_editor.contents(false, cx))
            .await
            .unwrap();

        assert_eq!(content, vec!["してhello world".into()]);
    }

    #[gpui::test]
    async fn test_editor_respects_embedded_context_capability(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        let file_content = "fn main() { println!(\"Hello, world!\"); }\n";

        fs.insert_tree(
            "/project",
            json!({
                "src": {
                    "main.rs": file_content,
                }
            }),
        )
        .await;

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        super::context::trust_for_test(&project, cx);

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = Some(cx.new(|cx| ThreadStore::new(cx)));

        let (message_editor, editor) = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            let editor = message_editor.read(cx).editor().clone();
            (message_editor, editor)
        });

        cx.simulate_input("What is in @file main");

        editor.update_in(cx, |editor, window, cx| {
            assert!(editor.has_visible_completions_menu());
            assert_eq!(editor.text(cx), "What is in @file main");
            editor.confirm_completion(&editor::actions::ConfirmCompletion::default(), window, cx);
        });

        let content = message_editor
            .update(cx, |editor, cx| editor.contents(false, cx))
            .await
            .unwrap()
            .0;

        let main_rs_uri = if cfg!(windows) {
            "file:///C:/project/src/main.rs"
        } else {
            "file:///project/src/main.rs"
        };

        // When embedded context is `false` we should get a resource link
        pretty_assertions::assert_eq!(
            content,
            vec![
                "What is in ".into(),
                acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new(
                    "main.rs",
                    main_rs_uri
                ))
            ]
        );

        message_editor.update(cx, |editor, _cx| {
            editor.session_capabilities.write().set_prompt_capabilities(
                acp_v2::PromptCapabilities::new()
                    .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
            )
        });

        let content = message_editor
            .update(cx, |editor, cx| editor.contents(false, cx))
            .await
            .unwrap()
            .0;

        // When embedded context is `true` we should get a resource
        pretty_assertions::assert_eq!(
            content,
            vec![
                "What is in ".into(),
                acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource::new(
                    acp_v2::EmbeddedResourceResource::TextResourceContents(
                        acp_v2::TextResourceContents::new(file_content, main_rs_uri)
                    )
                ))
            ]
        );
    }

    #[gpui::test]
    async fn test_autoscroll_after_insert_selections(cx: &mut TestAppContext) {
        init_test(cx);

        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/dir"),
                json!({
                    "test.txt": "line1\nline2\nline3\nline4\nline5\n",
                }),
            )
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
        super::context::trust_for_test(&project, cx);
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let worktree = project.update(cx, |project, cx| {
            let mut worktrees = project.worktrees(cx).collect::<Vec<_>>();
            assert_eq!(worktrees.len(), 1);
            worktrees.pop().unwrap()
        });
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        // Open a regular editor with the created file, and select a portion of
        // the text that will be used for the selections that are meant to be
        // inserted in the agent panel.
        let editor = workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.open_path(
                    ProjectPath {
                        worktree_id,
                        path: rel_path("test.txt").into(),
                    },
                    None,
                    false,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<Editor>()
            .unwrap();

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([Point::new(0, 0)..Point::new(0, 5)]);
            });
        });

        let thread_store = Some(cx.new(|cx| ThreadStore::new(cx)));

        // Create a new `MessageEditor`. The `EditorMode::full()` has to be used
        // to ensure we have a fixed viewport, so we can eventually actually
        // place the cursor outside of the visible area.
        let message_editor = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    thread_store.clone(),
                    Default::default(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::full(),
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });

            message_editor
        });

        message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.editor.update(cx, |editor, cx| {
                // Update the Agent Panel's Message Editor text to have 100
                // lines, ensuring that the cursor is set at line 90 and that we
                // then scroll all the way to the top, so the cursor's position
                // remains off screen.
                let mut lines = String::new();
                for _ in 1..=100 {
                    lines.push_str(&"Another line in the agent panel's message editor\n");
                }
                editor.set_text(lines.as_str(), window, cx);
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([Point::new(90, 0)..Point::new(90, 0)]);
                });
                editor.set_scroll_position(gpui::Point::new(0., 0.), window, cx);
            });
        });

        cx.run_until_parked();

        // Before proceeding, let's assert that the cursor is indeed off screen,
        // otherwise the rest of the test doesn't make sense.
        message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.editor.update(cx, |editor, cx| {
                let snapshot = editor.snapshot(window, cx);
                let cursor_row = editor.selections.newest::<Point>(&snapshot).head().row;
                let scroll_top = snapshot.scroll_position().y as u32;
                let visible_lines = editor.visible_line_count().unwrap() as u32;
                let visible_range = scroll_top..(scroll_top + visible_lines);

                assert!(!visible_range.contains(&cursor_row));
            })
        });

        let text_editor_selection = editor.update(&mut cx, |editor, cx| {
            let multibuffer = editor.buffer().read(cx);
            let buffer = multibuffer.as_singleton().unwrap();
            let buffer_snapshot = buffer.read(cx).snapshot();
            let start = buffer_snapshot.anchor_before(0);
            let end = buffer_snapshot.anchor_after(5);
            AgentContextSelection::Editor(vec![(buffer, start..end)])
        });

        message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.insert_selections(text_editor_selection, window, cx);
        });

        cx.run_until_parked();

        message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.editor.update(cx, |editor, cx| {
                let snapshot = editor.snapshot(window, cx);
                let cursor_row = editor.selections.newest::<Point>(&snapshot).head().row;
                let scroll_top = snapshot.scroll_position().y as u32;
                let visible_lines = editor.visible_line_count().unwrap() as u32;
                let visible_range = scroll_top..(scroll_top + visible_lines);

                assert!(visible_range.contains(&cursor_row));
            })
        });
    }

    #[gpui::test]
    async fn test_insert_context_with_multibyte_characters(cx: &mut TestAppContext) {
        init_test(cx);

        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/dir"), json!({}))
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
        super::context::trust_for_test(&project, cx);
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        let thread_store = cx.new(|cx| ThreadStore::new(cx));

        let (message_editor, editor) = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    Some(thread_store.clone()),
                    Default::default(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        max_lines: None,
                        min_lines: 1,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            let editor = message_editor.read(cx).editor().clone();
            (message_editor, editor)
        });

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("😄😄", window, cx);
        });

        cx.run_until_parked();

        message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.insert_context_type("file", window, cx);
        });

        cx.run_until_parked();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), "😄😄@file");
        });
    }

    #[gpui::test]
    async fn test_paste_mention_link_with_multiple_selections(cx: &mut TestAppContext) {
        init_test(cx);

        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project"), json!({"file.txt": "content"}))
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/project").as_ref()], cx).await;
        super::context::trust_for_test(&project, cx);
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        let thread_store = cx.new(|cx| ThreadStore::new(cx));

        let (message_editor, editor) = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    Some(thread_store),
                    Default::default(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        max_lines: None,
                        min_lines: 1,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            let editor = message_editor.read(cx).editor().clone();
            (message_editor, editor)
        });

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text(
                "AAAAAAAAAAAAAAAAAAAAAAAAA     AAAAAAAAAAAAAAAAAAAAAAAAA",
                window,
                cx,
            );
        });

        cx.run_until_parked();

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                s.select_ranges([
                    MultiBufferOffset(0)..MultiBufferOffset(25), // First selection (large)
                    MultiBufferOffset(30)..MultiBufferOffset(55), // Second selection (newest)
                ]);
            });
        });

        let mention_link = "[@f](file:///test.txt)";
        cx.write_to_clipboard(ClipboardItem::new_string(mention_link.into()));

        message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.paste(&Paste, window, cx);
        });

        let text = editor.update(&mut cx, |editor, cx| editor.text(cx));
        assert!(
            text.contains("[@f](file:///test.txt)"),
            "Expected mention link to be pasted, got: {}",
            text
        );
    }

    #[gpui::test]
    async fn test_copy_with_selection_mentions_serializes_links(cx: &mut TestAppContext) {
        init_test(cx);

        let (source_message_editor, _source_editor, mut cx) = setup_paste_test_message_editor(
            json!({"file.rs": "line 1\nline 2\nline 3\nline 4\n"}),
            cx,
        )
        .await;

        let workspace = source_message_editor.read_with(&cx, |message_editor, _| {
            message_editor.workspace.upgrade().expect("workspace")
        });
        let project = workspace.read_with(&cx, |workspace, _| workspace.project().clone());

        let source_text = "selection needs work\nselection looks fine";
        let first_range = 0..9;
        let second_start = "selection needs work\n".len();
        let second_range = second_start..(second_start + "selection".len());
        let first_uri = MentionUri::Selection {
            abs_path: Some(path!("/project/file.rs").into()),
            line_range: 0..=1,
            column: None,
        };
        let second_uri = MentionUri::Selection {
            abs_path: Some(path!("/project/file.rs").into()),
            line_range: 2..=3,
            column: None,
        };

        source_message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.set_text(source_text, window, cx);

            let snapshot = message_editor
                .editor
                .read(cx)
                .buffer()
                .read(cx)
                .snapshot(cx);
            for (range, uri, content) in [
                (
                    first_range.clone(),
                    first_uri.clone(),
                    "line 1\nline 2\n".to_string(),
                ),
                (
                    second_range.clone(),
                    second_uri.clone(),
                    "line 3\nline 4\n".to_string(),
                ),
            ] {
                let Some((crease_id, tx, _crease_entity)) = insert_crease_for_mention(
                    snapshot
                        .anchor_to_buffer_anchor(
                            snapshot.anchor_before(MultiBufferOffset(range.start)),
                        )
                        .expect("selection mention anchor should map to a buffer")
                        .0,
                    range.len(),
                    uri.name().into(),
                    uri.icon_path(cx),
                    uri.tooltip_text(),
                    Some(uri.clone()),
                    Some(message_editor.workspace.clone()),
                    None,
                    message_editor.editor.clone(),
                    window,
                    cx,
                ) else {
                    panic!("expected mention crease insertion");
                };
                drop(tx);

                message_editor.mention_set.update(cx, |mention_set, cx| {
                    mention_set.insert_mention(
                        crease_id,
                        uri,
                        Task::ready(Ok(Mention::Text {
                            content,
                            tracked_buffers: Vec::new(),
                            symbol_origin: None,
                        }))
                        .shared(),
                        None,
                        cx,
                    );
                });
            }

            let buffer_len = snapshot.len();
            message_editor.editor.update(cx, |editor, cx| {
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([MultiBufferOffset(0)..buffer_len]);
                });
            });
        });

        let copied_text = source_message_editor.update(&mut cx, |message_editor, cx| {
            message_editor
                .serialize_selection_with_mentions(false, cx)
                .map(|(text, _)| text)
                .expect("selection mentions should serialize")
        });
        let expected_text = format!(
            "{} needs work\n{} looks fine",
            first_uri.as_link(),
            second_uri.as_link()
        );
        assert_eq!(copied_text, expected_text);

        let target_message_editor = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let thread_store = cx.new(|cx| ThreadStore::new(cx));
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    Some(thread_store),
                    Default::default(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        max_lines: None,
                        min_lines: 1,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            message_editor
        });

        cx.write_to_clipboard(ClipboardItem::new_string(copied_text));
        target_message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.paste(&Paste, window, cx);
        });
        cx.run_until_parked();

        let target_text = target_message_editor.read_with(&cx, |message_editor, cx| {
            message_editor.editor.read(cx).text(cx)
        });
        assert_eq!(target_text, expected_text);

        let contents = mention_contents(&target_message_editor, &mut cx).await;
        assert_eq!(contents.len(), 2);
        assert!(contents.iter().any(|(uri, _)| uri == &first_uri));
        assert!(contents.iter().any(|(uri, _)| uri == &second_uri));
    }

    struct SelectionMentionFixture {
        message_editor: Entity<MessageEditor>,
        first_uri: MentionUri,
        first_range: Range<usize>,
        second_uri: MentionUri,
        second_range: Range<usize>,
        buffer_len: MultiBufferOffset,
    }

    async fn setup_selection_mention_fixture(
        cx: &mut TestAppContext,
    ) -> (SelectionMentionFixture, VisualTestContext) {
        let (message_editor, _source_editor, mut cx) = setup_paste_test_message_editor(
            json!({"file.rs": "line 1\nline 2\nline 3\nline 4\n"}),
            cx,
        )
        .await;

        let source_text = "selection needs work\nselection looks fine";
        let first_range = 0..9;
        let second_start = "selection needs work\n".len();
        let second_range = second_start..(second_start + "selection".len());
        let first_uri = MentionUri::Selection {
            abs_path: Some(path!("/project/file.rs").into()),
            line_range: 0..=1,
            column: None,
        };
        let second_uri = MentionUri::Selection {
            abs_path: Some(path!("/project/file.rs").into()),
            line_range: 2..=3,
            column: None,
        };

        let buffer_len = message_editor.update_in(&mut cx, |message_editor, window, cx| {
            message_editor.set_text(source_text, window, cx);

            let snapshot = message_editor
                .editor
                .read(cx)
                .buffer()
                .read(cx)
                .snapshot(cx);
            for (range, uri, content) in [
                (
                    first_range.clone(),
                    first_uri.clone(),
                    "line 1\nline 2\n".to_string(),
                ),
                (
                    second_range.clone(),
                    second_uri.clone(),
                    "line 3\nline 4\n".to_string(),
                ),
            ] {
                let Some((crease_id, tx, _crease_entity)) = insert_crease_for_mention(
                    snapshot
                        .anchor_to_buffer_anchor(
                            snapshot.anchor_before(MultiBufferOffset(range.start)),
                        )
                        .expect("selection mention anchor should map to a buffer")
                        .0,
                    range.len(),
                    uri.name().into(),
                    uri.icon_path(cx),
                    uri.tooltip_text(),
                    Some(uri.clone()),
                    Some(message_editor.workspace.clone()),
                    None,
                    message_editor.editor.clone(),
                    window,
                    cx,
                ) else {
                    panic!("expected mention crease insertion");
                };
                drop(tx);

                message_editor.mention_set.update(cx, |mention_set, cx| {
                    mention_set.insert_mention(
                        crease_id,
                        uri,
                        Task::ready(Ok(Mention::Text {
                            content,
                            tracked_buffers: Vec::new(),
                            symbol_origin: None,
                        }))
                        .shared(),
                        None,
                        cx,
                    );
                });
            }

            snapshot.len()
        });

        (
            SelectionMentionFixture {
                message_editor,
                first_uri,
                first_range,
                second_uri,
                second_range,
                buffer_len,
            },
            cx,
        )
    }

    #[gpui::test]
    async fn test_serialized_copy_text_selection_covers_only_mention(cx: &mut TestAppContext) {
        init_test(cx);

        let (fixture, mut cx) = setup_selection_mention_fixture(cx).await;

        fixture
            .message_editor
            .update_in(&mut cx, |message_editor, window, cx| {
                let range = fixture.first_range.clone();
                message_editor.editor.update(cx, |editor, cx| {
                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges([
                            MultiBufferOffset(range.start)..MultiBufferOffset(range.end)
                        ]);
                    });
                });
            });

        let copied = fixture
            .message_editor
            .update(&mut cx, |message_editor, cx| {
                message_editor
                    .serialize_selection_with_mentions(false, cx)
                    .map(|(text, _)| text)
            });

        assert_eq!(copied, Some(fixture.first_uri.as_link().to_string()));
    }

    #[gpui::test]
    async fn test_serialized_copy_text_returns_none_when_mentions_outside_selection(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let (fixture, mut cx) = setup_selection_mention_fixture(cx).await;

        let between_start = fixture.first_range.end;
        let between_end = fixture.second_range.start - 1;

        fixture
            .message_editor
            .update_in(&mut cx, |message_editor, window, cx| {
                message_editor.editor.update(cx, |editor, cx| {
                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges([
                            MultiBufferOffset(between_start)..MultiBufferOffset(between_end)
                        ]);
                    });
                });
            });

        let copied = fixture
            .message_editor
            .update(&mut cx, |message_editor, cx| {
                message_editor
                    .serialize_selection_with_mentions(false, cx)
                    .map(|(text, _)| text)
            });

        assert_eq!(copied, None);
    }

    #[gpui::test]
    async fn test_draft_content_blocks_snapshot_preserves_selection_mentions(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let (fixture, mut cx) = setup_selection_mention_fixture(cx).await;

        let blocks = fixture.message_editor.update(&mut cx, |editor, cx| {
            editor.session_capabilities.write().set_prompt_capabilities(
                acp_v2::PromptCapabilities::new()
                    .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
            );
            editor.draft_content_blocks_snapshot(cx)
        });

        // Each selection mention must round-trip as a `Resource` block carrying
        // its URI and content, not as a `Text` block containing the fold
        // placeholder string.
        let resource_uris: Vec<&str> = blocks
            .iter()
            .filter_map(|block| match block {
                acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource {
                    resource:
                        acp_v2::EmbeddedResourceResource::TextResourceContents(
                            acp_v2::TextResourceContents { uri, .. },
                        ),
                    ..
                }) => Some(uri.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            resource_uris.len(),
            2,
            "snapshot should emit one Resource block per selection mention; got {blocks:#?}"
        );
        assert!(resource_uris.contains(&fixture.first_uri.to_uri().to_string().as_str()));
        for block in &blocks {
            if let acp_v2::ContentBlock::Text(text) = block {
                assert!(
                    !text.text.split_whitespace().any(|word| word == "selection"),
                    "text block must not contain bare fold placeholder: {:?}",
                    text.text
                );
            }
        }
    }

    #[gpui::test]
    async fn test_cut_with_selection_mentions_serializes_and_removes(cx: &mut TestAppContext) {
        init_test(cx);

        let (fixture, mut cx) = setup_selection_mention_fixture(cx).await;

        let buffer_len = fixture.buffer_len;
        fixture
            .message_editor
            .update_in(&mut cx, |message_editor, window, cx| {
                message_editor.editor.update(cx, |editor, cx| {
                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges([MultiBufferOffset(0)..buffer_len]);
                    });
                });
                message_editor.cut(&Cut, window, cx);
            });

        let expected_text = format!(
            "{} needs work\n{} looks fine",
            fixture.first_uri.as_link(),
            fixture.second_uri.as_link()
        );

        let clipboard_text = cx
            .read_from_clipboard()
            .and_then(|item| match item.entries().first().cloned() {
                Some(ClipboardEntry::String(entry)) => Some(entry.text().to_string()),
                _ => None,
            })
            .expect("cut should write serialized text to clipboard");
        assert_eq!(clipboard_text, expected_text);

        let remaining_text = fixture.message_editor.read_with(&cx, |message_editor, cx| {
            message_editor.editor.read(cx).text(cx)
        });
        assert_eq!(remaining_text, "");
    }

    #[gpui::test]
    async fn test_cut_with_empty_cursor_on_mention_line_removes_whole_line(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let (fixture, mut cx) = setup_selection_mention_fixture(cx).await;

        let cursor_offset = MultiBufferOffset(fixture.first_range.end + 4);
        fixture
            .message_editor
            .update_in(&mut cx, |message_editor, window, cx| {
                message_editor.editor.update(cx, |editor, cx| {
                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges([cursor_offset..cursor_offset]);
                    });
                });
                message_editor.cut(&Cut, window, cx);
            });

        let clipboard_text = cx
            .read_from_clipboard()
            .and_then(|item| match item.entries().first().cloned() {
                Some(ClipboardEntry::String(entry)) => Some(entry.text().to_string()),
                _ => None,
            })
            .expect("cut should write serialized text to clipboard");
        assert_eq!(
            clipboard_text,
            format!("{} needs work\n", fixture.first_uri.as_link())
        );

        let remaining_text = fixture.message_editor.read_with(&cx, |message_editor, cx| {
            message_editor.editor.read(cx).text(cx)
        });
        assert_eq!(remaining_text, "selection looks fine");
    }

    #[gpui::test]
    async fn test_serialized_cut_text_returns_none_when_mentions_outside_selection(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let (fixture, mut cx) = setup_selection_mention_fixture(cx).await;

        let between_start = fixture.first_range.end;
        let between_end = fixture.second_range.start - 1;
        fixture
            .message_editor
            .update_in(&mut cx, |message_editor, window, cx| {
                message_editor.editor.update(cx, |editor, cx| {
                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges([
                            MultiBufferOffset(between_start)..MultiBufferOffset(between_end)
                        ]);
                    });
                });
            });

        let result = fixture
            .message_editor
            .update(&mut cx, |message_editor, cx| {
                message_editor.serialize_selection_with_mentions(true, cx)
            });

        assert!(
            result.is_none(),
            "serialize_selection_with_mentions should return None so the default editor cut runs"
        );
    }

    #[gpui::test]
    async fn test_paste_mention_link_with_completion_trigger_does_not_panic(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project"), json!({"file.txt": "content"}))
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/project").as_ref()], cx).await;
        super::context::trust_for_test(&project, cx);
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        let thread_store = cx.new(|cx| ThreadStore::new(cx));

        let (_message_editor, editor) = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    Some(thread_store),
                    Default::default(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        max_lines: None,
                        min_lines: 1,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            let editor = message_editor.read(cx).editor().clone();
            (message_editor, editor)
        });

        cx.simulate_input("@");

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), "@");
            assert!(editor.has_visible_completions_menu());
        });

        cx.write_to_clipboard(ClipboardItem::new_string("[@f](file:///test.txt) @".into()));
        cx.dispatch_action(Paste);

        editor.update(&mut cx, |editor, cx| {
            assert!(editor.text(cx).contains("[@f](file:///test.txt)"));
        });
    }

    #[gpui::test]
    async fn test_paste_external_file_path_inserts_file_mention(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, editor, mut cx) =
            setup_paste_test_message_editor(json!({"file.txt": "content"}), cx).await;
        paste_external_paths(
            &message_editor,
            vec![PathBuf::from(path!("/project/file.txt"))],
            &mut cx,
        );

        let expected_uri = MentionUri::File {
            abs_path: path!("/project/file.txt").into(),
        }
        .to_uri()
        .to_string();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), format!("[@file.txt]({expected_uri}) "));
        });

        let contents = mention_contents(&message_editor, &mut cx).await;

        let [(uri, Mention::Text { content, .. })] = contents.as_slice() else {
            panic!("Unexpected mentions");
        };
        assert_eq!(content, "content");
        assert_eq!(
            uri,
            &MentionUri::File {
                abs_path: path!("/project/file.txt").into(),
            }
        );
    }

    #[gpui::test]
    async fn test_paste_external_file_path_with_line_breaks_in_name(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, editor, mut cx) =
            setup_paste_test_message_editor(json!({"a\r\nb.txt": "content"}), cx).await;
        paste_external_paths(
            &message_editor,
            vec![PathBuf::from(path!("/project/a\r\nb.txt"))],
            &mut cx,
        );

        let expected_uri = MentionUri::File {
            abs_path: path!("/project/a\r\nb.txt").into(),
        }
        .to_uri()
        .to_string();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), format!("[@a\nb.txt]({expected_uri}) "));
        });

        let contents = mention_contents(&message_editor, &mut cx).await;
        let [(uri, Mention::Text { content, .. })] = contents.as_slice() else {
            panic!("Unexpected mentions");
        };
        assert_eq!(content, "content");
        assert_eq!(
            uri,
            &MentionUri::File {
                abs_path: path!("/project/a\r\nb.txt").into(),
            }
        );
    }

    #[gpui::test]
    async fn test_paste_external_directory_path_inserts_directory_mention(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, editor, mut cx) = setup_paste_test_message_editor(
            json!({
                "src": {
                    "main.rs": "fn main() {}\n",
                }
            }),
            cx,
        )
        .await;
        paste_external_paths(
            &message_editor,
            vec![PathBuf::from(path!("/project/src"))],
            &mut cx,
        );

        let expected_uri = MentionUri::Directory {
            abs_path: path!("/project/src").into(),
        }
        .to_uri()
        .to_string();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), format!("[@src]({expected_uri}) "));
        });

        let contents = mention_contents(&message_editor, &mut cx).await;

        let [(uri, Mention::Link)] = contents.as_slice() else {
            panic!("Unexpected mentions");
        };
        assert_eq!(
            uri,
            &MentionUri::Directory {
                abs_path: path!("/project/src").into(),
            }
        );
    }

    #[gpui::test]
    async fn test_paste_external_file_path_inserts_at_cursor(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, editor, mut cx) =
            setup_paste_test_message_editor(json!({"file.txt": "content"}), cx).await;

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("Hello world", window, cx);
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                selections.select_ranges([MultiBufferOffset(6)..MultiBufferOffset(6)]);
            });
        });

        paste_external_paths(
            &message_editor,
            vec![PathBuf::from(path!("/project/file.txt"))],
            &mut cx,
        );

        let expected_uri = MentionUri::File {
            abs_path: path!("/project/file.txt").into(),
        }
        .to_uri()
        .to_string();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!("Hello [@file.txt]({expected_uri}) world")
            );
        });
    }

    #[gpui::test]
    async fn test_dragged_file_path_inserts_at_cursor(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, editor, mut cx) =
            setup_paste_test_message_editor(json!({"file.txt": "content"}), cx).await;

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("Hello world", window, cx);
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                selections.select_ranges([MultiBufferOffset(6)..MultiBufferOffset(6)]);
            });
        });

        insert_dragged_project_paths(&message_editor, vec!["file.txt"], &mut cx);

        let expected_uri = MentionUri::File {
            abs_path: path!("/project/file.txt").into(),
        }
        .to_uri()
        .to_string();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!("Hello [@file.txt]({expected_uri}) world")
            );
        });

        let contents = mention_contents(&message_editor, &mut cx).await;

        let [(uri, Mention::Text { content, .. })] = contents.as_slice() else {
            panic!("Unexpected mentions");
        };
        assert_eq!(content, "content");
        assert_eq!(
            uri,
            &MentionUri::File {
                abs_path: path!("/project/file.txt").into(),
            }
        );
    }

    #[gpui::test]
    async fn test_dragged_file_paths_insert_in_order_at_cursor(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, editor, mut cx) = setup_paste_test_message_editor(
            json!({
                "one.txt": "one",
                "two.txt": "two",
            }),
            cx,
        )
        .await;

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("Hello world", window, cx);
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                selections.select_ranges([MultiBufferOffset(6)..MultiBufferOffset(6)]);
            });
        });

        insert_dragged_project_paths(&message_editor, vec!["one.txt", "two.txt"], &mut cx);

        let first_uri = MentionUri::File {
            abs_path: path!("/project/one.txt").into(),
        }
        .to_uri()
        .to_string();
        let second_uri = MentionUri::File {
            abs_path: path!("/project/two.txt").into(),
        }
        .to_uri()
        .to_string();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!("Hello [@one.txt]({first_uri}) [@two.txt]({second_uri}) world")
            );
        });
    }

    #[gpui::test]
    async fn test_paste_mixed_external_image_without_extension_and_file_path(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (message_editor, editor, mut cx) =
            setup_paste_test_message_editor(json!({"file.txt": "content"}), cx).await;

        message_editor.update(&mut cx, |message_editor, _cx| {
            message_editor
                .session_capabilities
                .write()
                .set_prompt_capabilities(
                    acp_v2::PromptCapabilities::new().image(acp_v2::PromptImageCapabilities::new()),
                );
        });

        let temporary_image_path = write_test_png_file(None);
        paste_external_paths(
            &message_editor,
            vec![
                temporary_image_path.clone(),
                PathBuf::from(path!("/project/file.txt")),
            ],
            &mut cx,
        );

        let image_name = temporary_image_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Image")
            .to_string();
        std::fs::remove_file(&temporary_image_path).expect("remove temp png");

        let expected_file_uri = MentionUri::File {
            abs_path: path!("/project/file.txt").into(),
        }
        .to_uri()
        .to_string();
        let expected_image_uri = MentionUri::PastedImage {
            name: image_name.clone(),
        }
        .to_uri()
        .to_string();

        editor.update(&mut cx, |editor, cx| {
            assert_eq!(
                editor.text(cx),
                format!("[@{image_name}]({expected_image_uri}) [@file.txt]({expected_file_uri}) ")
            );
        });

        let contents = mention_contents(&message_editor, &mut cx).await;

        assert_eq!(contents.len(), 2);
        assert!(contents.iter().any(|(uri, mention)| {
            matches!(uri, MentionUri::PastedImage { .. }) && matches!(mention, Mention::Image(_))
        }));
        assert!(contents.iter().any(|(uri, mention)| {
            *uri == MentionUri::File {
                abs_path: path!("/project/file.txt").into(),
            } && matches!(
                mention,
                Mention::Text {
                    content,
                    ..
                } if content == "content"
            )
        }));
    }

    #[gpui::test]
    async fn attachment_picker_preserves_mixed_order_and_cancellation(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, _, mut cx) =
            setup_paste_test_message_editor(json!({"table.csv": "value"}), cx).await;
        let file = write_test_png_file(Some("png"));
        message.update_in(&mut cx, |message, window, cx| {
            message
                .session_capabilities
                .write()
                .set_prompt_capabilities(
                    acp_v2::PromptCapabilities::new().image(acp_v2::PromptImageCapabilities::new()),
                );
            message.add_attachments_from_picker(window, cx);
        });
        cx.simulate_path_prompt_response(|options| {
            assert!(options.files && options.multiple && !options.directories);
            Some(vec![file.clone(), path!("/project/table.csv").into()])
        });
        cx.run_until_parked();
        std::fs::remove_file(file).expect("remove test image");
        let before =
            message.read_with(&cx, |message, cx| message.draft_content_blocks_snapshot(cx));
        assert!(matches!(
            before.as_slice(),
            [
                acp_v2::ContentBlock::Image(_),
                acp_v2::ContentBlock::Text(_),
                acp_v2::ContentBlock::ResourceLink(_)
            ]
        ));
        message.update_in(&mut cx, |message, window, cx| {
            message.add_attachments_from_picker(window, cx)
        });
        cx.simulate_path_prompt_response(|_| None);
        cx.run_until_parked();
        assert_eq!(
            message.read_with(&cx, |message, cx| message.draft_content_blocks_snapshot(cx)),
            before
        );
    }

    #[gpui::test]
    async fn attachment_strip_scrolls_without_wrapping_or_shrinking(cx: &mut TestAppContext) {
        use gpui::px;
        init_test(cx);
        let (message, _, mut cx) =
            setup_paste_test_message_editor(json!({"table.csv": "value"}), cx).await;
        cx.simulate_resize(gpui::size(px(480.), px(540.)));
        insert_dragged_project_paths(&message, vec!["table.csv"; 12], &mut cx);
        let strip = cx.debug_bounds("draft-attachments").expect("strip");
        let first = cx.debug_bounds("attachment-0").expect("first");
        let last = cx.debug_bounds("attachment-11").expect("last");
        assert_eq!(first.size, last.size);
        assert_eq!(first.top(), last.top());
        assert!(
            first.left() < strip.left() && last.right() <= strip.right() + px(1.),
            "{strip:?} {first:?} {last:?}"
        );
        cx.simulate_event(gpui::ScrollEvent {
            position: strip.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(5000.))),
            modifiers: gpui::Modifiers::default(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        cx.run_until_parked();
        let first = cx.debug_bounds("attachment-0").expect("scrolled to first");
        assert!(strip.contains(&first.center()), "{strip:?} {first:?}");
        message.update_in(&mut cx, |editor, window, cx| editor.clear(window, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("draft-attachments").is_none());
    }

    #[gpui::test]
    async fn attachment_strip_removes_only_the_selected_item(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, _, mut cx) =
            setup_paste_test_message_editor(json!({"table.csv": "value"}), cx).await;
        let (_, image) = paste_test_image();
        paste_image_context(
            &message,
            vec![ClipboardEntry::Image(image.clone())],
            &mut cx,
        );
        insert_dragged_project_paths(&message, vec!["table.csv"], &mut cx);
        paste_image_context(&message, vec![ClipboardEntry::Image(image)], &mut cx);
        message.update_in(&mut cx, |editor, window, cx| {
            editor.insert_text("分析图片和文件", window, cx);
        });
        cx.run_until_parked();
        let first = cx.debug_bounds("attachment-0").expect("first image");
        let file = cx.debug_bounds("attachment-1").expect("file");
        let last = cx.debug_bounds("attachment-2").expect("second image");
        assert!(first.right() < file.left() && file.right() < last.left());
        assert_eq!(first.size.height, file.size.height);
        assert_eq!(first.size, last.size);
        assert!(file.size.width > first.size.width);
        let before = message.read_with(&cx, |editor, cx| editor.text(cx));
        cx.simulate_click(first.center(), Default::default());
        cx.run_until_parked();
        cx.debug_bounds("inspector-viewport")
            .expect("preview draft image");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.debug_bounds("inspector-viewport").is_none());
        assert_eq!(before, message.read_with(&cx, |editor, cx| editor.text(cx)));
        for index in [0, 1] {
            let card = if index == 0 {
                "attachment-0"
            } else {
                "attachment-1"
            };
            let remove = if index == 0 {
                "remove-attachment-0"
            } else {
                "remove-attachment-1"
            };
            let bounds = cx.debug_bounds(card).expect("card");
            cx.simulate_mouse_move(bounds.center(), None, Default::default());
            cx.run_until_parked();
            let remove = cx.debug_bounds(remove).expect("remove");
            cx.simulate_mouse_move(remove.center(), None, Default::default());
            cx.run_until_parked();
            cx.simulate_click(remove.center(), Default::default());
            cx.run_until_parked();
            assert!(cx.debug_bounds("inspector-viewport").is_none());
            let current = message.read_with(&cx, |m, cx| m.text(cx));
            assert_eq!(current.matches("[@Image]").count(), 1 - index);
        }
        let draft = message.read_with(&cx, |message, cx| message.draft_content_blocks_snapshot(cx));
        let sent = message
            .update(&mut cx, |message, cx| message.contents(false, cx))
            .await
            .expect("contents")
            .0;
        assert_eq!(draft, sent);
        assert!(
            matches!(sent.as_slice(), [acp_v2::ContentBlock::ResourceLink(file), acp_v2::ContentBlock::Text(text)] if file.name == "table.csv" && text.text.trim() == "分析图片和文件")
        );
        assert!(cx.debug_bounds("attachment-1").is_none());
    }

    #[gpui::test]
    async fn image_attachment_paste_and_picker_warn_for_text_only_models(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, _, mut cx) =
            setup_paste_test_message_editor(json!({"notes.txt": "notes"}), cx).await;
        let workspace = message.read_with(&cx, |message, _| {
            message.workspace.upgrade().expect("workspace")
        });
        let (_, image) = paste_test_image();
        workspace.update(&mut cx, |workspace, cx| {
            workspace.clear_all_notifications(cx)
        });
        message.update_in(&mut cx, |message, window, cx| {
            message.paste_item(&ClipboardItem::new_image(&image), window, cx);
        });
        cx.run_until_parked();
        assert!(message.read_with(&cx, |message, cx| message.is_empty(cx)));
        workspace.update(&mut cx, |workspace, cx| {
            assert_eq!(
                workspace.notification_ids().len(),
                1,
                "unsupported pasted bitmap"
            );
            workspace.clear_all_notifications(cx);
        });
        let file = write_test_png_file(Some("png"));
        message.update_in(&mut cx, |message, window, cx| {
            message.add_attachments_from_picker(window, cx);
        });
        cx.simulate_path_prompt_response(|_| {
            Some(vec![file.clone(), path!("/project/notes.txt").into()])
        });
        cx.run_until_parked();
        std::fs::remove_file(file).expect("remove temporary image");
        assert_eq!(
            workspace.read_with(&cx, |workspace, _| workspace.notification_ids().len()),
            1
        );
        let contents = message
            .update(&mut cx, |message, cx| message.contents(false, cx))
            .await
            .expect("non-image attachment")
            .0;
        assert!(
            matches!(contents.as_slice(), [acp_v2::ContentBlock::ResourceLink(file)] if file.name == "notes.txt")
        );
    }

    #[gpui::test]
    async fn image_attachment_survives_a_model_change_without_sending_text_only(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (message, _, mut cx) = setup_paste_test_message_editor(json!({}), cx).await;
        let (expected, image) = paste_test_image();
        paste_image_context(&message, vec![ClipboardEntry::Image(image)], &mut cx);
        message.update_in(&mut cx, |message, window, cx| {
            message.insert_text("Describe the image", window, cx);
            message
                .session_capabilities
                .write()
                .set_prompt_capabilities(Default::default());
        });
        message
            .update(&mut cx, |message, cx| message.contents(false, cx))
            .await
            .expect_err("text-only model should not accept this draft");
        let draft = message
            .update(&mut cx, |message, cx| message.draft_contents(cx))
            .await
            .expect("draft retained");
        let sent = message
            .update(&mut cx, |message, cx| {
                message
                    .session_capabilities
                    .write()
                    .set_prompt_capabilities(
                        acp_v2::PromptCapabilities::new()
                            .image(acp_v2::PromptImageCapabilities::new()),
                    );
                message.contents(false, cx)
            })
            .await
            .expect("image-capable model")
            .0;
        assert_eq!(draft, sent);
        let [
            acp_v2::ContentBlock::Image(image),
            acp_v2::ContentBlock::Text(text),
        ] = sent.as_slice()
        else {
            panic!("expected image followed by prompt");
        };
        assert_eq!(text.text.trim(), "Describe the image");
        assert_png_attachment(image, &expected);
    }

    async fn workspace_context_editor(
        message: &Entity<MessageEditor>,
        cx: &mut VisualTestContext,
    ) -> Entity<Editor> {
        let workspace = message.read_with(cx, |message, _| {
            message.workspace.upgrade().expect("workspace")
        });
        let editor = workspace
            .update_in(cx, |workspace, window, cx| {
                let path = workspace
                    .project()
                    .read(cx)
                    .project_path_for_absolute_path(Path::new(path!("/project/file.rs")), cx)
                    .expect("indexed file");
                workspace.open_path(path, None, true, window, cx)
            })
            .await
            .expect("source editor")
            .downcast::<Editor>()
            .expect("editor type");
        cx.run_until_parked();
        editor
    }

    #[gpui::test]
    async fn workspace_context_snapshots_are_explicit_versioned_and_memory_only(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (message, _, mut cx) =
            setup_paste_test_message_editor(json!({"file.rs": "saved contents"}), cx).await;
        let source = workspace_context_editor(&message, &mut cx).await;
        source.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("before\n选区内容\nafter", window, cx);
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([Point::new(1, 0)..Point::new(1, 12)]);
            });
        });
        let plain = message
            .update_in(&mut cx, |editor, window, cx| {
                editor.set_text("解释", window, cx);
                assert!(!editor.editor_context_enabled());
                editor.contents(false, cx)
            })
            .await
            .expect("plain text")
            .0;
        assert_eq!(plain, vec!["解释".into()]);
        let frozen = message
            .update(&mut cx, |editor, cx| {
                editor.toggle_editor_context(cx);
                assert!(editor.editor_context_enabled());
                editor.context.pinned = true;
                editor.track_editor(cx);
                assert_eq!(editor.draft_content_blocks_snapshot(cx), plain);
                editor.contents(false, cx)
            })
            .await
            .expect("frozen prompt")
            .0;
        let [_, acp_v2::ContentBlock::Text(snapshot)] = frozen.as_slice() else {
            panic!("expected a separate editor snapshot");
        };
        assert!(snapshot.text.contains("unsaved v"));
        assert!(snapshot.text.contains("file.rs:2–2"));
        assert!(snapshot.text.ends_with("选区内容"));
        assert!(!snapshot.text.contains("before"));
        assert!(!snapshot.text.contains("after"));
        assert_eq!(MessageEditor::without_editor_context(&frozen), plain);
        assert_eq!(
            message
                .update(&mut cx, |editor, cx| editor.draft_contents(cx))
                .await
                .expect("draft"),
            plain
        );
        source.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("later", window, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            message
                .update(&mut cx, |editor, cx| editor.contents(false, cx))
                .await
                .expect("same snapshot")
                .0,
            frozen
        );
        let path_only = message
            .update(&mut cx, |editor, cx| {
                editor.context.path_only = true;
                editor.contents(false, cx)
            })
            .await
            .expect("relative path")
            .0;
        assert!(
            matches!(path_only.last(), Some(acp_v2::ContentBlock::Text(block)) if block.text == "file.rs")
        );
        message.update_in(&mut cx, |editor, window, cx| {
            editor.toggle_editor_context(cx);
            editor.set_source_message(frozen.clone(), window, cx);
            assert!(editor.context.pinned);
            assert_eq!(editor.draft_content_blocks_snapshot(cx), plain);
            editor.validate_context(&frozen, cx).expect("trusted queue");
            editor.bind_context_worktree(Some(&util::path_list::PathList::new(&[path!("/other")])));
            assert!(editor.validate_context(&frozen, cx).is_err());
            editor.bind_context_worktree(None);
            project::trusted_worktrees::TrustedWorktrees::try_get_global(cx)
                .expect("trust store")
                .update(cx, |trust, cx| trust.clear_trusted_paths(cx));
            assert!(
                editor.validate_context(&frozen, cx).is_err(),
                "revocation blocks queued data"
            );
        });
    }

    #[gpui::test]
    async fn workspace_context_uses_bounded_utf8_and_deduplicates_manual_selection(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (message, _, mut cx) =
            setup_paste_test_message_editor(json!({"file.rs": "源码".repeat(2000)}), cx).await;
        let source = workspace_context_editor(&message, &mut cx).await;
        source.update_in(&mut cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([Point::new(0, 0)..Point::new(0, 12000)]);
            });
        });
        message.update_in(&mut cx, |editor, window, cx| {
            editor.toggle_editor_context(cx);
            editor.session_capabilities.write().set_prompt_capabilities(
                acp_v2::PromptCapabilities::new()
                    .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
            );
            let preview = editor
                .outgoing_snapshot(cx)
                .expect("context")
                .expect("selected text");
            assert_eq!(preview.preview().len(), 8190);
            assert!(preview.details().contains(ui::t("Truncated")));
            let uri = MentionUri::Selection {
                abs_path: Some(path!("/project/file.rs").into()),
                line_range: 0..=0,
                column: None,
            };
            editor.set_message(
                vec![acp_v2::ContentBlock::Resource(
                    acp_v2::EmbeddedResource::new(
                        acp_v2::EmbeddedResourceResource::TextResourceContents(
                            acp_v2::TextResourceContents::new(
                                preview.preview(),
                                uri.to_uri().to_string(),
                            ),
                        ),
                    ),
                )],
                window,
                cx,
            );
            assert!(
                editor
                    .outgoing_snapshot(cx)
                    .expect("deduplication")
                    .is_none()
            );
        });
    }

    #[gpui::test]
    async fn workspace_context_rejects_restricted_paths_and_symlink_escapes(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {}, ".gitignore": "excluded.rs\n", "excluded.rs": "ignored",
                "file.rs": "permitted", "credentials.json": "opaque",
            }),
        )
        .await;
        fs.insert_tree(path!("/other"), json!({"file.rs":"outside"}))
            .await;
        fs.insert_symlink(path!("/project/link.rs"), path!("/other/file.rs").into())
            .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        super::context::trust_for_test(&project, cx);
        cx.update(|cx| {
            for path in [
                path!("/other/file.rs"),
                path!("/project/link.rs"),
                path!("/project/credentials.json"),
                path!("/project/excluded.rs"),
                path!("/project/nonexistent.rs"),
            ] {
                assert!(
                    super::context::checked_path(&project, Path::new(path), cx).is_err(),
                    "{path}"
                );
            }
            super::context::checked_path(&project, Path::new(path!("/project/file.rs")), cx)
                .expect("an indexed trusted file");
        });
        project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path!("/other"), true, cx)
            })
            .await
            .expect("second root");
        cx.update(|cx| assert!(super::context::trusted_folder(&project, cx).is_err()));
    }

    #[gpui::test]
    async fn workspace_context_lists_colliding_local_and_remote_commands(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, editor, mut cx) = setup_paste_test_message_editor(json!({}), cx).await;
        message.update(&mut cx, |message, _| {
            message.set_local_commands(vec![PromptLocalCommand::Status]);
            message
                .session_capabilities
                .write()
                .set_available_commands(vec![acp_v2::AvailableCommand::Command(
                    acp_v2::Command::new("status", "Agent status"),
                )]);
        });
        cx.simulate_input("/status");
        cx.run_until_parked();
        let labels = editor.read_with(&cx, |editor, _| current_completion_labels(editor));
        assert_eq!(labels.len(), 2);
        assert!(labels.contains(&PromptLocalCommand::Status.menu_label()));
        assert!(labels.iter().any(|name| name == "status"));
        let pending = message.update(&mut cx, |message, cx| message.contents(false, cx));
        assert!(
            pending.await.is_err(),
            "an ambiguous keyword needs a choice"
        );
    }

    #[gpui::test]
    async fn workspace_context_rejects_ime_preedit(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, editor, mut cx) = setup_paste_test_message_editor(json!({}), cx).await;
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.replace_and_mark_text_in_range(None, "中文", None, window, cx);
        });
        let pending = message.update(&mut cx, |message, cx| message.contents(false, cx));
        assert!(
            pending.await.is_err(),
            "IME candidate confirmation must never send"
        );
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.replace_text_in_range(None, "中文", window, cx);
        });
        let committed = message.update(&mut cx, |message, cx| message.contents(false, cx));
        assert_eq!(
            committed.await.expect("committed prompt").0,
            vec!["中文".into()]
        );
    }

    #[gpui::test]
    async fn workspace_context_rejects_changed_prompt_during_resolution(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, _, mut cx) = setup_paste_test_message_editor(json!({}), cx).await;
        let pending = message.update_in(&mut cx, |message, window, cx| {
            message.set_text("original", window, cx);
            let pending = message.contents(false, cx);
            message.set_text("新草稿", window, cx);
            pending
        });
        assert!(
            pending.await.is_err(),
            "a later draft must not be submitted"
        );
        assert_eq!(
            message.read_with(&cx, |message, cx| message.text(cx)),
            "新草稿"
        );
    }

    #[gpui::test]
    async fn workspace_context_rejects_sensitive_restored_resources(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, _, mut cx) =
            setup_paste_test_message_editor(json!({"file.rs": "fn main() {}"}), cx).await;
        let uri = MentionUri::Selection {
            abs_path: Some(path!("/project/file.rs").into()),
            line_range: 0..=0,
            column: None,
        };
        let pending = message.update_in(&mut cx, |message, window, cx| {
            message
                .session_capabilities
                .write()
                .set_prompt_capabilities(
                    acp_v2::PromptCapabilities::new()
                        .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                );
            message.set_source_message(
                vec![acp_v2::ContentBlock::Resource(
                    acp_v2::EmbeddedResource::new(
                        acp_v2::EmbeddedResourceResource::TextResourceContents(
                            acp_v2::TextResourceContents::new(
                                "API_KEY=example",
                                uri.to_uri().to_string(),
                            ),
                        ),
                    ),
                )],
                window,
                cx,
            );
            message.contents(false, cx)
        });
        assert!(
            pending.await.is_err(),
            "a restored mention still needs privacy checks"
        );
        assert!(!message.read_with(&cx, |message, cx| message.is_empty(cx)));
        assert!(
            message
                .read_with(&cx, |message, cx| message.draft_content_blocks_snapshot(cx))
                .is_empty()
        );
    }

    #[gpui::test]
    async fn image_attachment_immediate_send_awaits_paste(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, _, mut cx) = setup_paste_test_message_editor(json!({}), cx).await;
        let (expected, image) = paste_test_image();
        let sent = message
            .update_in(&mut cx, |message, window, cx| {
                message
                    .session_capabilities
                    .write()
                    .set_prompt_capabilities(
                        acp_v2::PromptCapabilities::new()
                            .image(acp_v2::PromptImageCapabilities::new()),
                    );
                message.insert_text("Describe ", window, cx);
                message.paste_item(&ClipboardItem::new_image(&image), window, cx);
                message.contents(false, cx)
            })
            .await
            .expect("immediate submission")
            .0;
        let [
            acp_v2::ContentBlock::Text(text),
            acp_v2::ContentBlock::Image(image),
        ] = sent.as_slice()
        else {
            panic!("expected prompt and complete image, without a filename fallback");
        };
        assert_eq!(text.text, "Describe ");
        assert_png_attachment(image, &expected);
    }

    #[gpui::test]
    async fn image_attachment_prefers_a_bitmap_to_its_clipboard_filename(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, _, mut cx) = setup_paste_test_message_editor(json!({}), cx).await;
        let (expected, image) = paste_test_image();
        let filename = "Screenshot.png";
        paste_image_context(
            &message,
            vec![
                ClipboardEntry::from(filename.to_string()),
                ClipboardEntry::Image(image),
            ],
            &mut cx,
        );
        let sent = message
            .update(&mut cx, |message, cx| message.contents(false, cx))
            .await
            .expect("bitmap paste")
            .0;
        let [acp_v2::ContentBlock::Image(image)] = sent.as_slice() else {
            panic!("clipboard bitmap was replaced by its file name");
        };
        assert_png_attachment(image, &expected);
        message.update_in(&mut cx, |message, window, cx| {
            message.clear(window, cx);
            message.paste_item(&ClipboardItem::new_string(filename.into()), window, cx);
        });
        let sent = message
            .update(&mut cx, |message, cx| message.contents(false, cx))
            .await
            .expect("plain text paste")
            .0;
        assert_eq!(sent, vec![acp_v2::ContentBlock::from(filename)]);
    }

    #[gpui::test]
    async fn image_attachment_preserves_text_when_a_bitmap_is_incidental(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, _, mut cx) = setup_paste_test_message_editor(json!({}), cx).await;
        let (_, bitmap) = paste_test_image();
        for text in [
            gpui::ClipboardString::new("Please review diagram.png".into()),
            gpui::ClipboardString::new("https://example.invalid/diagram.png".into()),
            gpui::ClipboardString::new("<img src='diagram.png'>".into()),
            gpui::ClipboardString::new("diagram.png".into())
                .with_json_metadata(json!({"selection":true})),
        ] {
            let expected = text.text().clone();
            paste_image_context(
                &message,
                vec![
                    ClipboardEntry::String(text),
                    ClipboardEntry::Image(bitmap.clone()),
                ],
                &mut cx,
            );
            let sent = message
                .update(&mut cx, |message, cx| message.contents(false, cx))
                .await
                .expect("normal text paste")
                .0;
            assert_eq!(sent, vec![acp_v2::ContentBlock::from(expected)]);
            message.update_in(&mut cx, |message, window, cx| message.clear(window, cx));
        }
    }

    #[gpui::test]
    async fn image_attachment_rejects_restored_placeholder_without_data(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, _, mut cx) = setup_paste_test_message_editor(json!({}), cx).await;
        let missing = MentionUri::PastedImage {
            name: "missing.png".to_string(),
        };
        message.update_in(&mut cx, |message, window, cx| {
            message
                .session_capabilities
                .write()
                .set_prompt_capabilities(
                    acp_v2::PromptCapabilities::new().image(acp_v2::PromptImageCapabilities::new()),
                );
            message.set_message(
                vec![
                    "Read ".into(),
                    acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new(
                        missing.name(),
                        missing.to_uri().to_string(),
                    )),
                ],
                window,
                cx,
            );
        });
        message
            .update(&mut cx, |message, cx| message.contents(false, cx))
            .await
            .expect_err("placeholder must not be submitted as an image");
        assert!(message.read_with(&cx, |message, cx| message.text(cx).contains("missing.png")));
    }

    #[gpui::test]
    async fn image_attachment_pending_paste_is_not_an_empty_submission(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, _, mut cx) = setup_paste_test_message_editor(json!({}), cx).await;
        let (expected, image) = paste_test_image();
        let sent = message
            .update_in(&mut cx, |message, window, cx| {
                message
                    .session_capabilities
                    .write()
                    .set_prompt_capabilities(
                        acp_v2::PromptCapabilities::new()
                            .image(acp_v2::PromptImageCapabilities::new()),
                    );
                message.paste_item(&ClipboardItem::new_image(&image), window, cx);
                assert!(!message.accepts_prediction(cx));
                assert!(
                    !message.is_empty(cx),
                    "an immediate send must wait for this paste"
                );
                message.contents(false, cx)
            })
            .await
            .expect("image-only submission")
            .0;
        let [acp_v2::ContentBlock::Image(image)] = sent.as_slice() else {
            panic!("missing lone pasted image");
        };
        assert_png_attachment(image, &expected);
    }

    #[gpui::test]
    async fn image_attachment_unknown_mime_cannot_be_resent_as_plain_text(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, _, mut cx) = setup_paste_test_message_editor(json!({}), cx).await;
        message.update_in(&mut cx, |message, window, cx| {
            message
                .session_capabilities
                .write()
                .set_prompt_capabilities(
                    acp_v2::PromptCapabilities::new().image(acp_v2::PromptImageCapabilities::new()),
                );
            message.set_message(
                vec![
                    "Read this".into(),
                    acp_v2::ContentBlock::Image(acp_v2::ImageContent::new("AA==", "image/unknown")),
                ],
                window,
                cx,
            );
        });
        message
            .update(&mut cx, |message, cx| message.contents(false, cx))
            .await
            .expect_err("unsupported image was silently dropped");
    }

    #[gpui::test]
    async fn image_attachment_dragged_from_project_sends_pixels(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, _, mut cx) = setup_paste_test_message_editor(json!({}), cx).await;
        let (expected, image) = paste_test_image();
        let fs = message.read_with(&cx, |message, cx| {
            message
                .session_capabilities
                .write()
                .set_prompt_capabilities(
                    acp_v2::PromptCapabilities::new().image(acp_v2::PromptImageCapabilities::new()),
                );
            message
                .workspace
                .upgrade()
                .expect("workspace")
                .read(cx)
                .project()
                .read(cx)
                .fs()
                .clone()
        });
        fs.as_fake()
            .insert_file(path!("/project/diagram.BMP"), image.bytes)
            .await;
        cx.run_until_parked();
        insert_dragged_project_paths(&message, vec!["diagram.BMP"], &mut cx);
        let sent = message
            .update(&mut cx, |message, cx| message.contents(false, cx))
            .await
            .expect("project attachment")
            .0;
        let [acp_v2::ContentBlock::Image(image)] = sent.as_slice() else {
            panic!("expected an image block for the project file");
        };
        assert_png_attachment(image, &expected);
    }

    fn assert_png_attachment(image: &acp_v2::ImageContent, expected: &image::DynamicImage) {
        assert_eq!(image.mime_type.as_ref(), "image/png");
        let bytes = base64::prelude::BASE64_STANDARD
            .decode(&image.data)
            .expect("base64 attachment");
        assert_eq!(
            image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
                .expect("PNG image")
                .to_rgb8(),
            expected.to_rgb8(),
        );
    }

    #[gpui::test]
    async fn test_paste_raw_image_takes_priority_over_image_files(cx: &mut TestAppContext) {
        init_test(cx);
        let directory = tempfile::tempdir().expect("create image directory");
        let (image, raw_image) = paste_test_image();
        let paths = ["first.png", "second.png"].map(|name| directory.path().join(name));
        for path in &paths {
            image
                .save_with_format(path, image::ImageFormat::Png)
                .expect("write png");
        }

        for raw_first in [false, true] {
            for image_count in [1, 2] {
                let (message_editor, editor, mut cx) =
                    setup_paste_test_message_editor(json!({"file.txt": "content"}), cx).await;
                let image_paths = paths.iter().take(image_count).cloned().collect();
                let mut entries = vec![
                    ClipboardEntry::ExternalPaths(ExternalPaths(image_paths)),
                    ClipboardEntry::Image(raw_image.clone()),
                ];
                if raw_first {
                    entries.reverse();
                }
                paste_image_context(&message_editor, entries, &mut cx);

                let image_uri = MentionUri::PastedImage {
                    name: "Image".into(),
                };
                editor.update(&mut cx, |editor, cx| {
                    assert_eq!(editor.text(cx), format!("{} ", image_uri.as_link()));
                });
                let contents = mention_contents(&message_editor, &mut cx).await;
                assert_eq!(contents.len(), 1);
                assert!(matches!(
                    contents.first(),
                    Some((uri, Mention::Image(_))) if uri == &image_uri
                ));
            }
        }
    }

    #[gpui::test]
    async fn workspace_context_paste_cannot_create_a_worktree_for_external_text(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (message, _, mut cx) =
            setup_paste_test_message_editor(json!({"file.txt": ""}), cx).await;
        let project =
            message.read_with(&cx, |editor, _| editor.project.upgrade().expect("project"));
        let fs = project.read_with(&cx, |project, _| project.fs().clone());
        fs.as_fake()
            .insert_tree(path!("/other"), json!({"file.txt": "outside"}))
            .await;
        paste_external_paths(&message, vec![path!("/other/file.txt").into()], &mut cx);
        assert!(message.read_with(&cx, |message, cx| message.is_empty(cx)));
        assert_eq!(
            project.read_with(&cx, |project, cx| project.worktrees(cx).count()),
            1
        );
    }

    #[gpui::test]
    async fn test_paste_raw_image_keeps_non_image_files(cx: &mut TestAppContext) {
        init_test(cx);
        let (image, raw_image) = paste_test_image();
        let path = PathBuf::from(path!("/project/notes.txt"));
        let (message_editor, editor, mut cx) =
            setup_paste_test_message_editor(json!({"notes.txt": "plain text"}), cx).await;
        paste_image_context(
            &message_editor,
            vec![
                ClipboardEntry::ExternalPaths(ExternalPaths(vec![path.clone()].into())),
                ClipboardEntry::Image(raw_image),
            ],
            &mut cx,
        );

        let image_uri = MentionUri::PastedImage {
            name: "Image".into(),
        };
        let contents = mention_contents(&message_editor, &mut cx).await;
        let Some((_, Mention::Image(pasted_image))) =
            contents.iter().find(|(uri, _)| uri == &image_uri)
        else {
            panic!("Expected raw image");
        };
        let bytes = base64::prelude::BASE64_STANDARD
            .decode(pasted_image.data.as_ref())
            .expect("decode pasted image");
        assert_eq!(
            image::load_from_memory(&bytes)
                .expect("load pasted image")
                .to_rgb8(),
            image.to_rgb8(),
        );

        let file_uri = MentionUri::File { abs_path: path };
        assert!(contents.iter().any(|(uri, mention)| {
            uri == &file_uri
                && matches!(mention, Mention::Text { content, .. } if content == "plain text")
        }));
        assert_eq!(contents.len(), 2);
        let expected_text = format!("{} {} ", file_uri.as_link(), image_uri.as_link());
        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), expected_text);
        });
    }

    fn paste_test_image() -> (image::DynamicImage, gpui::Image) {
        let image = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            2,
            2,
            image::Rgb([32, 96, 160]),
        ));
        let mut bitmap = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut bitmap, image::ImageFormat::Bmp)
            .expect("encode clipboard bitmap");
        let raw_image = gpui::Image::from_bytes(gpui::ImageFormat::Bmp, bitmap.into_inner());
        (image, raw_image)
    }

    fn paste_image_context(
        message_editor: &Entity<MessageEditor>,
        entries: Vec<ClipboardEntry>,
        cx: &mut VisualTestContext,
    ) {
        cx.write_to_clipboard(ClipboardItem { entries });
        message_editor.update_in(cx, |message_editor, window, cx| {
            message_editor
                .session_capabilities
                .write()
                .set_prompt_capabilities(
                    acp_v2::PromptCapabilities::new().image(acp_v2::PromptImageCapabilities::new()),
                );
            message_editor.paste(&Paste, window, cx);
        });
        cx.run_until_parked();
    }

    async fn setup_paste_test_message_editor(
        project_tree: Value,
        cx: &mut TestAppContext,
    ) -> (Entity<MessageEditor>, Entity<Editor>, VisualTestContext) {
        let app_state = cx.update(AppState::test);

        cx.update(|cx| {
            editor::init(cx);
            workspace::init(app_state.clone(), cx);
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project"), project_tree)
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/project").as_ref()], cx).await;
        super::context::trust_for_test(&project, cx);
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(window.into(), cx);

        let thread_store = cx.new(|cx| ThreadStore::new(cx));

        let (message_editor, editor) = workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let message_editor = cx.new(|cx| {
                MessageEditor::new(
                    workspace_handle,
                    project.downgrade(),
                    Some(thread_store),
                    Default::default(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        max_lines: None,
                        min_lines: 1,
                    },
                    window,
                    cx,
                )
            });
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
            message_editor.read(cx).focus_handle(cx).focus(window, cx);
            let editor = message_editor.read(cx).editor().clone();
            (message_editor, editor)
        });

        (message_editor, editor, cx)
    }

    fn paste_external_paths(
        message_editor: &Entity<MessageEditor>,
        paths: Vec<PathBuf>,
        cx: &mut VisualTestContext,
    ) {
        cx.write_to_clipboard(ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(paths.into()))],
        });

        message_editor.update_in(cx, |message_editor, window, cx| {
            message_editor.paste(&Paste, window, cx);
        });
        cx.run_until_parked();
    }

    fn insert_dragged_project_paths(
        message_editor: &Entity<MessageEditor>,
        paths: Vec<&str>,
        cx: &mut VisualTestContext,
    ) {
        message_editor.update_in(cx, |message_editor, window, cx| {
            let workspace = message_editor
                .workspace
                .upgrade()
                .expect("message editor should keep workspace alive");
            let project = workspace.read(cx).project().clone();
            let worktree_id = project.update(cx, |project, cx| {
                let mut worktrees = project.worktrees(cx).collect::<Vec<_>>();
                assert_eq!(worktrees.len(), 1, "expected a single worktree");
                worktrees.pop().unwrap().read(cx).id()
            });

            let paths = paths
                .into_iter()
                .map(|path| ProjectPath {
                    worktree_id,
                    path: rel_path(path).into(),
                })
                .collect();

            message_editor.insert_dragged_files(paths, vec![], window, cx);
        });
        cx.run_until_parked();
    }

    async fn mention_contents(
        message_editor: &Entity<MessageEditor>,
        cx: &mut VisualTestContext,
    ) -> Vec<(MentionUri, Mention)> {
        message_editor
            .update(cx, |message_editor, cx| {
                message_editor
                    .mention_set
                    .update(cx, |mention_set, cx| mention_set.contents(false, cx))
            })
            .await
            .unwrap()
            .into_values()
            .collect::<Vec<_>>()
    }

    fn write_test_png_file(extension: Option<&str>) -> PathBuf {
        let bytes = base64::prelude::BASE64_STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==")
            .expect("decode png");
        let file_name = match extension {
            Some(extension) => format!("zed-agent-ui-test-{}.{}", uuid::Uuid::new_v4(), extension),
            None => format!("zed-agent-ui-test-{}", uuid::Uuid::new_v4()),
        };
        let path = std::env::temp_dir().join(file_name);
        std::fs::write(&path, bytes).expect("write temp png");
        path
    }

    // Helper that creates a minimal MessageEditor inside a window, returning both
    // the entity and the underlying VisualTestContext so callers can drive updates.
    async fn setup_message_editor(
        cx: &mut TestAppContext,
    ) -> (Entity<MessageEditor>, &mut VisualTestContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file.txt": ""})).await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        super::context::trust_for_test(&project, cx);

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    None,
                    Default::default(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                )
            })
        });

        cx.run_until_parked();
        (message_editor, cx)
    }

    #[gpui::test]
    async fn ssh_prompt_requires_a_fresh_human_draft(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, cx) = setup_message_editor(cx).await;
        let type_text = |text: &str, cx: &mut VisualTestContext| {
            message.update_in(cx, |editor, window, cx| {
                editor.editor.update(cx, |editor, cx| {
                    editor.replay_insert_event(text, None, window, cx)
                });
            });
            cx.run_until_parked();
        };
        message.update_in(cx, |editor, window, cx| {
            editor.insert_text("投标 UAT", window, cx)
        });
        type_text(" 请检查", cx);
        assert!(
            message
                .read_with(cx, |editor, cx| editor.ssh_prompt(cx))
                .is_none()
        );
        message.update_in(cx, |editor, window, cx| editor.clear(window, cx));
        type_text("帮我看看投标 UAT", cx);
        type_text(" 的 knowledge 服务", cx);
        assert_eq!(
            message
                .read_with(cx, |editor, cx| editor.ssh_prompt(cx))
                .as_deref(),
            Some("帮我看看投标 UAT 的 knowledge 服务")
        );
        message.update_in(cx, |editor, window, cx| {
            let previous = editor.text(cx);
            editor.set_message(vec![previous.into()], window, cx);
        });
        assert!(
            message
                .read_with(cx, |editor, cx| editor.ssh_prompt(cx))
                .is_none()
        );
        message.update_in(cx, |editor, window, cx| editor.clear(window, cx));
        type_text("帮我看看投标 UAT", cx);
        message.update_in(cx, |editor, window, cx| {
            editor.insert_text("\n> production", window, cx)
        });
        assert!(
            message
                .read_with(cx, |editor, cx| editor.ssh_prompt(cx))
                .is_none()
        );
        message.update_in(cx, |editor, window, cx| {
            editor.set_message(vec!["saved draft".into()], window, cx);
        });
        assert!(
            message
                .read_with(cx, |editor, cx| editor.ssh_prompt(cx))
                .is_none()
        );
    }

    #[gpui::test]
    async fn enhancement_is_one_edit_and_preserves_selections(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, cx) = setup_message_editor(cx).await;
        message.update_in(cx, |message, window, cx| {
            let editor = message.editor.clone();
            let buffer = editor
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
                .expect("draft buffer");
            buffer.update(cx, |buffer, _| {
                buffer.set_group_interval(std::time::Duration::from_millis(300))
            });
            message.insert_text("修复中文输入", window, cx);
            let original = message.enhancement_draft(cx).expect("original");
            editor.update(cx, |editor, cx| {
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([Point::new(0, 6)..Point::new(0, 12)]);
                });
            });
            let selection = |cx: &mut Context<MessageEditor>| {
                editor.update(cx, |editor, cx| {
                    let snapshot = editor.display_snapshot(cx);
                    editor.selections.newest::<Point>(&snapshot).range()
                })
            };
            let enhanced = "请修复中文输入，保留选区。\n并验证。";
            assert!(message.apply_enhancement(&original, enhanced, window, cx));
            assert_eq!(message.text(cx), enhanced);
            assert_eq!(selection(cx), Point::new(0, 9)..Point::new(0, 15));
            let result = message.enhancement_draft(cx).expect("enhanced");
            message.insert_text("拼音", window, cx);
            editor.update(cx, |editor, cx| editor.undo(&Undo, window, cx));
            assert_eq!(message.text(cx), enhanced);
            assert!(!result.matches(message, cx));
            editor.update(cx, |editor, cx| editor.undo(&Undo, window, cx));
            assert_eq!(message.text(cx), original.text());
            assert_eq!(selection(cx), Point::new(0, 6)..Point::new(0, 12));
            assert!(!message.apply_enhancement(&original, "旧请求", window, cx));
            editor.update(cx, |editor, cx| editor.redo(&Redo, window, cx));
            assert_eq!(message.text(cx), enhanced);
            assert_eq!(selection(cx), Point::new(0, 9)..Point::new(0, 15));
            let current = message.enhancement_draft(cx).expect("redone");
            assert!(message.apply_enhancement(&current, original.text(), window, cx));
            assert_eq!(message.text(cx), original.text());
            assert_eq!(selection(cx), Point::new(0, 6)..Point::new(0, 12));
        });
    }

    #[gpui::test]
    async fn enhancement_is_bound_to_the_original_editor_and_tracks_the_caret(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let text = "检查输入法";
        let draft = {
            let (message, cx) = setup_message_editor(cx).await;
            message.update_in(cx, |message, window, cx| {
                message.set_text(text, window, cx);
                message.enhancement_draft(cx).expect("first editor")
            })
        };
        let (message, cx) = setup_message_editor(cx).await;
        message.update_in(cx, |message, window, cx| {
            message.set_text(text, window, cx);
            assert!(!message.apply_enhancement(&draft, "另一条草稿", window, cx));
            assert_eq!(message.text(cx), text);
            let current = message.enhancement_draft(cx).expect("current editor");
            message.set_cursor_offset("检查".len(), window, cx);
            assert!(message.apply_enhancement(&current, "请检查输入法\r\n及其配置", window, cx));
            assert_eq!(message.text(cx), "请检查输入法\n及其配置");
            message.insert_text("中文", window, cx);
            assert_eq!(message.text(cx), "请检查中文输入法\n及其配置");
        });
    }

    #[gpui::test]
    async fn prediction_never_overwrites_composition_or_whitespace(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, cx) = setup_message_editor(cx).await;
        message.update_in(cx, |message, window, cx| {
            assert!(message.accepts_prediction(cx));
            message.set_read_only(true, cx);
            assert!(!message.accepts_prediction(cx));
            message.set_read_only(false, cx);
            for text in [" ", "\n", "第一行\n第二行"] {
                message.set_text(text, window, cx);
                assert!(!message.accepts_prediction(cx));
            }
            message.set_text("", window, cx);
            message.editor.update(cx, |editor, cx| {
                editor.replace_and_mark_text_in_range(None, "zhong", None, window, cx);
            });
            assert!(!message.accepts_prediction(cx));
            message.editor.update(cx, |editor, cx| {
                editor.replace_text_in_range(None, "中", window, cx);
            });
            assert_eq!(message.text(cx), "中");
        });
    }

    #[gpui::test]
    async fn enhancement_rejects_read_only_ime_and_stale_drafts(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, cx) = setup_message_editor(cx).await;
        message.update_in(cx, |message, window, cx| {
            for invalid in ["", " \n", "保留 [[LUMA_0]]"] {
                message.set_text(invalid, window, cx);
                assert!(message.enhancement_draft(cx).is_none());
            }
            message.set_text("分析问题", window, cx);
            let draft = message.enhancement_draft(cx).expect("draft");
            message.set_read_only(true, cx);
            assert!(message.enhancement_draft(cx).is_none());
            assert!(!message.apply_enhancement(&draft, "请分析问题", window, cx));
            message.set_read_only(false, cx);
            for invalid in ["", " \n", "分析问题", "分析 [[LUMA_0]]"] {
                assert!(!message.apply_enhancement(&draft, invalid, window, cx));
            }
            assert!(draft.matches(message, cx));
            message.editor.update(cx, |editor, cx| {
                editor.replace_and_mark_text_in_range(None, "zhong", None, window, cx);
            });
            assert!(message.enhancement_draft(cx).is_none());
            assert!(!message.apply_enhancement(&draft, "误写", window, cx));
            message.editor.update(cx, |editor, cx| {
                editor.replace_text_in_range(None, "中", window, cx);
            });
            assert!(message.enhancement_draft(cx).is_some());
            message.set_text(draft.text(), window, cx);
            assert!(!message.apply_enhancement(&draft, "误写", window, cx));
            assert_eq!(message.text(cx), draft.text());
        });
    }

    #[gpui::test]
    async fn enhancement_preserves_file_and_image_and_checks_markers(cx: &mut TestAppContext) {
        async fn contents(
            message: &Entity<MessageEditor>,
            cx: &mut VisualTestContext,
        ) -> Vec<acp_v2::ContentBlock> {
            message
                .update(cx, |message, cx| message.contents(false, cx))
                .await
                .expect("message contents")
                .0
        }

        init_test(cx);
        let (message, editor, mut cx) =
            setup_paste_test_message_editor(json!({"file.txt": "private file contents"}), cx).await;
        let (_, raw_image) = paste_test_image();
        paste_image_context(&message, vec![ClipboardEntry::Image(raw_image)], &mut cx);
        paste_external_paths(&message, vec![path!("/project/file.txt").into()], &mut cx);
        message.update_in(&mut cx, |message, window, cx| {
            assert!(message.enhancement_draft(cx).is_none());
            message.insert_text("请分析", window, cx);
        });
        let before = contents(&message, &mut cx).await;
        let [
            image @ acp_v2::ContentBlock::Image(_),
            _,
            file @ acp_v2::ContentBlock::ResourceLink(_),
            acp_v2::ContentBlock::Text(_),
        ] = before.as_slice()
        else {
            panic!("expected image and file mentions interleaved with text");
        };
        let original = message.update_in(&mut cx, |message, window, cx| {
            let draft = message.enhancement_draft(cx).expect("draft");
            assert_eq!(draft.text(), "[[LUMA_0]] [[LUMA_1]] 请分析");
            for invalid in [
                "分析 [[LUMA_1]]",
                "分析 [[LUMA_1]] [[LUMA_0]]",
                "分析 [[LUMA_0]] [[LUMA_0]] [[LUMA_1]]",
                "分析 [[LUMA_0]] [[LUMA_1]] [[LUMA_2]]",
                "分析 [[LUMA_0]] [[LUMA_01]]",
                "[[LUMA_0]] [[LUMA_1]]",
            ] {
                assert!(!message.apply_enhancement(&draft, invalid, window, cx));
                assert!(draft.matches(message, cx));
            }
            assert!(message.apply_enhancement(
                &draft,
                "对照 [[LUMA_0]] 和 [[LUMA_1]] 分析原因。",
                window,
                cx
            ));
            draft
        });
        let after = contents(&message, &mut cx).await;
        assert_eq!(
            after,
            vec![
                "对照 ".into(),
                image.clone(),
                " 和 ".into(),
                file.clone(),
                " 分析原因。".into()
            ]
        );
        editor.update_in(&mut cx, |editor, window, cx| editor.undo(&Undo, window, cx));
        assert_eq!(contents(&message, &mut cx).await, before);
        editor.update_in(&mut cx, |editor, window, cx| editor.redo(&Redo, window, cx));
        assert_eq!(contents(&message, &mut cx).await, after);
        message.update_in(&mut cx, |message, window, cx| {
            let result = message.enhancement_draft(cx).expect("result");
            assert!(message.apply_enhancement(&result, original.text(), window, cx));
        });
        assert_eq!(contents(&message, &mut cx).await, before);
        editor.update(&mut cx, |editor, cx| {
            assert_eq!(fold_ranges(editor, cx).len(), 2)
        });
        message.update_in(&mut cx, |message, window, cx| {
            let draft = message.enhancement_draft(cx).expect("restored");
            let text = message.text(cx);
            message.clear_mentions(cx);
            assert!(!message.apply_enhancement(
                &draft,
                "[[LUMA_0]] [[LUMA_1]] 分析原因",
                window,
                cx
            ));
            assert_eq!(message.text(cx), text);
        });
    }

    #[gpui::test]
    async fn enhancement_keeps_text_outside_right_biased_mentions(cx: &mut TestAppContext) {
        init_test(cx);
        let (message, cx) = setup_message_editor(cx).await;
        message.update_in(cx, |message, window, cx| {
            message
                .session_capabilities
                .write()
                .set_prompt_capabilities(
                    acp_v2::PromptCapabilities::new()
                        .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                );
            message.set_text("错误", window, cx);
            message.set_cursor_offset(0, window, cx);
            message.insert_selections(
                AgentContextSelection::Terminal(vec!["hidden log".to_owned()]),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let source = cx.new(|cx| language::Buffer::local("private code", cx));
        message.update_in(cx, |message, window, cx| {
            let buffer = source.read(cx);
            let range = buffer.anchor_before(0)..buffer.anchor_after(buffer.len());
            message.set_cursor_offset(0, window, cx);
            message.insert_selections(
                AgentContextSelection::Editor(vec![(source.clone(), range)]),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let (contents, tracked) = message
            .update_in(cx, |message, window, cx| {
                let original = message
                    .enhancement_draft(cx)
                    .expect("draft with selections");
                assert_eq!(original.text(), "[[LUMA_0]] [[LUMA_1]] 错误");
                assert!(!message.apply_enhancement(
                    &original,
                    "[[LUMA_0]] [[LUMA_1]]错误原因",
                    window,
                    cx
                ));
                assert!(message.apply_enhancement(
                    &original,
                    "请根据 [[LUMA_0]] 并结合 [[LUMA_1]] 解释错误原因",
                    window,
                    cx
                ));
                message.contents(false, cx)
            })
            .await
            .expect("selection contents");
        assert_eq!(tracked, vec![source]);
        assert!(matches!(&contents[..], [
            acp_v2::ContentBlock::Text(prefix),
            acp_v2::ContentBlock::Resource(selection),
            acp_v2::ContentBlock::Text(middle),
            acp_v2::ContentBlock::Resource(terminal),
            acp_v2::ContentBlock::Text(suffix)
        ] if prefix.text == "请根据 " && middle.text == " 并结合 " && suffix.text == " 解释错误原因" &&
            matches!(&selection.resource, acp_v2::EmbeddedResourceResource::TextResourceContents(text) if text.text == "private code") &&
            matches!(&terminal.resource, acp_v2::EmbeddedResourceResource::TextResourceContents(text) if text.text == "hidden log")
        ));
    }

    #[gpui::test]
    async fn test_set_message_plain_text(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;

        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "hello world".to_string(),
                ))],
                window,
                cx,
            );
        });

        let text = message_editor.update(cx, |editor, cx| editor.text(cx));
        assert_eq!(text, "hello world");
        assert!(!message_editor.update(cx, |editor, cx| editor.is_empty(cx)));
    }

    #[gpui::test]
    async fn test_source_message_known_text_remains_editable(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;

        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_source_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "original",
                ))],
                window,
                cx,
            );
        });
        let workspace = message_editor.read_with(cx, |editor, _| {
            editor.workspace.upgrade().expect("message workspace")
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(cx.new(|_| MessageEditorItem(message_editor.clone()))),
                    true,
                    true,
                    None,
                    window,
                    cx,
                );
            });
        });
        cx.focus(&message_editor);
        cx.simulate_input("edited");
        assert!(
            message_editor
                .update(cx, |editor, cx| editor.text(cx))
                .contains("edited")
        );
    }

    #[gpui::test]
    async fn test_source_message_unknown_content_indicated_with_known_text(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_read_only(true, cx);
            editor.set_source_message(
                vec![
                    acp_v2::ContentBlock::Text(acp_v2::TextContent::new("visible text")),
                    acp_v2::ContentBlock::Other(acp_v2::OtherContentBlock::new(
                        "_future",
                        Default::default(),
                    )),
                ],
                window,
                cx,
            );
            assert!(editor.text(cx).contains("visible text"));
            assert!(editor.text(cx).contains("Unsupported message content"));
        });
    }

    #[gpui::test]
    async fn test_source_message_unknown_annotation_indicated_with_text(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_read_only(true, cx);
            editor.set_source_message(
                vec![acp_v2::ContentBlock::Text(
                    acp_v2::TextContent::new("annotated text").annotations(
                        acp_v2::Annotations::new()
                            .audience(vec![acp_v2::Role::Other("_future".into())]),
                    ),
                )],
                window,
                cx,
            );
            assert!(editor.text(cx).contains("annotated text"));
            assert!(editor.text(cx).contains("Unsupported message content"));
        });
    }

    #[gpui::test]
    async fn test_set_message_normalizes_crlf_before_mention(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;

        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_message(
                vec![
                    acp_v2::ContentBlock::Text(acp_v2::TextContent::new("before\r\n".to_string())),
                    acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new(
                        "file.txt",
                        "file:///project/file.txt",
                    )),
                ],
                window,
                cx,
            );
        });

        let text = message_editor.update(cx, |editor, cx| editor.text(cx));
        assert_eq!(text, "before\n[@file.txt](file:///project/file.txt)");

        let mention_uris =
            message_editor.update(cx, |editor, cx| editor.mention_set.read(cx).mentions());
        assert_eq!(mention_uris.len(), 1);
    }

    #[gpui::test]
    async fn test_set_message_replaces_existing_content(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;

        // Set initial content.
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "old content".to_string(),
                ))],
                window,
                cx,
            );
        });

        // Replace with new content.
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "new content".to_string(),
                ))],
                window,
                cx,
            );
        });

        let text = message_editor.update(cx, |editor, cx| editor.text(cx));
        assert_eq!(
            text, "new content",
            "set_message should replace old content"
        );
    }

    #[gpui::test]
    async fn test_append_message_to_empty_editor(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;

        message_editor.update_in(cx, |editor, window, cx| {
            editor.append_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "appended".to_string(),
                ))],
                Some("\n\n"),
                window,
                cx,
            );
        });

        let text = message_editor.update(cx, |editor, cx| editor.text(cx));
        assert_eq!(
            text, "appended",
            "No separator should be inserted when the editor is empty"
        );
    }

    #[gpui::test]
    async fn test_append_message_to_non_empty_editor(cx: &mut TestAppContext) {
        init_test(cx);
        let (message_editor, cx) = setup_message_editor(cx).await;

        // Seed initial content.
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "initial".to_string(),
                ))],
                window,
                cx,
            );
        });

        // Append with separator.
        message_editor.update_in(cx, |editor, window, cx| {
            editor.append_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "appended".to_string(),
                ))],
                Some("\n\n"),
                window,
                cx,
            );
        });

        let text = message_editor.update(cx, |editor, cx| editor.text(cx));
        assert_eq!(
            text, "initial\n\nappended",
            "Separator should appear between existing and appended content"
        );
    }

    #[gpui::test]
    async fn test_append_message_preserves_mention_offset(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file.txt": "content"}))
            .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let message_editor = cx.update(|window, cx| {
            cx.new(|cx| {
                MessageEditor::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    None,
                    Default::default(),
                    "Test Agent".into(),
                    "Test",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                )
            })
        });

        cx.run_until_parked();

        // Seed plain-text prefix so the editor is non-empty before appending.
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "prefix text".to_string(),
                ))],
                window,
                cx,
            );
        });

        // Append a message that contains a ResourceLink mention.
        message_editor.update_in(cx, |editor, window, cx| {
            editor.append_message(
                vec![acp_v2::ContentBlock::ResourceLink(
                    acp_v2::ResourceLink::new("file.txt", "file:///project/file.txt"),
                )],
                Some("\n\n"),
                window,
                cx,
            );
        });

        cx.run_until_parked();

        // The mention should be registered in the mention_set so that contents()
        // will emit it as a structured block rather than plain text.
        let mention_uris =
            message_editor.update(cx, |editor, cx| editor.mention_set.read(cx).mentions());
        assert_eq!(
            mention_uris.len(),
            1,
            "Expected exactly one mention in the mention_set after append, got: {mention_uris:?}"
        );

        // The editor text should start with the prefix, then the separator, then
        // the mention placeholder — confirming the offset was computed correctly.
        let text = message_editor.update(cx, |editor, cx| editor.text(cx));
        assert!(
            text.starts_with("prefix text\n\n"),
            "Expected text to start with 'prefix text\\n\\n', got: {text:?}"
        );
    }
}
