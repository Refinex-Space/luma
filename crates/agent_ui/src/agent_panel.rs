mod entry;
mod legacy_history;
mod local_drafts;
mod terminal_entry;

pub use entry::NewThreadChoice;
use entry::native_runtime_available;
pub(crate) use entry::{ai_disabled, project_restriction};

use std::{
    cell::Cell,
    fmt,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use acp_thread::{
    AcpThread, AcpThreadEvent, AgentThreadEntry, AssistantMessageChunk, MentionUri,
    line_range_suffix,
};
use agent::{ContextServerRegistry, SharedThread, ThreadStore};
use agent_client_protocol::v2::schema as acp_v2;
use agent_servers::{AgentServer, NativeProvider};
use agent_settings::UserAgentsMd;
use collections::HashSet;
use db::kvp::{Dismissable, KeyValueStore};
use itertools::Itertools;
use project::agent_server_store::AllAgentServersSettings;
use project::{AgentId, ProjectItem};
use serde::{Deserialize, Serialize};

use zed_actions::{
    DecreaseBufferFontSize, IncreaseBufferFontSize, ResetBufferFontSize,
    agent::{
        AddSelectionToThread, ConflictContent, LogoutAgent, OpenSettings, ReauthenticateAgent,
        ResetAgentZoom, ResetOnboarding, ResolveConflictedFilesWithAgent,
        ResolveConflictsWithAgent, ReviewBranchDiff, SelectAgent,
    },
    assistant::{
        FocusAgent, ManageSkills, OpenGlobalAgentsMdRules, OpenProjectAgentsMdRules, Toggle,
        ToggleFocus,
    },
};

use crate::ExpandMessageEditor;
use crate::agent_connection_store::AgentConnectionStore;
use crate::completion_provider::{AgentContextSelection, AgentContextSource};
use crate::message_editor::QualityContext;
use crate::system_notifications::NotificationTag;
use crate::terminal_thread_metadata_store::{
    TerminalThreadMetadata, TerminalThreadMetadataStore, compose_terminal_thread_title,
    normalize_terminal_custom_title, terminal_title_without_prefix,
};
use crate::thread_metadata_store::{ThreadId, ThreadMetadataStore, ThreadMetadataStoreEvent};
use crate::{
    Agent, AgentInitialContent, AgentThreadSource, ExternalSourcePrompt, NewExternalAgentThread,
    NewNativeAgentThreadFromSummary,
};
use crate::{
    AgentDiffPane, ConversationView, CopyThreadToClipboard, Follow, LoadThreadFromClipboard,
    NewTerminalThread, NewThread, OpenActiveThreadAsMarkdown, OpenAgentDiff, RenameSelectedThread,
    ResetFastModeWarnings, ResetTrialEndUpsell, ResetTrialUpsell, ShowAllSidebarThreadMetadata,
    ShowThreadMetadata, ToggleNewThreadMenu, ToggleOptionsMenu,
    conversation_view::{
        AcpThreadViewEvent, RootThreadUpdated, ThreadView, reset_fast_mode_warnings,
    },
    ui::EndTrialUpsell,
};
use agent_settings::AgentSettings;
use ai_onboarding::AgentPanelOnboarding;
use anyhow::{Context as _, Result, anyhow};
#[cfg(feature = "audio")]
use audio::{Audio, Sound};
use chrono::{DateTime, Utc};
use client::UserStore;
use cloud_api_types::Plan;
use collections::HashMap;
use editor::{Editor, MultiBuffer};
use extension_host::ExtensionStore;
use feature_flags::{CreateThreadToolFeatureFlag, FeatureFlagAppExt as _};

use fs::Fs;
use futures::FutureExt as _;
use gpui::{
    Action, Anchor, Animation, AnimationExt, AnyElement, App, AsyncWindowContext, ClipboardItem,
    Entity, EventEmitter, ExternalPaths, FocusHandle, Focusable, KeyContext, Pixels, Subscription,
    Task, TaskExt, WeakEntity, prelude::*, pulsating_between,
};
use language::LanguageRegistry;
use language_model::LanguageModelRegistry;
use notifications::status_toast::StatusToast;
use project::{Project, ProjectPath, Worktree};
use settings::{NotifyWhenAgentWaiting, Settings, SettingsStore, update_settings_file};

use search::{BufferSearchBar, buffer_search::Deploy as DeployBufferSearch};
use terminal::Event as TerminalEvent;
#[cfg(any(test, feature = "test-support"))]
use terminal::terminal_settings::TerminalSettings;
use terminal_view::TerminalView;
use text::OffsetRangeExt;
use theme_settings::ThemeSettings;
use ui::{
    ContextMenu, ContextMenuEntry, GradientFade, IconButton, Indicator, KeyBinding, PopoverMenu,
    PopoverMenuHandle, ProjectEmptyState, Tooltip, prelude::*, utils::WithRemSize,
};
use util::ResultExt as _;
use workspace::{
    CollaboratorId, DraggedSelection, DraggedTab, MultiWorkspace, PathList, SerializedPathList,
    ToggleWorkspaceSidebar, ToggleZoom, ToolbarItemView, Workspace, WorkspaceId,
    dock::{DockPosition, Panel, PanelEvent},
    item::{ItemEvent, ItemHandle},
    notifications::NotifyTaskExt as _,
};

struct AgentAccountLabels {
    status: watch::Receiver<Option<acp_v2::AuthStatusResponse>>,
    _updates: Task<()>,
}

impl AgentAccountLabels {
    fn new(
        status: watch::Receiver<Option<acp_v2::AuthStatusResponse>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut updates = status.clone();
        Self {
            status,
            _updates: cx.spawn(async move |this, cx| {
                while updates.changed().await.is_ok() {
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }),
        }
    }
}

impl Render for AgentAccountLabels {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let status = self.status.borrow();
        let mut rows = v_flex().px_2();
        if let Some(status) = status.as_ref() {
            let has_active = status
                .accounts
                .iter()
                .any(|account| account.active == Some(true));
            for account in &status.accounts {
                if has_active && account.active != Some(true) {
                    continue;
                }
                let detail = [
                    &account.organization,
                    &account.name,
                    &account.email,
                    &account.description,
                ]
                .into_iter()
                .filter_map(|field| field.as_deref())
                .find(|text| !text.is_empty());
                let label = match detail {
                    Some(detail) => format!("{} · {detail}", account.label),
                    None => account.label.clone(),
                };
                rows = rows.child(
                    Label::new(label)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                );
            }
        }
        rows
    }
}

const AGENT_PANEL_KEY: &str = "agent_panel";
const MIN_PANEL_WIDTH: Pixels = px(300.);
const LAST_USED_AGENT_KEY: &str = "agent_panel__last_used_external_agent";
const LAST_CREATED_ENTRY_KIND_KEY: &str = "agent_panel__last_created_entry_kind";
const TERMINAL_AGENT_TELEMETRY_ID: &str = "terminal";
const TERMINAL_INIT_COMMAND_STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const KNOWN_TERMINAL_AGENT_COMMANDS: &[&str] = &[
    "agent", // Unfortunately, both Cursor cli + grok
    "agy",
    "aider",
    "amp",
    "claude",
    "codex",
    "copilot",
    "crush",
    "devin",
    "droid",
    "gemini",
    "goose",
    "grok",
    "openhands",
    "opencode",
    "pi",
    "qwen",
];

fn is_known_terminal_agent_command(command: &str) -> bool {
    KNOWN_TERMINAL_AGENT_COMMANDS.contains(&command)
}

fn terminal_program_to_report(
    last_observed_program: &mut Option<String>,
    current_program: Option<String>,
) -> Option<String> {
    let current_program =
        current_program.filter(|program| is_known_terminal_agent_command(program));
    let program_to_report =
        if current_program.is_some() && current_program != *last_observed_program {
            current_program.clone()
        } else {
            None
        };
    *last_observed_program = current_program;
    program_to_report
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct TerminalId(uuid::Uuid);

impl TerminalId {
    #[cfg(any(test, feature = "test-support"))]
    pub fn test_new() -> Self {
        Self::new()
    }

    pub(crate) fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }

    pub(crate) fn to_key_string(self) -> String {
        self.0.hyphenated().to_string()
    }

    pub(crate) fn from_key_string(key: &str) -> anyhow::Result<Self> {
        Ok(Self(uuid::Uuid::parse_str(key)?))
    }
}

impl fmt::Display for TerminalId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

#[derive(Clone, Debug)]
pub struct AgentPanelTerminalInfo {
    pub agent: Option<Agent>,
    pub id: TerminalId,
    pub title: SharedString,
    pub created_at: DateTime<Utc>,
    pub has_notification: bool,
    pub custom_title: Option<SharedString>,
    pub working_directory: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
struct LastUsedAgent {
    agent: Agent,
}

#[derive(Serialize, Deserialize)]
struct LastCreatedEntryKind {
    entry_kind: AgentPanelEntryKind,
}

struct SourcePanelInitialization {
    agent: Agent,
    initial_content: Option<AgentInitialContent>,
}

/// Reads the most recently used agent across all workspaces. Used as a fallback
/// when opening a workspace that has no per-workspace agent preference yet.
fn read_global_last_used_agent(kvp: &KeyValueStore) -> Option<Agent> {
    kvp.read_kvp(LAST_USED_AGENT_KEY)
        .log_err()
        .flatten()
        .and_then(|json| serde_json::from_str::<LastUsedAgent>(&json).log_err())
        .map(|entry| entry.agent)
}

async fn write_global_last_used_agent(kvp: KeyValueStore, agent: Agent) {
    if let Some(json) = serde_json::to_string(&LastUsedAgent { agent }).log_err() {
        kvp.write_kvp(LAST_USED_AGENT_KEY.to_string(), json)
            .await
            .log_err();
    }
}

fn read_global_last_created_entry_kind(kvp: &KeyValueStore) -> Option<AgentPanelEntryKind> {
    kvp.read_kvp(LAST_CREATED_ENTRY_KIND_KEY)
        .log_err()
        .flatten()
        .and_then(|json| serde_json::from_str::<LastCreatedEntryKind>(&json).log_err())
        .map(|entry| entry.entry_kind)
}

fn project_agents_md_path(
    project: &Entity<Project>,
    require_existing_file: bool,
    cx: &App,
) -> Option<PathBuf> {
    let rel_path = util::rel_path::RelPath::from_unix_str("AGENTS.md").ok()?;
    project
        .read(cx)
        .visible_worktrees(cx)
        .next()
        .and_then(|worktree| {
            let worktree = worktree.read(cx);

            if require_existing_file {
                let entry = worktree.entry_for_path(rel_path)?;
                if !entry.is_file() {
                    return None;
                }
            }

            Some(worktree.absolutize(rel_path))
        })
}

pub(crate) fn open_global_rules(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let agents_file = paths::agents_file().clone();
    if workspace.project().read(cx).is_local() {
        workspace
            .open_abs_path(
                agents_file,
                workspace::OpenOptions {
                    focus: Some(true),
                    ..Default::default()
                },
                window,
                cx,
            )
            .detach_and_log_err(cx);
        return;
    }

    // The global rules are on this machine, and `open_abs_path` would look for
    // them on the project's machine, so show them read-only.
    let fs = workspace.app_state().fs.clone();
    cx.spawn_in(window, async move |workspace, cx| {
        // A local project opens the missing file so it can be created, but a
        // read-only buffer can't create it.
        if !fs.is_file(&agents_file).await {
            return workspace.update(cx, |workspace, cx| {
                struct NoGlobalRulesToast;
                workspace.show_toast(
                    workspace::Toast::new(
                        workspace::notifications::NotificationId::unique::<NoGlobalRulesToast>(),
                        format!(
                            "No global rules yet. Create {} on this machine to add them.",
                            agents_file.display()
                        ),
                    )
                    .autohide(),
                    cx,
                );
            });
        }
        let content = fs.load(&agents_file).await?;
        let title = agents_file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        workspace.update_in(cx, |workspace, window, cx| {
            crate::ui::open_read_only_markdown_buffer(workspace, title, content, window, cx);
        })
    })
    .detach_and_notify_err(workspace.weak_handle(), window, cx);
}

fn open_project_rules(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    if let Some(path) = project_agents_md_path(workspace.project(), false, cx) {
        workspace
            .open_abs_path(
                path,
                workspace::OpenOptions {
                    focus: Some(true),
                    ..Default::default()
                },
                window,
                cx,
            )
            .detach_and_log_err(cx);
    }
}

async fn write_global_last_created_entry_kind(kvp: KeyValueStore, entry_kind: AgentPanelEntryKind) {
    if let Some(json) = serde_json::to_string(&LastCreatedEntryKind { entry_kind }).log_err() {
        kvp.write_kvp(LAST_CREATED_ENTRY_KIND_KEY.to_string(), json)
            .await
            .log_err();
    }
}

fn read_serialized_panel(
    workspace_id: workspace::WorkspaceId,
    kvp: &KeyValueStore,
) -> Option<SerializedAgentPanel> {
    let scope = kvp.scoped(AGENT_PANEL_KEY);
    let key = i64::from(workspace_id).to_string();
    scope
        .read(&key)
        .log_err()
        .flatten()
        .and_then(|json| serde_json::from_str::<SerializedAgentPanel>(&json).log_err())
}

async fn save_serialized_panel(
    workspace_id: workspace::WorkspaceId,
    panel: SerializedAgentPanel,
    kvp: KeyValueStore,
) -> Result<()> {
    let scope = kvp.scoped(AGENT_PANEL_KEY);
    let key = i64::from(workspace_id).to_string();
    scope.write(key, serde_json::to_string(&panel)?).await?;
    Ok(())
}

/// Migration: reads the original single-panel format stored under the
/// `"agent_panel"` KVP key before per-workspace keying was introduced.
fn read_legacy_serialized_panel(kvp: &KeyValueStore) -> Option<SerializedAgentPanel> {
    kvp.read_kvp(AGENT_PANEL_KEY)
        .log_err()
        .flatten()
        .and_then(|json| serde_json::from_str::<SerializedAgentPanel>(&json).log_err())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThreadTitleRegenerationResult {
    NotOpen,
    Started,
    NoModel,
    AlreadyGenerating,
}

fn handoff_content(thread: &AcpThread) -> Option<AgentInitialContent> {
    // Send only the last exchange as editable text. Never copy tool I/O, reasoning,
    // attachments, permission requests or an unsent draft to a different runtime.
    if thread.status() != acp_thread::ThreadStatus::Idle {
        return None;
    }
    let entries = thread.entries();
    let start = entries
        .iter()
        .rposition(|entry| matches!(entry, AgentThreadEntry::UserMessage(_)))?;
    let mut content = String::new();
    let mut task_heading = Some(ui::t("Task"));
    let mut response_heading = Some(ui::t("Previous response"));
    for entry in entries.get(start..)? {
        match entry {
            AgentThreadEntry::UserMessage(message)
                if !message
                    .meta
                    .as_ref()
                    .is_some_and(|meta| meta.contains_key("luma.dev/replayed-input")) =>
            {
                append_handoff_text(&mut content, &mut task_heading, &message.content)?;
            }
            AgentThreadEntry::AssistantMessage(message) if !message.is_subagent_output => {
                for chunk in &message.chunks {
                    if let AssistantMessageChunk::Message { block, .. } = chunk {
                        append_handoff_text(&mut content, &mut response_heading, block)?;
                    }
                }
            }
            _ => {}
        }
        if content.len() >= HANDOFF_TEXT_LIMIT {
            break;
        }
    }
    if content.is_empty() || crate::message_editor::context::check_text(&content).is_err() {
        return None;
    }
    if content.len() > HANDOFF_TEXT_LIMIT {
        content.truncate(content.floor_char_boundary(HANDOFF_TEXT_LIMIT - '…'.len_utf8()));
        content.push('…');
    }
    Some(AgentInitialContent::ContentBlock {
        blocks: vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            content,
        ))],
        auto_submit: false,
    })
}

const HANDOFF_TEXT_LIMIT: usize = 16 * 1024;

fn visible_handoff_text(text: &acp_v2::TextContent) -> bool {
    text.annotations
        .as_ref()
        .and_then(|annotations| annotations.audience.as_ref())
        .is_none_or(|audience| audience.contains(&acp_v2::Role::User))
}

fn append_handoff_text(
    output: &mut String,
    heading: &mut Option<&str>,
    message: &acp_thread::MessageContent,
) -> Option<()> {
    let mut first = true;
    for block in
        crate::message_editor::MessageEditor::without_editor_context(message.source_blocks())
    {
        let acp_v2::ContentBlock::Text(text) = block else {
            continue;
        };
        if text.text.is_empty()
            || output.len() >= HANDOFF_TEXT_LIMIT
            || !visible_handoff_text(&text)
        {
            continue;
        }
        // Check before cutting a block: a partial credential can be shorter
        // than the detection threshold once the 16 KiB limit is applied.
        crate::message_editor::context::check_text(&text.text).ok()?;
        if first {
            if let Some(heading) = heading.take() {
                if !output.is_empty() {
                    output.push_str("\n\n");
                }
                output.push_str(heading);
                output.push('\n');
            } else if !output.ends_with('\n') && !text.text.starts_with('\n') {
                output.push('\n');
            }
            first = false;
        }
        let remaining = HANDOFF_TEXT_LIMIT.saturating_sub(output.len());
        output.push_str(&text.text[..text.text.floor_char_boundary(remaining)]);
        if text.text.len() > remaining {
            output.push('…');
            break;
        }
    }
    Some(())
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
enum AgentPanelEntryKind {
    #[default]
    Thread,
    Terminal,
}

#[derive(Serialize, Deserialize, Debug)]
struct SerializedAgentPanel {
    selected_agent: Option<Agent>,
    #[serde(default)]
    last_created_entry_kind: AgentPanelEntryKind,
    #[serde(default)]
    terminal_preferences: HashSet<NativeProvider>,
    #[serde(default)]
    local_drafts: HashMap<ThreadId, local_drafts::LocalDraft>,
    #[serde(default)]
    active_local_draft: Option<ThreadId>,
    #[serde(default)]
    last_active_thread: Option<SerializedActiveThread>,
    #[serde(default)]
    last_active_terminal_id: Option<String>,
    #[serde(default)]
    new_draft_thread_id: Option<ThreadId>,
}

#[derive(Serialize, Deserialize, Debug)]
struct SerializedActiveThread {
    /// For drafts this is `None`; use `thread_id` to address them instead.
    session_id: Option<String>,
    /// Optional for back-compat with older serialized payloads that only carried `session_id`.
    #[serde(default)]
    thread_id: Option<ThreadId>,
    agent_type: Agent,
    title: Option<String>,
    work_dirs: Option<SerializedPathList>,
}

pub fn init(cx: &mut App) {
    cx.observe_new(
        |workspace: &mut Workspace, _window, _cx: &mut Context<Workspace>| {
            workspace
                .register_action(|workspace, _: &NewThread, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.new_thread_with_workspace(Some(workspace), window, cx)
                        });
                        workspace.focus_panel::<AgentPanel>(window, cx);
                    }
                })
                .register_action(|workspace, _: &NewTerminalThread, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.new_terminal(
                                Some(workspace),
                                AgentThreadSource::AgentPanel,
                                window,
                                cx,
                            )
                        });
                        workspace.focus_panel::<AgentPanel>(window, cx);
                    }
                })
                .register_action(
                    |workspace, action: &NewNativeAgentThreadFromSummary, window, cx| {
                        if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                            panel.update(cx, |panel, cx| {
                                panel.new_native_agent_thread_from_summary(action, window, cx)
                            });
                            workspace.focus_panel::<AgentPanel>(window, cx);
                        }
                    },
                )
                .register_action(|workspace, _: &ExpandMessageEditor, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| panel.expand_message_editor(window, cx));
                    }
                })
                .register_action(|workspace, _: &OpenSettings, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| panel.open_configuration(window, cx));
                    }
                })
                .register_action(|workspace, action: &NewExternalAgentThread, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| {
                            panel.new_external_agent_thread(action, window, cx);
                        });
                    }
                })
                .register_action(|workspace, action: &SelectAgent, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            let id = AgentId::new(action.agent.clone());
                            if NativeProvider::from_id(&id).is_none() {
                                panel.select_agent(id.into(), window, cx);
                            }
                        });
                    }
                })
                .register_action(|workspace, action: &ManageSkills, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| panel.manage_skills(action, window, cx));
                    }
                })
                .register_action(|workspace, _: &OpenGlobalAgentsMdRules, window, cx| {
                    open_global_rules(workspace, window, cx);
                })
                .register_action(|workspace, _: &OpenProjectAgentsMdRules, window, cx| {
                    open_project_rules(workspace, window, cx);
                })
                .register_action(|workspace, _: &Follow, window, cx| {
                    workspace.follow(CollaboratorId::Agent, window, cx);
                })
                .register_action(|workspace, _: &OpenAgentDiff, window, cx| {
                    let thread = workspace
                        .panel::<AgentPanel>(cx)
                        .and_then(|panel| panel.read(cx).active_conversation_view().cloned())
                        .and_then(|conversation| {
                            conversation
                                .read(cx)
                                .root_thread_view()
                                .map(|r| r.read(cx).thread.clone())
                        });

                    if let Some(thread) = thread {
                        AgentDiffPane::deploy_in_workspace(thread, workspace, window, cx);
                    }
                })
                .register_action(|workspace, _: &ToggleOptionsMenu, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| {
                            panel.toggle_options_menu(&ToggleOptionsMenu, window, cx);
                        });
                    }
                })
                .register_action(|workspace, _: &ToggleNewThreadMenu, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| {
                            panel.toggle_new_thread_menu(&ToggleNewThreadMenu, window, cx);
                        });
                    }
                })
                .register_action(|_workspace, _: &ResetOnboarding, window, cx| {
                    window.dispatch_action(workspace::RestoreBanner.boxed_clone(), cx);
                    window.refresh();
                })
                .register_action(|workspace, _: &ResetTrialUpsell, _window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, _| {
                            panel
                                .new_user_onboarding_upsell_dismissed
                                .store(false, Ordering::Release);
                        });
                    }
                    OnboardingUpsell::set_dismissed(false, cx);
                })
                .register_action(|_workspace, _: &ResetTrialEndUpsell, _window, cx| {
                    TrialEndUpsell::set_dismissed(false, cx);
                })
                .register_action(|_workspace, _: &ResetFastModeWarnings, _window, cx| {
                    reset_fast_mode_warnings(cx);
                })
                .register_action(|workspace, _: &ResetAgentZoom, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.reset_agent_zoom(window, cx);
                        });
                    }
                })
                .register_action(|workspace, _: &CopyThreadToClipboard, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.copy_thread_to_clipboard(window, cx);
                        });
                    }
                })
                .register_action(|workspace, _: &LoadThreadFromClipboard, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| {
                            panel.load_thread_from_clipboard(window, cx);
                        });
                    }
                })
                .register_action(|workspace, _: &ShowThreadMetadata, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.show_thread_metadata(&ShowThreadMetadata, window, cx);
                        });
                    }
                })
                .register_action(|workspace, _: &ShowAllSidebarThreadMetadata, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.show_all_sidebar_thread_metadata(
                                &ShowAllSidebarThreadMetadata,
                                window,
                                cx,
                            );
                        });
                    }
                })
                .register_action(|workspace, action: &ReviewBranchDiff, window, cx| {
                    let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
                        return;
                    };

                    if let Err(error) = crate::message_editor::context::check_git_diff(
                        workspace.project(),
                        &action.diff_text,
                        cx,
                    ) {
                        workspace.show_error(error, cx);
                        return;
                    }
                    let mention_uri = MentionUri::GitDiff {
                        base_ref: action.base_ref.to_string(),
                    };
                    let diff_uri = mention_uri.to_uri().to_string();

                    let content_blocks = vec![
                        acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                            "Please review this branch diff carefully. Point out any issues, \
                             potential bugs, or improvement opportunities you find.\n\n"
                                .to_string(),
                        )),
                        acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource::new(
                            acp_v2::EmbeddedResourceResource::TextResourceContents(
                                acp_v2::TextResourceContents::new(
                                    action.diff_text.to_string(),
                                    diff_uri,
                                ),
                            ),
                        )),
                    ];

                    workspace.focus_panel::<AgentPanel>(window, cx);

                    panel.update(cx, |panel, cx| {
                        panel.external_thread(
                            None,
                            None,
                            None,
                            None,
                            Some(AgentInitialContent::ContentBlock {
                                blocks: content_blocks,
                                auto_submit: false,
                            }),
                            true,
                            AgentThreadSource::GitPanel,
                            window,
                            cx,
                        );
                    });
                })
                .register_action(
                    |workspace, action: &ResolveConflictsWithAgent, window, cx| {
                        let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
                            return;
                        };

                        let content_blocks = build_conflict_resolution_prompt(&action.conflicts);

                        workspace.focus_panel::<AgentPanel>(window, cx);

                        panel.update(cx, |panel, cx| {
                            panel.external_thread(
                                None,
                                None,
                                None,
                                None,
                                Some(AgentInitialContent::ContentBlock {
                                    blocks: content_blocks,
                                    auto_submit: false,
                                }),
                                true,
                                AgentThreadSource::GitPanel,
                                window,
                                cx,
                            );
                        });
                    },
                )
                .register_action(
                    |workspace, action: &ResolveConflictedFilesWithAgent, window, cx| {
                        let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
                            return;
                        };

                        let content_blocks =
                            build_conflicted_files_resolution_prompt(&action.conflicted_file_paths);

                        workspace.focus_panel::<AgentPanel>(window, cx);

                        panel.update(cx, |panel, cx| {
                            panel.external_thread(
                                None,
                                None,
                                None,
                                None,
                                Some(AgentInitialContent::ContentBlock {
                                    blocks: content_blocks,
                                    auto_submit: false,
                                }),
                                true,
                                AgentThreadSource::GitPanel,
                                window,
                                cx,
                            );
                        });
                    },
                )
                .register_action(
                    |workspace: &mut Workspace, _: &AddSelectionToThread, window, cx| {
                        let Some(agent_panel) = workspace.panel::<AgentPanel>(cx) else {
                            return;
                        };

                        let source = AgentContextSource::from_focused(workspace, window, cx);
                        let source = source.or_else(|| {
                            let cached = agent_panel.read(cx).last_context_source.clone()?;
                            cached.exists(workspace, cx).then_some(cached)
                        });
                        let source =
                            source.or_else(|| AgentContextSource::from_active(workspace, cx));

                        let Some(source) = source else {
                            return;
                        };

                        let Some(selection) = source.read_selection(workspace, true, cx) else {
                            return;
                        };

                        if !agent_panel.focus_handle(cx).contains_focused(window, cx) {
                            workspace.toggle_panel_focus::<AgentPanel>(window, cx);
                        }

                        agent_panel.update(cx, |panel, cx| {
                            panel.last_context_source = Some(source.clone());
                            if let Some(conversation_view) = panel.active_conversation_view() {
                                conversation_view.update(cx, |conversation_view, cx| {
                                    if conversation_view.active_thread().is_some() {
                                        cx.defer_in(
                                            window,
                                            move |conversation_view, window, cx| {
                                                conversation_view
                                                    .insert_selection(selection, window, cx);
                                            },
                                        );
                                    } else {
                                        conversation_view.insert_selection(selection, window, cx);
                                    }
                                });
                                return;
                            }

                            let Some(id) = panel.active_terminal_id() else {
                                return;
                            };
                            let Some(target) = panel.terminals.get(&id) else {
                                return;
                            };
                            let original = target.view.entity_id();
                            cx.defer_in(window, move |panel, window, cx| {
                                if panel.active_terminal_id() != Some(id) {
                                    return;
                                }
                                let Some(target) = panel
                                    .terminals
                                    .get(&id)
                                    .filter(|terminal| terminal.view.entity_id() == original)
                                else {
                                    return;
                                };
                                match target.checked_selection(
                                    &source,
                                    &selection,
                                    &panel.project,
                                    cx,
                                ) {
                                    Ok(text) if !text.is_empty() => {
                                        target.view.update(cx, |view, cx| {
                                            view.terminal()
                                                .update(cx, |terminal, _| terminal.paste(&text));
                                            window.focus(&view.focus_handle(cx), cx);
                                        });
                                    }
                                    Ok(_) => {}
                                    Err(error) => AgentPanel::show_deferred_toast(
                                        &panel.workspace,
                                        error.to_string(),
                                        cx,
                                    ),
                                }
                            });
                        });
                    },
                )
                .register_action(|workspace, _: &menu::Cancel, _window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        let dismissed =
                            panel.update(cx, |panel, cx| panel.dismiss_all_notifications(cx));
                        if dismissed {
                            return;
                        }
                    }
                    cx.propagate();
                });
        },
    )
    .detach();
}

fn format_selection_for_terminal(
    selection: &AgentContextSelection,
    project: &Entity<Project>,
    working_directory: Option<&std::path::Path>,
    cx: &App,
) -> String {
    match selection {
        AgentContextSelection::Editor(ranges) => {
            let path_style = project.read(cx).path_style(cx);
            let mut parts: Vec<String> = Vec::new();
            for (buffer, range) in ranges {
                let buffer = buffer.read(cx);
                let Some(project_path) = buffer.project_path(cx) else {
                    continue;
                };
                let snapshot = buffer.snapshot();
                let point_range = range.to_point(&snapshot);
                let line_range = point_range.start.row..=point_range.end.row;
                let path = mention_path_for_terminal(
                    project,
                    &project_path,
                    working_directory,
                    path_style,
                    cx,
                );
                parts.push(format!("{path}{}", line_range_suffix(&line_range)));
            }
            if parts.is_empty() {
                String::new()
            } else {
                // Trailing space so the mention doesn't fuse with the next input.
                format!("{} ", parts.join(" "))
            }
        }
        AgentContextSelection::Terminal(texts) => texts.join("\n"),
    }
}

/// Path for a terminal mention: relative to the terminal cwd if possible, else absolute.
fn mention_path_for_terminal(
    project: &Entity<Project>,
    project_path: &ProjectPath,
    working_directory: Option<&std::path::Path>,
    path_style: util::paths::PathStyle,
    cx: &App,
) -> String {
    let abs_path = project.read(cx).absolute_path(project_path, cx);
    match (abs_path, working_directory) {
        (Some(abs_path), Some(working_directory)) => path_style
            .strip_prefix(&abs_path, working_directory)
            .unwrap_or(&abs_path)
            .to_string_lossy()
            .into_owned(),
        (Some(abs_path), None) => abs_path.to_string_lossy().into_owned(),
        (None, _) => project_path.path.display(path_style).into_owned(),
    }
}

fn conflict_resource_block(conflict: &ConflictContent) -> acp_v2::ContentBlock {
    let mention_uri = MentionUri::MergeConflict {
        file_path: conflict.file_path.clone(),
    };
    acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource::new(
        acp_v2::EmbeddedResourceResource::TextResourceContents(acp_v2::TextResourceContents::new(
            conflict.conflict_text.clone(),
            mention_uri.to_uri().to_string(),
        )),
    ))
}

fn build_conflict_resolution_prompt(conflicts: &[ConflictContent]) -> Vec<acp_v2::ContentBlock> {
    if conflicts.is_empty() {
        return Vec::new();
    }

    let mut blocks = Vec::new();

    if conflicts.len() == 1 {
        let conflict = &conflicts[0];

        blocks.push(acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            "Please resolve the following merge conflict in ",
        )));
        let mention = MentionUri::File {
            abs_path: PathBuf::from(conflict.file_path.clone()),
        };
        blocks.push(acp_v2::ContentBlock::ResourceLink(
            acp_v2::ResourceLink::new(mention.name(), mention.to_uri()),
        ));

        blocks.push(acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            indoc::formatdoc!(
                "\nThe conflict is between branch `{ours}` (ours) and `{theirs}` (theirs).

                Analyze both versions carefully and resolve the conflict by editing \
                the file directly. Choose the resolution that best preserves the intent \
                of both changes, or combine them if appropriate.

                ",
                ours = conflict.ours_branch_name,
                theirs = conflict.theirs_branch_name,
            ),
        )));
    } else {
        let n = conflicts.len();
        let unique_files: HashSet<&str> = conflicts.iter().map(|c| c.file_path.as_str()).collect();
        let ours = &conflicts[0].ours_branch_name;
        let theirs = &conflicts[0].theirs_branch_name;
        blocks.push(acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            indoc::formatdoc!(
                "Please resolve all {n} merge conflicts below.

                The conflicts are between branch `{ours}` (ours) and `{theirs}` (theirs).

                For each conflict, analyze both versions carefully and resolve them \
                by editing the file{suffix} directly. Choose resolutions that best preserve \
                the intent of both changes, or combine them if appropriate.

                ",
                suffix = if unique_files.len() > 1 { "s" } else { "" },
            ),
        )));
    }

    for conflict in conflicts {
        blocks.push(conflict_resource_block(conflict));
    }

    blocks
}

fn build_conflicted_files_resolution_prompt(
    conflicted_file_paths: &[String],
) -> Vec<acp_v2::ContentBlock> {
    if conflicted_file_paths.is_empty() {
        return Vec::new();
    }

    let instruction = indoc::indoc!(
        "The following files have unresolved merge conflicts. Please open each \
         file, find the conflict markers (`<<<<<<<` / `=======` / `>>>>>>>`), \
         and resolve every conflict by editing the files directly.

         Choose resolutions that best preserve the intent of both changes, \
         or combine them if appropriate.

         Files with conflicts:
         ",
    );

    let mut content = vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
        instruction,
    ))];
    for path in conflicted_file_paths {
        let mention = MentionUri::File {
            abs_path: PathBuf::from(path),
        };
        content.push(acp_v2::ContentBlock::ResourceLink(
            acp_v2::ResourceLink::new(mention.name(), mention.to_uri()),
        ));
        content.push(acp_v2::ContentBlock::Text(acp_v2::TextContent::new("\n")));
    }
    content
}

fn format_timestamp_human(dt: &DateTime<Utc>) -> String {
    let now = Utc::now();
    let duration = now.signed_duration_since(*dt);

    let relative = if duration.num_seconds() < 0 {
        "in the future".to_string()
    } else if duration.num_seconds() < 60 {
        let seconds = duration.num_seconds();
        format!("{seconds} seconds ago")
    } else if duration.num_minutes() < 60 {
        let minutes = duration.num_minutes();
        format!("{minutes} minutes ago")
    } else if duration.num_hours() < 24 {
        let hours = duration.num_hours();
        format!("{hours} hours ago")
    } else {
        let days = duration.num_days();
        format!("{days} days ago")
    };

    format!("{} ({})", dt.to_rfc3339(), relative)
}

/// Used for `dev: show thread metadata` action
fn thread_metadata_to_debug_json(
    metadata: &crate::thread_metadata_store::ThreadMetadata,
) -> serde_json::Value {
    serde_json::json!({
        "thread_id": metadata.thread_id,
        "session_id": metadata.session_id.as_ref().map(|s| s.0.to_string()),
        "agent_id": metadata.agent_id.0.to_string(),
        "title": metadata.title.as_ref().map(|t| t.to_string()),
        "title_override": metadata.title_override.as_ref().map(|t| t.to_string()),
        "updated_at": format_timestamp_human(&metadata.updated_at),
        "created_at": metadata.created_at.as_ref().map(format_timestamp_human),
        "interacted_at": metadata.interacted_at.as_ref().map(format_timestamp_human),
        "worktree_paths": format!("{:?}", metadata.worktree_paths),
        "archived": metadata.archived,
    })
}

/// Optional parameters for `AgentPanel::create_thread_with_options`. All
/// fields default to the panel's current selection so the agent tool only
/// needs to override what it actually cares about.
#[derive(Default)]
pub struct CreateThreadOptions {
    /// Title to assign to the new thread up front.
    pub title: Option<SharedString>,
    /// Initial content to populate in the thread (optionally auto-submitted).
    pub initial_content: Option<AgentInitialContent>,
    /// Agent to use. Defaults to the panel's selected agent.
    pub agent: Option<Agent>,
    /// Model override, as `provider/model-id`. Only applied when the thread
    /// uses the native Zed agent.
    pub model: Option<String>,
    /// Working directories to attach to the new thread (e.g., the path of a
    /// freshly-created sibling worktree). When `None`, the thread inherits
    /// the project's default path list.
    pub work_dirs: Option<PathList>,
}

pub(crate) struct AgentThread {
    conversation_view: Entity<ConversationView>,
}

struct AgentTerminal {
    pairing: Option<(String, Task<()>)>,
    provider: Option<NativeProvider>,
    target: Option<terminal_entry::TerminalTarget>,
    exit_status: Option<SharedString>,
    view: Entity<TerminalView>,
    title_editor: Option<Entity<Editor>>,
    title_editor_initial_title: Option<String>,
    title_editor_subscription: Option<Subscription>,
    last_known_title: String,
    last_known_terminal_title: String,
    last_observed_program: Option<String>,
    working_directory: Option<PathBuf>,
    created_at: DateTime<Utc>,
    has_notification: bool,
    search_bar: Option<Entity<BufferSearchBar>>,
    notification_tag: Option<NotificationTag>,
    notification_subscriptions: Vec<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl AgentTerminal {
    fn terminal_title_for_view(view: &TerminalView, cx: &App) -> SharedString {
        let terminal = view.terminal().read(cx);
        if terminal.breadcrumb_text.is_empty() {
            let title = terminal.title(true);
            if title == "Terminal" {
                SharedString::from("")
            } else {
                title.into()
            }
        } else {
            terminal.breadcrumb_text.clone().into()
        }
    }

    fn current_terminal_title(&self, cx: &App) -> SharedString {
        let view = self.view.read(cx);
        Self::terminal_title_for_view(view, cx)
    }

    fn terminal_title(&self, cx: &App) -> SharedString {
        let title = self.current_terminal_title(cx);
        if title.is_empty() && !self.last_known_terminal_title.is_empty() {
            SharedString::from(self.last_known_terminal_title.clone())
        } else {
            title
        }
    }

    fn title(&self, cx: &App) -> SharedString {
        let terminal_title = self.terminal_title(cx);
        let custom_title = self.custom_title(cx);
        let title = compose_terminal_thread_title(
            terminal_title.as_ref(),
            custom_title.as_ref().map(|title| title.as_ref()),
        );
        if let Some(status) = &self.exit_status {
            format!("{title} · {status}").into()
        } else {
            title
        }
    }

    fn editable_title(&self, cx: &App) -> SharedString {
        if let Some(custom_title) = self.custom_title(cx) {
            custom_title
        } else {
            let terminal_title = self.terminal_title(cx);
            SharedString::from(terminal_title_without_prefix(terminal_title.as_ref()).to_string())
        }
    }

    fn refresh_title(&mut self, cx: &mut App) -> bool {
        let terminal_title = self.current_terminal_title(cx);
        if !terminal_title.is_empty() {
            self.last_known_terminal_title = terminal_title.to_string();
        }

        let title = self.title(cx);
        let changed = self.last_known_title != title.as_ref();
        if changed {
            self.last_known_title = title.to_string();
        }
        changed
    }

    fn refresh_metadata(&mut self, cx: &mut App) -> bool {
        let title_changed = self.refresh_title(cx);
        let current_working_directory = self.view.read(cx).terminal().read(cx).working_directory();
        let working_directory_changed = current_working_directory
            .as_ref()
            .is_some_and(|current| self.working_directory.as_ref() != Some(current));
        if working_directory_changed {
            self.working_directory = current_working_directory;
        }
        title_changed || working_directory_changed
    }

    fn custom_title(&self, cx: &App) -> Option<SharedString> {
        self.view.read(cx).custom_title().map(SharedString::from)
    }

    fn report_started_terminal_program(
        &mut self,
        terminal_id: TerminalId,
        source: AgentThreadSource,
        cx: &App,
    ) {
        let current_program = self
            .view
            .read(cx)
            .terminal()
            .read(cx)
            .foreground_process_command_name();

        if let Some(program) =
            terminal_program_to_report(&mut self.last_observed_program, current_program)
        {
            telemetry::event!(
                "Agent Terminal Program Started",
                agent = TERMINAL_AGENT_TELEMETRY_ID,
                terminal_id = terminal_id.to_key_string(),
                program = program,
                source = source.as_str(),
                side = crate::agent_sidebar_side(cx),
                thread_location = "current_worktree",
            );
        }
    }
}

enum BaseView {
    Uninitialized,
    AgentThread {
        conversation_view: Entity<ConversationView>,
    },
    Terminal {
        terminal_id: TerminalId,
    },
}

impl From<AgentThread> for BaseView {
    fn from(thread: AgentThread) -> Self {
        BaseView::AgentThread {
            conversation_view: thread.conversation_view,
        }
    }
}

enum VisibleSurface<'a> {
    Uninitialized,
    AgentThread(&'a Entity<ConversationView>),
    Terminal(&'a Entity<TerminalView>),
}

enum WhichFontSize {
    AgentFont,
    None,
}

impl BaseView {
    pub fn which_font_size_used(&self) -> WhichFontSize {
        match self {
            BaseView::AgentThread { .. } => WhichFontSize::AgentFont,
            BaseView::Terminal { .. } | BaseView::Uninitialized => WhichFontSize::None,
        }
    }
}

type ThreadMenuBuilder = dyn Fn(ThreadId, &mut Window, &mut App) -> Option<Entity<ContextMenu>>;

pub struct AgentPanel {
    workspace: WeakEntity<Workspace>,
    /// Workspace id is used as a database key
    workspace_id: Option<WorkspaceId>,
    user_store: Entity<UserStore>,
    project: Entity<Project>,
    fs: Arc<dyn Fs>,
    language_registry: Arc<LanguageRegistry>,
    thread_store: Entity<ThreadStore>,
    connection_store: Entity<AgentConnectionStore>,
    context_server_registry: Entity<ContextServerRegistry>,
    focus_handle: FocusHandle,
    base_view: BaseView,
    last_created_entry_kind: AgentPanelEntryKind,
    terminal_preferences: HashSet<NativeProvider>,
    runtime_dependencies: Option<agent_servers::NativeRuntimeDependencies>,
    local_drafts: HashMap<ThreadId, local_drafts::LocalDraft>,
    local_editors: HashMap<ThreadId, local_drafts::LocalEditor>,
    dependency_check: Task<()>,
    draft_thread: Option<Entity<ConversationView>>,
    retained_threads: HashMap<ThreadId, Entity<ConversationView>>,
    terminals: HashMap<TerminalId, AgentTerminal>,
    pending_terminal_spawn: Option<TerminalId>,
    directory_generation: u64,
    #[cfg(test)]
    test_terminal_spawn_gate: Option<futures::channel::oneshot::Receiver<()>>,
    new_thread_menu_handle: PopoverMenuHandle<ContextMenu>,
    agent_panel_menu_handle: PopoverMenuHandle<ContextMenu>,
    thread_menu_builder: Option<Rc<ThreadMenuBuilder>>,
    _extension_subscription: Option<Subscription>,
    _project_subscription: Subscription,
    zoomed: bool,
    pending_serialization: Option<Task<Result<()>>>,
    persist_selected_agent_task: Task<()>,
    new_user_onboarding: Entity<AgentPanelOnboarding>,
    new_user_onboarding_upsell_dismissed: AtomicBool,
    selected_agent: Agent,
    _thread_view_subscription: Option<Subscription>,
    _active_thread_focus_subscription: Option<Subscription>,
    _base_view_observation: Option<Subscription>,
    _draft_editor_observation: Option<Subscription>,
    _active_draft_reclaim_observation: Option<Subscription>,
    _thread_metadata_store_subscription: Subscription,
    _settings_subscription: Subscription,
    retained_thread_subscriptions: HashMap<ThreadId, Subscription>,
    last_context_source: Option<AgentContextSource>,

    is_active: bool,
    agent_workspace_active: bool,
    showing_history: bool,
}

impl AgentPanel {
    fn serialize(&mut self, cx: &mut App) {
        let Some(workspace_id) = self.workspace_id else {
            return;
        };

        let selected_agent = self.selected_agent.clone();
        let last_created_entry_kind = self.last_created_entry_kind;
        let terminal_preferences = self.terminal_preferences.clone();
        let local_drafts = self.local_drafts.clone();
        let active_local_draft = self
            .active_thread_id(cx)
            .filter(|id| local_drafts.contains_key(id));
        let last_active_terminal_id = self
            .active_terminal_id()
            .filter(|id| {
                self.terminals
                    .get(id)
                    .is_some_and(|terminal| terminal.provider.is_none())
            })
            .map(|terminal_id| terminal_id.to_key_string());

        let last_active_thread = if last_active_terminal_id.is_some() {
            None
        } else {
            let is_draft_active = self.active_thread_is_draft(cx);
            let active_thread_id = self.active_thread_id(cx);
            let active_thread_agent = self
                .active_conversation_view()
                .map(|cv| cv.read(cx).agent_key().clone())
                .unwrap_or_else(|| self.selected_agent.clone());
            self.active_agent_thread(cx)
                .map(|thread| {
                    let thread = thread.read(cx);

                    let title = thread.title();
                    let work_dirs = thread.work_dirs().cloned();
                    SerializedActiveThread {
                        session_id: (!is_draft_active).then(|| thread.session_id().0.to_string()),
                        thread_id: active_thread_id,
                        agent_type: active_thread_agent.clone(),
                        title: title.map(|t| t.to_string()),
                        work_dirs: work_dirs.map(|dirs| dirs.serialize()),
                    }
                })
                .or_else(|| {
                    // The active view may be in `Loading` or `LoadError` — for
                    // example, while a restored thread is waiting for a custom
                    // agent to finish registering. Without this fallback, a
                    // stray `serialize()` triggered during that window would
                    // write `session_id=None` and wipe the restored session
                    if is_draft_active {
                        return None;
                    }
                    let conversation_view = self.active_conversation_view()?;
                    let session_id = conversation_view.read(cx).root_session_id.clone()?;
                    let metadata = ThreadMetadataStore::try_global(cx).and_then(|store| {
                        store
                            .read(cx)
                            .entry(conversation_view.read(cx).thread_id)
                            .filter(|entry| {
                                entry.agent_id == active_thread_agent.id()
                                    && entry.session_id.as_ref() == Some(&session_id)
                            })
                            .cloned()
                    });
                    Some(SerializedActiveThread {
                        session_id: Some(session_id.0.to_string()),
                        thread_id: active_thread_id,
                        agent_type: active_thread_agent.clone(),
                        title: metadata
                            .as_ref()
                            .and_then(|m| m.title.as_ref())
                            .map(|t| t.to_string()),
                        work_dirs: metadata.map(|m| m.folder_paths().serialize()),
                    })
                })
        };

        let new_draft_thread_id = self
            .draft_thread
            .as_ref()
            .map(|draft| draft.read(cx).thread_id);

        let kvp = KeyValueStore::global(cx);
        self.pending_serialization = Some(cx.background_spawn(async move {
            save_serialized_panel(
                workspace_id,
                SerializedAgentPanel {
                    selected_agent: Some(selected_agent),
                    last_created_entry_kind,
                    terminal_preferences,
                    local_drafts,
                    active_local_draft,
                    last_active_thread,
                    last_active_terminal_id,
                    new_draft_thread_id,
                },
                kvp,
            )
            .await?;
            anyhow::Ok(())
        }));
    }

    pub fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> Task<Result<Entity<Self>>> {
        let kvp = cx.update(|_window, cx| KeyValueStore::global(cx)).ok();
        cx.spawn(async move |cx| {
            let workspace_id = workspace
                .read_with(cx, |workspace, _| workspace.database_id())
                .ok()
                .flatten();

            let (serialized_panel, global_last_used_agent, global_last_created_entry_kind) = cx
                .background_spawn(async move {
                    match kvp {
                        Some(kvp) => {
                            let panel = workspace_id
                                .and_then(|id| read_serialized_panel(id, &kvp))
                                .or_else(|| read_legacy_serialized_panel(&kvp));
                            let global_agent = read_global_last_used_agent(&kvp);
                            let global_entry_kind = read_global_last_created_entry_kind(&kvp);
                            (panel, global_agent, global_entry_kind)
                        }
                        None => (None, None, None),
                    }
                })
                .await;

            let has_open_project = workspace
                .read_with(cx, |workspace, cx| !workspace.root_paths(cx).is_empty())
                .unwrap_or(false);
            let terminal_id_to_restore = if has_open_project {
                serialized_panel
                    .as_ref()
                    .and_then(|panel| panel.last_active_terminal_id.as_deref())
                    .and_then(|terminal_id| {
                        match TerminalId::from_key_string(terminal_id) {
                            Ok(terminal_id) => Some(terminal_id),
                            Err(error) => {
                                log::warn!("failed to parse last active terminal id: {error}");
                                None
                            }
                        }
                    })
            } else {
                None
            };
            let terminal_to_restore = if let Some(terminal_id) = terminal_id_to_restore {
                match cx.update(|_window, cx| {
                    TerminalThreadMetadataStore::try_global(cx).map(|store| {
                        let reload_task = store.read(cx).reload_task();
                        (store, reload_task)
                    })
                }) {
                    Ok(Some((store, reload_task))) => {
                        reload_task.await;
                        match store
                            .read_with(cx, |store, _cx| store.entry(terminal_id).cloned())
                        {
                            Some(metadata) => Some(metadata),
                            None => {
                                log::info!(
                                    "last active terminal is missing, skipping restoration"
                                );
                                None
                            }
                        }
                    }
                    Ok(None) => {
                        log::warn!("failed to restore active terminal: metadata store missing");
                        None
                    }
                    Err(err) => {
                        log::warn!("failed to access terminal metadata store: {err}");
                        None
                    }
                }
            } else {
                None
            };

            let thread_to_restore = if has_open_project && terminal_to_restore.is_none() {
                if let Some(info) = serialized_panel
                    .as_ref()
                    .and_then(|panel| panel.last_active_thread.as_ref())
                {
                    match cx.update(|_window, cx| {
                        ThreadMetadataStore::try_global(cx).map(|store| {
                            let reload_task = store.read(cx).reload_task();
                            (store, reload_task)
                        })
                    }) {
                        Ok(Some((store, reload_task))) => {
                            reload_task.await;
                            let thread_id = store.read_with(cx, |store, _cx| {
                                let primary = info.thread_id.and_then(|tid| store.entry(tid));
                                let fallback = info.session_id.as_ref().and_then(|sid| {
                                    store.entry_by_session(&acp_v2::SessionId::new(sid.clone()))
                                });
                                primary.or(fallback).filter(|entry| {
                                    !entry.archived
                                        && entry.agent_id == info.agent_type.id()
                                        && entry.session_id.as_ref().map(|id| id.0.as_ref()) == info.session_id.as_deref()
                                }).map(|entry| entry.thread_id)
                            });
                            match thread_id {
                                Some(thread_id) => Some((info, thread_id)),
                                None => {
                                    log::info!(
                                        "last active thread is archived or missing, skipping restoration"
                                    );
                                    None
                                }
                            }
                        }
                        Ok(None) => {
                            log::warn!("failed to restore active thread: metadata store missing");
                            None
                        }
                        Err(err) => {
                            log::warn!("failed to access thread metadata store: {err}");
                            None
                        }
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let panel = workspace.update_in(cx, |workspace, window, cx| {
                cx.new(|cx| Self::new(workspace, window, cx))
            })?;

            // Restoring a draft builds its editor, which may read the workspace.
            panel.update_in(cx, |panel, window, cx| {
                if let Some(serialized) = &serialized_panel {
                    panel.last_created_entry_kind = serialized.last_created_entry_kind;
                    panel.terminal_preferences = serialized.terminal_preferences.clone();
                } else if let Some(kind) = global_last_created_entry_kind {
                    panel.last_created_entry_kind = kind;
                }

                // A missing connection is a reason to ask for a choice, not
                // permission to send an existing draft to another identity.
                panel.selected_agent = thread_to_restore
                    .as_ref()
                    .map(|(info, _)| info.agent_type.clone())
                    .filter(|agent| !agent.is_native())
                    .or_else(|| {
                        serialized_panel.as_ref().and_then(|panel| panel.selected_agent.clone())
                    })
                    .or(global_last_used_agent)
                    .unwrap_or_default();

                if let Some(metadata) = terminal_to_restore {
                    panel.restore_terminal_for_panel_load(
                        metadata,
                        false,
                        AgentThreadSource::AgentPanel,
                        None,
                        window,
                        cx,
                    );
                } else if let Some((info, thread_id)) = thread_to_restore
                    && !info.agent_type.is_native()
                    && (!matches!(info.agent_type, Agent::NativeRuntime(_))
                        || info.session_id.is_none())
                {
                    let agent = info.agent_type.clone();
                    panel.load_agent_thread(
                        agent,
                        thread_id,
                        info.work_dirs.as_ref().map(PathList::deserialize),
                        info.title.clone().map(Into::into),
                        false,
                        if info.session_id.is_none() && matches!(info.agent_type, Agent::NativeRuntime(_) | Agent::Custom { .. }) {
                            AgentThreadSource::Handoff
                        } else {
                            AgentThreadSource::AgentPanel
                        },
                        window,
                        cx,
                    );
                }
                if let Some(serialized) = &serialized_panel {
                    panel.restore_local_drafts(serialized, window, cx);
                    if let Some(id) = serialized.new_draft_thread_id && panel.draft_thread.is_none() {
                        panel.restore_new_draft(id, window, cx);
                    }
                }
                cx.notify();
            })?;

            Ok(panel)
        })
    }

    pub(crate) fn new(workspace: &Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let fs = workspace.app_state().fs.clone();
        let user_store = workspace.app_state().user_store.clone();
        let project = workspace.project();
        let language_registry = project.read(cx).languages().clone();
        let client = workspace.client().clone();
        let workspace_id = workspace.database_id();
        if let Some(multi) = workspace.multi_workspace().and_then(WeakEntity::upgrade) {
            cx.observe_in(&multi, window, Self::sync_thread_history)
                .detach();
            cx.defer_in(window, move |panel, window, cx| {
                panel.sync_thread_history(multi, window, cx);
            });
        }
        let workspace = workspace.weak_handle();

        let context_server_registry =
            cx.new(|cx| ContextServerRegistry::new(project.read(cx).context_server_store(), cx));

        let thread_store = ThreadStore::global(cx);

        let base_view = BaseView::Uninitialized;

        let weak_panel = cx.entity().downgrade();
        let onboarding = cx.new(|cx| {
            AgentPanelOnboarding::new(
                user_store.clone(),
                client,
                move |_window, cx| {
                    weak_panel
                        .update(cx, |panel, cx| {
                            panel.dismiss_ai_onboarding(cx);
                        })
                        .ok();
                },
                cx,
            )
        });

        // Subscribe to extension events to sync agent servers when extensions change
        let extension_subscription = ExtensionStore::try_global(cx).map(|store| {
            cx.subscribe(&store, |this, _source, event, cx| match event {
                extension_host::Event::ExtensionUninstalled(id) => {
                    this.migrate_agent_server_from_extensions(id.clone(), cx);
                }
                _ => {}
            })
        });

        let connection_store = cx.new(|cx| AgentConnectionStore::new(project.clone(), cx));
        // Reinstallation can reuse an id and a label. Keep a revision for
        // open menus without retaining a copy of the command or its environment.
        let agent_servers = project.read(cx).agent_server_store().clone();
        cx.subscribe(
            &agent_servers,
            |panel, _, _: &project::AgentServersUpdated, _| {
                panel.directory_generation += 1;
            },
        )
        .detach();
        let _project_subscription = cx.subscribe_in(
            &project,
            window,
            |this, _project, event, window, cx| match event {
                project::Event::WorktreeAdded(_)
                | project::Event::WorktreeRemoved(_)
                | project::Event::WorktreeOrderChanged
                | project::Event::WorktreePathsChanged { .. } => {
                    this.directory_generation += 1;
                    this.check_dependencies(cx);
                    this.update_thread_work_dirs(cx);
                    this.persist_all_terminal_metadata(cx);
                    if this.agent_workspace_active
                        && matches!(event, project::Event::WorktreeAdded(_))
                    {
                        this.ensure_agent_workspace_draft(window, cx);
                    }
                    cx.notify();
                }
                _ => {}
            },
        );

        let _thread_metadata_store_subscription = cx.subscribe(
            &ThreadMetadataStore::global(cx),
            |this, _store, event, cx| {
                let ThreadMetadataStoreEvent::ThreadArchived(thread_id) = event;
                if this.remove_retained_thread(thread_id).is_some() {
                    cx.notify();
                }
            },
        );

        let _settings_subscription = cx.observe_global::<SettingsStore>(|this, cx| {
            this.cleanup_retained_threads(cx);
        });

        cx.on_release(|this, cx| {
            this.dismiss_all_terminal_notifications(cx);
        })
        .detach();

        let mut panel = Self {
            workspace_id,
            base_view,
            last_created_entry_kind: AgentPanelEntryKind::Thread,
            terminal_preferences: HashSet::default(),
            runtime_dependencies: None,
            local_drafts: HashMap::default(),
            local_editors: HashMap::default(),
            dependency_check: Task::ready(()),
            workspace,
            user_store,
            project: project.clone(),
            fs: fs.clone(),
            language_registry,
            connection_store,
            focus_handle: cx.focus_handle(),
            context_server_registry,
            draft_thread: None,
            persist_selected_agent_task: Task::ready(()),
            retained_threads: HashMap::default(),
            terminals: HashMap::default(),
            pending_terminal_spawn: None,
            directory_generation: 0,
            #[cfg(test)]
            test_terminal_spawn_gate: None,
            new_thread_menu_handle: PopoverMenuHandle::default(),
            agent_panel_menu_handle: PopoverMenuHandle::default(),
            thread_menu_builder: None,

            _extension_subscription: extension_subscription,
            _project_subscription,
            zoomed: false,
            pending_serialization: None,
            new_user_onboarding: onboarding,
            thread_store,
            selected_agent: Agent::default(),
            _thread_view_subscription: None,
            _active_thread_focus_subscription: None,
            new_user_onboarding_upsell_dismissed: AtomicBool::new(OnboardingUpsell::dismissed(cx)),
            _base_view_observation: None,
            _draft_editor_observation: None,
            _active_draft_reclaim_observation: None,
            _thread_metadata_store_subscription,
            _settings_subscription,
            retained_thread_subscriptions: HashMap::default(),
            last_context_source: None,
            is_active: false,
            agent_workspace_active: false,
            showing_history: false,
        };

        panel.check_dependencies(cx);
        panel
    }

    pub fn toggle_focus(
        workspace: &mut Workspace,
        _: &ToggleFocus,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if workspace
            .panel::<Self>(cx)
            .is_some_and(|panel| panel.read(cx).enabled(cx))
        {
            workspace.toggle_panel_focus::<Self>(window, cx);
        }
    }

    pub fn focus(
        workspace: &mut Workspace,
        _: &FocusAgent,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if workspace
            .panel::<Self>(cx)
            .is_some_and(|panel| panel.read(cx).enabled(cx))
        {
            workspace.focus_panel::<Self>(window, cx);
        }
    }

    pub fn toggle(
        workspace: &mut Workspace,
        _: &Toggle,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if workspace
            .panel::<Self>(cx)
            .is_some_and(|panel| panel.read(cx).enabled(cx))
        {
            if !workspace.toggle_panel_focus::<Self>(window, cx) {
                workspace.close_panel::<Self>(window, cx);
            }
        }
    }

    pub fn thread_store(&self) -> &Entity<ThreadStore> {
        &self.thread_store
    }

    pub fn connection_store(&self) -> &Entity<AgentConnectionStore> {
        &self.connection_store
    }

    pub fn selected_agent(&self, _cx: &App) -> Agent {
        self.selected_agent.clone()
    }

    fn should_restore_agent(&self, agent: &Agent, cx: &App) -> bool {
        if agent.id() == *agent::ZED_AGENT_ID || self.project.read(cx).is_via_collab() {
            return false;
        }
        if matches!(agent, Agent::NativeRuntime(_)) {
            return native_runtime_available(self.project.read(cx), cx);
        }
        let Agent::Custom { id } = agent else {
            return true;
        };
        if NativeProvider::from_id(id).is_some() {
            return false;
        }

        // Local settings do not list remote agents, and the remote list may not have loaded yet.
        self.project.read(cx).is_via_remote_server()
            || AllAgentServersSettings::get_global(cx).contains_key(id.0.as_ref())
    }

    pub fn open_thread(
        &mut self,
        session_id: acp_v2::SessionId,
        work_dirs: Option<PathList>,
        title: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = ThreadMetadataStore::try_global(cx).and_then(|store| {
            store
                .read(cx)
                .entries()
                .find(|entry| {
                    entry.agent_id == *agent::ZED_AGENT_ID
                        && entry.session_id.as_ref() == Some(&session_id)
                })
                .map(|entry| entry.thread_id)
        });
        if let Some(thread_id) = existing {
            self.load_agent_thread(
                Agent::NativeAgent,
                thread_id,
                work_dirs,
                title,
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        } else {
            Self::show_deferred_toast(
                &self.workspace,
                ui::t("No matching local history was found for this project."),
                cx,
            );
        }
    }

    pub(crate) fn external_thread_by_session(
        &mut self,
        agent: Agent,
        session_id: acp_v2::SessionId,
        work_dirs: Option<PathList>,
        title: Option<SharedString>,
        focus: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if agent.id() == *agent::ZED_AGENT_ID {
            return self.open_thread(session_id, work_dirs, title, window, cx);
        }
        let thread = self.create_agent_thread_with_server_for_external_session(
            agent, None, session_id, work_dirs, title, None, source, window, cx,
        );
        self.set_base_view(thread.into(), focus, window, cx);
    }

    pub(crate) fn context_server_registry(&self) -> &Entity<ContextServerRegistry> {
        &self.context_server_registry
    }

    pub fn is_visible(workspace: &Entity<Workspace>, cx: &App) -> bool {
        let workspace_read = workspace.read(cx);
        if workspace_read.is_agent_mode() {
            return workspace_read.agent_conversation_visible()
                && workspace_read.panel::<Self>(cx).is_some();
        }

        workspace_read
            .panel::<AgentPanel>(cx)
            .map(|panel| {
                let panel_id = Entity::entity_id(&panel);

                workspace_read.all_docks().iter().any(|dock| {
                    dock.read(cx)
                        .visible_panel()
                        .is_some_and(|visible_panel| visible_panel.panel_id() == panel_id)
                })
            })
            .unwrap_or(false)
    }

    /// Clear the active view, retaining any running thread in the background.
    pub fn clear_base_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let old_view = std::mem::replace(&mut self.base_view, BaseView::Uninitialized);
        self.retain_running_thread(old_view, cx);
        self.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
        self.serialize(cx);
        cx.emit(AgentPanelEvent::ActiveViewChanged);
        cx.notify();
    }

    pub fn new_thread(&mut self, _action: &NewThread, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_open_project(cx) {
            return;
        }

        self.new_thread_with_workspace(None, window, cx);
    }

    fn new_thread_with_workspace(
        &mut self,
        _workspace: Option<&Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.activate_new_thread(true, AgentThreadSource::AgentPanel, window, cx);
    }

    pub fn activate_new_thread(
        &mut self,
        focus: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_open_project(cx) {
            return;
        }

        if let Agent::NativeRuntime(provider) = self.selected_agent
            && self.terminal_preferences.contains(&provider)
        {
            self.new_agent_terminal(provider, source, window, cx);
            return;
        }
        self.activate_new_chat(focus, source, window, cx);
    }

    fn activate_new_chat(
        &mut self,
        focus: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_terminal_spawn = None;
        self.set_last_created_entry_kind_from_user_action(AgentPanelEntryKind::Thread, cx);

        if let Some(draft) = self.draft_thread.clone() {
            self.reset_empty_thread_only_draft(&draft, cx);
        }

        // If the user is viewing a *parked* draft and the ephemeral
        // new-draft slot is occupied, pressing `+` should just focus the
        // ephemeral draft — not park it and create yet another empty one.
        // This matches the mental model of `+` as "go to my new-thread
        // slot". The parked draft will be put back into `retained_threads`
        // by `set_base_view`'s `retain_running_thread` call.
        if let Some(draft) = self.draft_thread.clone()
            && self.active_thread_is_draft(cx)
            && !self.active_view_is_new_draft(cx)
            && *draft.read(cx).agent_key() == self.selected_agent
        {
            self.set_base_view(
                BaseView::AgentThread {
                    conversation_view: draft,
                },
                focus,
                window,
                cx,
            );
            return;
        }

        if let Some(draft) = self.draft_thread.clone() {
            if self.draft_has_content(&draft, cx) {
                let draft_id = draft.read(cx).thread_id;
                self.draft_thread = None;
                self._draft_editor_observation = None;
                self.insert_retained_thread(draft_id, draft, cx);
            } else if *draft.read(cx).agent_key() != self.selected_agent {
                let old_draft_id = draft.read(cx).thread_id;
                self.discard_empty_draft(old_draft_id, cx);
                self.draft_thread = None;
                self._draft_editor_observation = None;
            }
        }
        self.activate_draft(focus, source, window, cx);
    }

    /// An empty draft holds nothing worth keeping thread-only, and a new thread
    /// should start on the defaults.
    fn reset_empty_thread_only_draft(
        &self,
        draft: &Entity<ConversationView>,
        cx: &mut Context<Self>,
    ) {
        if !self.draft_has_content(draft, cx)
            && let Some(thread) = draft.read(cx).as_native_thread(cx)
        {
            thread.update(cx, |thread, cx| {
                thread.revoke_full_access(cx);
                thread.reset_to_defaults(cx);
            });
        }
    }

    fn discard_empty_draft(&mut self, id: ThreadId, cx: &mut Context<Self>) {
        self.local_editors.remove(&id);
        self.local_drafts.remove(&id);
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            if store
                .entry(id)
                .is_some_and(|row| row.is_draft() && row.agent_id != *agent::ZED_AGENT_ID)
            {
                store.delete(id, cx);
            }
        });
    }

    fn draft_has_content(&self, draft: &Entity<ConversationView>, cx: &App) -> bool {
        let cv = draft.read(cx);
        if cv.has_pending_selections() || cv.has_saved_input() || cv.has_local_draft(cx) {
            return true;
        }
        if let Some(thread_view) = cv.active_thread() {
            let text = thread_view.read(cx).message_editor.read(cx).text(cx);
            if !text.trim().is_empty() {
                return true;
            }
        }
        if let Some(acp_thread) = cv.root_thread(cx) {
            let thread = acp_thread.read(cx);
            if !thread.is_draft_thread() {
                return true;
            }
            if thread
                .draft_prompt()
                .is_some_and(|blocks| !blocks.is_empty())
            {
                return true;
            }
        }
        false
    }

    /// Reattaches the panel's new-draft slot to the persisted `thread_id`,
    /// seeding the editor with any prompt text from the draft-prompt kvp
    /// store.
    ///
    /// If the active view already holds this thread — because the user's
    /// last-active thread was the new-draft itself — we reuse that
    /// ConversationView instead of building a second one.
    fn restore_new_draft(
        &mut self,
        thread_id: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_open_project(cx) {
            return;
        }

        let active_matching = match &self.base_view {
            BaseView::AgentThread { conversation_view }
                if conversation_view.read(cx).thread_id == thread_id =>
            {
                Some(conversation_view.clone())
            }
            _ => None,
        };
        if let Some(conversation_view) = active_matching {
            self.observe_draft_editor(&conversation_view, cx);
            self.draft_thread = Some(conversation_view);
            return;
        }

        let Some(metadata) = ThreadMetadataStore::try_global(cx)
            .and_then(|store| store.read(cx).entry(thread_id).cloned())
            .filter(|m| m.is_draft())
        else {
            return;
        };

        if !self.metadata_matches_project(&metadata, cx) {
            return;
        }
        let agent = Agent::from(metadata.agent_id.clone());
        let source = if matches!(agent, Agent::NativeRuntime(_) | Agent::Custom { .. })
            || !self.should_restore_agent(&agent, cx)
        {
            AgentThreadSource::Handoff
        } else {
            AgentThreadSource::AgentPanel
        };
        let initial_content = crate::draft_prompt_store::read(thread_id, cx).map(|blocks| {
            AgentInitialContent::ContentBlock {
                blocks,
                auto_submit: false,
            }
        });
        let thread = self.create_agent_thread_with_server(
            agent,
            None,
            Some(thread_id),
            Some(metadata.folder_paths().clone()),
            metadata.title.clone(),
            initial_content,
            None,
            source,
            window,
            cx,
        );
        self.observe_draft_editor(&thread.conversation_view, cx);
        self.draft_thread = Some(thread.conversation_view);
    }

    pub fn new_external_agent_thread(
        &mut self,
        action: &NewExternalAgentThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_open_project(cx) {
            return;
        }

        if NativeProvider::from_id(&action.agent).is_some() {
            return;
        }
        if action.agent == *agent::ZED_AGENT_ID {
            self.toggle_new_thread_menu(&ToggleNewThreadMenu, window, cx);
            return;
        }
        self.choose_chat(
            action.agent.clone().into(),
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
    }

    fn set_selected_agent_and_persist(&mut self, agent: Agent, cx: &mut Context<Self>) {
        if agent.id() == *agent::ZED_AGENT_ID {
            return;
        }
        if self.selected_agent != agent {
            self.selected_agent = agent.clone();
            self.serialize(cx);
        }

        self.persist_selected_agent_task = cx.background_spawn({
            let kvp = KeyValueStore::global(cx);
            async move {
                write_global_last_used_agent(kvp, agent).await;
            }
        });
    }

    /// Sets the panel's selected agent without opening the panel or focusing
    /// it, so the agent is launched the next time the panel is opened (or
    /// right away, if the panel is already showing the empty new-thread
    /// draft).
    pub fn select_agent(&mut self, agent: Agent, window: &mut Window, cx: &mut Context<Self>) {
        if agent.id() == *agent::ZED_AGENT_ID {
            self.toggle_new_thread_menu(&ToggleNewThreadMenu, window, cx);
            return;
        }

        let showing_new_draft = matches!(
            (&self.base_view, &self.draft_thread),
            (BaseView::AgentThread { conversation_view }, Some(draft))
                if conversation_view.entity_id() == draft.entity_id()
        );

        if showing_new_draft && self.selected_agent != agent {
            self.set_selected_agent_and_persist(agent, cx);
            self.activate_new_chat(false, AgentThreadSource::AgentPanel, window, cx);
            cx.notify();
        }
    }

    pub fn new_terminal(
        &mut self,
        workspace: Option<&Workspace>,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.supports_terminal(cx) {
            return;
        }
        self.set_last_created_entry_kind_from_user_action(AgentPanelEntryKind::Terminal, cx);
        let working_directory = self.terminal_working_directory(workspace, cx);
        self.spawn_terminal(
            TerminalId::new(),
            working_directory,
            None,
            None,
            None,
            true,
            true,
            true,
            source,
            window,
            cx,
        );
    }

    fn terminal_working_directory(
        &self,
        workspace: Option<&Workspace>,
        cx: &App,
    ) -> Option<PathBuf> {
        workspace
            .map(|workspace| terminal_view::default_working_directory(workspace, cx))
            .unwrap_or_else(|| self.default_terminal_working_directory(cx))
    }

    pub fn supports_terminal(&self, cx: &App) -> bool {
        self.has_open_project(cx) && self.project.read(cx).supports_terminal(cx)
    }

    pub fn should_create_terminal_for_new_entry(&self, cx: &App) -> bool {
        self.last_created_entry_kind == AgentPanelEntryKind::Terminal
            && self.project.read(cx).supports_terminal(cx)
    }

    fn set_last_created_entry_kind_from_user_action(
        &mut self,
        entry_kind: AgentPanelEntryKind,
        cx: &mut Context<Self>,
    ) {
        if self.last_created_entry_kind != entry_kind {
            self.last_created_entry_kind = entry_kind;
            self.serialize(cx);
        }

        cx.background_spawn({
            let kvp = KeyValueStore::global(cx);
            async move {
                write_global_last_created_entry_kind(kvp, entry_kind).await;
            }
        })
        .detach();
    }

    fn spawn_terminal(
        &mut self,
        terminal_id: TerminalId,
        working_directory: Option<PathBuf>,
        custom_title: Option<SharedString>,
        initial_title: Option<SharedString>,
        created_at: Option<DateTime<Utc>>,
        select: bool,
        focus: bool,
        run_init_command: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The spawn is async, so the panel keeps its current base view until
        // the terminal lands. Marking the spawn as pending stops
        // `ensure_thread_initialized` from treating a still-uninitialized panel
        // as empty and spawning a second, "initial" terminal on activation.
        self.pending_terminal_spawn = Some(terminal_id);
        let terminal_working_directory = working_directory.clone();
        let init_command = Self::terminal_init_command(run_init_command, cx);
        let terminal_task = self.create_terminal_shell(working_directory, cx);
        let workspace = self.workspace.clone();
        let workspace_id = self.workspace_id;
        let project = self.project.downgrade();

        cx.spawn_in(window, async move |this, cx| {
            let terminal = match terminal_task.await {
                Ok(terminal) => terminal,
                Err(error) => {
                    log::error!("failed to spawn agent panel terminal: {error:#}");
                    workspace
                        .update(cx, |workspace, cx| workspace.show_error(error, cx))
                        .log_err();
                    this.update(cx, |this, cx| {
                        if this.pending_terminal_spawn == Some(terminal_id) {
                            this.pending_terminal_spawn = None;
                            cx.notify();
                        }
                    })
                    .log_err();
                    return anyhow::Ok(());
                }
            };
            this.update_in(cx, |this, window, cx| {
                let terminal_for_init_command = terminal.clone();
                let terminal_view = cx.new(|cx| {
                    let mut view =
                        TerminalView::new(terminal, workspace, workspace_id, project, window, cx);
                    view.set_show_workspace_actions(false, cx);
                    view
                });
                this.insert_terminal(
                    terminal_id,
                    None,
                    terminal_view,
                    terminal_working_directory,
                    custom_title,
                    initial_title,
                    created_at,
                    select,
                    focus,
                    source,
                    window,
                    cx,
                );
                Self::write_terminal_init_command(&terminal_for_init_command, init_command, cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn create_terminal_shell(
        &mut self,
        working_directory: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<terminal::Terminal>>> {
        // A real shell ties the spawn's timing to the host, so a test that needs
        // to observe the panel mid-spawn installs a gate and gets a display-only
        // terminal when it releases it.
        #[cfg(test)]
        if let Some(gate) = self.test_terminal_spawn_gate.take() {
            return cx.spawn(async move |this, cx| {
                gate.await.ok();
                this.update(cx, |this, cx| this.build_display_only_terminal(cx))
            });
        }

        self.project.update(cx, |project, cx| {
            project.create_terminal_shell(working_directory, cx)
        })
    }

    fn terminal_init_command(run_init_command: bool, cx: &App) -> Option<String> {
        run_init_command
            .then(|| AgentSettings::get_global(cx).terminal_init_command.clone())
            .flatten()
            .filter(|command| !command.trim().is_empty())
    }

    fn write_terminal_init_command(
        terminal: &Entity<terminal::Terminal>,
        init_command: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(command) = init_command else {
            return;
        };

        if !terminal.read(cx).is_pty() {
            terminal.update(cx, |terminal, _| {
                terminal.write_init_command(Self::terminal_init_command_input(command))
            });
            return;
        }

        let startup = terminal.update(cx, |terminal, _| {
            terminal.start_init_command_startup_handshake()
        });

        let terminal = terminal.downgrade();
        cx.spawn(async move |_this, cx| {
            // Fall back to the timeout so the init command is still delivered if
            // the shell never echoes the marker.
            let timeout = cx
                .background_executor()
                .timer(TERMINAL_INIT_COMMAND_STARTUP_TIMEOUT);
            futures::select_biased! {
                _ = startup.fuse() => {}
                _ = timeout.fuse() => {}
            }

            let input = Self::terminal_init_command_input(command);
            if let Err(error) = terminal.update(cx, move |terminal, cx| {
                if !terminal.write_init_command_after_startup(input, cx) {
                    log::debug!(
                        "skipping terminal init command because the terminal is no longer eligible"
                    );
                }
            }) {
                log::debug!("skipping terminal init command because the terminal closed: {error}");
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn terminal_init_command_input(command: String) -> Vec<u8> {
        let mut input = command.into_bytes();
        // CR, not "\r\n": "\r\n" puts PowerShell into continuation
        // mode (same convention as the activation-script writes in
        // `TerminalBuilder::new`).
        input.push(b'\x0d');
        input
    }

    fn insert_terminal(
        &mut self,
        terminal_id: TerminalId,
        provider: Option<NativeProvider>,
        terminal_view: Entity<TerminalView>,
        working_directory: Option<PathBuf>,
        custom_title: Option<SharedString>,
        initial_title: Option<SharedString>,
        created_at: Option<DateTime<Utc>>,
        select: bool,
        focus: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(custom_title) = custom_title {
            terminal_view.update(cx, |terminal_view, cx| {
                terminal_view.set_custom_title(Some(custom_title.to_string()), cx);
            });
        }
        let terminal_entity = terminal_view.read(cx).terminal().clone();
        let view_subscription = cx.subscribe(
            &terminal_view,
            move |this, _terminal_view, event: &ItemEvent, cx| match event {
                ItemEvent::UpdateTab | ItemEvent::UpdateBreadcrumbs => {
                    this.refresh_terminal_metadata(terminal_id, cx);
                }
                ItemEvent::CloseItem | ItemEvent::Edit => {}
            },
        );
        // Listen on the underlying `Terminal` entity for shell-driven metadata
        // changes and bell.
        let terminal_subscription = cx.subscribe_in(
            &terminal_entity,
            window,
            move |this, _terminal, event: &TerminalEvent, window, cx| match event {
                TerminalEvent::TitleChanged
                | TerminalEvent::Wakeup
                | TerminalEvent::BreadcrumbsChanged => {
                    this.refresh_terminal_metadata(terminal_id, cx);
                    this.report_terminal_program(terminal_id, source, cx);
                }
                TerminalEvent::Bell => this.mark_terminal_notification(terminal_id, window, cx),
                TerminalEvent::CloseTerminal => {
                    this.request_close_terminal_from_terminal_event(terminal_id, cx);
                }
                TerminalEvent::BlinkChanged(_)
                | TerminalEvent::OutputReplaced
                | TerminalEvent::SelectionsChanged
                | TerminalEvent::NewNavigationTarget(_)
                | TerminalEvent::Open(_) => {}
            },
        );

        let last_known_terminal_title = initial_title
            .map(|title| title.to_string())
            .unwrap_or_default();
        let target =
            provider.and_then(|_| terminal_entry::TerminalTarget::snapshot(&self.project, cx));
        let mut terminal = AgentTerminal {
            pairing: None,
            provider,
            target,
            exit_status: None,
            view: terminal_view,
            title_editor: None,
            title_editor_initial_title: None,
            title_editor_subscription: None,
            last_known_title: last_known_terminal_title.clone(),
            last_known_terminal_title,
            last_observed_program: None,
            working_directory,
            created_at: created_at.unwrap_or_else(Utc::now),
            has_notification: false,
            search_bar: None,
            notification_tag: None,
            notification_subscriptions: Vec::new(),
            _subscriptions: vec![view_subscription, terminal_subscription],
        };
        if self.pending_terminal_spawn == Some(terminal_id) {
            self.pending_terminal_spawn = None;
        }
        terminal.refresh_metadata(cx);
        terminal.report_started_terminal_program(terminal_id, source, cx);
        self.terminals.insert(terminal_id, terminal);
        self.persist_terminal_metadata(terminal_id, cx);
        self.emit_terminal_thread_started(terminal_id, source, cx);
        if select {
            self.set_base_view(BaseView::Terminal { terminal_id }, focus, window, cx);
        }
        cx.emit(AgentPanelEvent::EntryChanged);
        cx.notify();
    }

    pub fn activate_terminal(
        &mut self,
        terminal_id: TerminalId,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };
        let had_notification = terminal.has_notification;
        terminal.has_notification = false;
        if had_notification {
            self.dismiss_terminal_notifications(terminal_id, cx);
        }
        self.set_base_view(BaseView::Terminal { terminal_id }, focus, window, cx);
        if had_notification {
            cx.emit(AgentPanelEvent::EntryChanged);
            cx.notify();
        }
    }

    pub fn close_terminal(
        &mut self,
        terminal_id: TerminalId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_terminal_internal(terminal_id, true, window, cx);
    }

    pub fn close_terminal_without_activating_draft(
        &mut self,
        terminal_id: TerminalId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_terminal_internal(terminal_id, false, window, cx);
    }

    fn close_terminal_internal(
        &mut self,
        terminal_id: TerminalId,
        activate_draft_after_close: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_active = self.active_terminal_id() == Some(terminal_id);

        if self.pending_terminal_spawn == Some(terminal_id) {
            self.pending_terminal_spawn = None;
        }
        self.dismiss_terminal_notifications(terminal_id, cx);
        let Some(terminal) = self.terminals.remove(&terminal_id) else {
            return;
        };
        if terminal.provider.is_none()
            && let Some(store) = TerminalThreadMetadataStore::try_global(cx)
        {
            store.update(cx, |store, cx| {
                store.delete(terminal_id, cx);
            });
        }
        if was_active {
            self.base_view = BaseView::Uninitialized;
            self.refresh_base_view_subscriptions(window, cx);
            if activate_draft_after_close {
                self.activate_default_draft(window, cx);
            }
        }

        cx.emit(AgentPanelEvent::EntryChanged);
        cx.notify();
    }

    fn request_close_terminal_from_terminal_event(
        &mut self,
        terminal_id: TerminalId,
        cx: &mut Context<Self>,
    ) {
        if let Some(metadata) = self.terminal_metadata(terminal_id, cx) {
            cx.emit(AgentPanelEvent::TerminalCloseRequested { metadata });
        }
    }

    fn emit_terminal_thread_started(
        &self,
        terminal_id: TerminalId,
        source: AgentThreadSource,
        cx: &App,
    ) {
        telemetry::event!(
            "Agent Thread Started",
            agent = TERMINAL_AGENT_TELEMETRY_ID,
            terminal_id = terminal_id.to_key_string(),
            source = source.as_str(),
            side = crate::agent_sidebar_side(cx),
            thread_location = "current_worktree",
        );
    }

    fn refresh_terminal_metadata(&mut self, terminal_id: TerminalId, cx: &mut Context<Self>) {
        if let Some(terminal) = self.terminals.get_mut(&terminal_id)
            && terminal.refresh_metadata(cx)
        {
            self.persist_terminal_metadata(terminal_id, cx);
            cx.emit(AgentPanelEvent::EntryChanged);
            cx.notify();
        }
    }

    fn report_terminal_program(
        &mut self,
        terminal_id: TerminalId,
        source: AgentThreadSource,
        cx: &mut Context<Self>,
    ) {
        if let Some(terminal) = self.terminals.get_mut(&terminal_id) {
            terminal.report_started_terminal_program(terminal_id, source, cx);
        }
    }

    fn persist_all_terminal_metadata(&self, cx: &mut Context<Self>) {
        let terminal_ids = self.terminals.keys().copied().collect::<Vec<_>>();
        for terminal_id in terminal_ids {
            self.persist_terminal_metadata(terminal_id, cx);
        }
    }

    fn persist_terminal_metadata(&self, terminal_id: TerminalId, cx: &mut Context<Self>) {
        let Some(store) = TerminalThreadMetadataStore::try_global(cx) else {
            return;
        };
        let Some(metadata) = self.terminal_metadata(terminal_id, cx) else {
            return;
        };
        store.update(cx, |store, cx| {
            store.save(metadata, cx);
        });
    }

    fn terminal_metadata(
        &self,
        terminal_id: TerminalId,
        cx: &App,
    ) -> Option<TerminalThreadMetadata> {
        let terminal = self.terminals.get(&terminal_id)?;
        // The existing restore contract starts a shell and replays its init
        // command. An interactive CLI has no verified resume contract here.
        if terminal.provider.is_some() {
            return None;
        }
        let project = self.project.read(cx);
        Some(TerminalThreadMetadata {
            terminal_id,
            title: terminal.terminal_title(cx),
            custom_title: terminal.custom_title(cx),
            created_at: terminal.created_at,
            worktree_paths: project.worktree_paths(cx),
            remote_connection: project.remote_connection_options(cx).cloned(),
            working_directory: terminal.working_directory.clone(),
        })
    }

    pub fn restore_terminal(
        &mut self,
        metadata: TerminalThreadMetadata,
        focus: bool,
        source: AgentThreadSource,
        workspace: Option<&Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending_terminal_spawn == Some(metadata.terminal_id) {
            return;
        }
        if self.has_terminal(metadata.terminal_id) {
            self.activate_terminal(metadata.terminal_id, focus, window, cx);
            return;
        }

        if !self.supports_terminal(cx) {
            return;
        }

        let working_directory = self.terminal_restore_working_directory(&metadata, workspace, cx);
        let initial_title = Self::terminal_restore_initial_title(&metadata);
        self.spawn_terminal(
            metadata.terminal_id,
            working_directory,
            metadata.custom_title.clone(),
            initial_title,
            Some(metadata.created_at),
            true,
            focus,
            true,
            source,
            window,
            cx,
        );
    }

    fn restore_terminal_for_panel_load(
        &mut self,
        metadata: TerminalThreadMetadata,
        focus: bool,
        source: AgentThreadSource,
        workspace: Option<&Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(test)]
        self.restore_test_terminal(metadata, focus, source, workspace, window, cx)
            .log_err();

        #[cfg(not(test))]
        self.restore_terminal(metadata, focus, source, workspace, window, cx);
    }

    fn terminal_restore_working_directory(
        &self,
        metadata: &TerminalThreadMetadata,
        workspace: Option<&Workspace>,
        cx: &App,
    ) -> Option<PathBuf> {
        if let Some(working_directory) = metadata.working_directory.clone() {
            return Some(working_directory);
        }

        if let Some(workspace) = workspace {
            return terminal_view::default_working_directory(workspace, cx);
        }

        self.default_terminal_working_directory(cx)
    }

    fn terminal_restore_initial_title(metadata: &TerminalThreadMetadata) -> Option<SharedString> {
        (!metadata.title.is_empty()).then(|| metadata.title.clone())
    }

    fn edit_terminal_title(
        &mut self,
        terminal_id: TerminalId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };

        if let Some(title_editor) = terminal.title_editor.as_ref() {
            title_editor.focus_handle(cx).focus(window, cx);
            return;
        }

        let title = terminal.editable_title(cx).to_string();
        let title_editor_initial_title = title.clone();
        let title_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text(title, window, cx);
            editor
        });
        let title_editor_subscription = cx.subscribe_in(
            &title_editor,
            window,
            move |this, title_editor, event: &editor::EditorEvent, window, cx| {
                this.handle_terminal_title_editor_event(
                    terminal_id,
                    title_editor,
                    event,
                    window,
                    cx,
                );
            },
        );
        title_editor.update(cx, |editor, cx| {
            editor.select_all(&editor::actions::SelectAll, window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        terminal.title_editor = Some(title_editor);
        terminal.title_editor_initial_title = Some(title_editor_initial_title);
        terminal.title_editor_subscription = Some(title_editor_subscription);
        cx.notify();
    }

    fn stop_editing_terminal_title(
        &mut self,
        terminal_id: TerminalId,
        focus_terminal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };
        let terminal_view = terminal.view.clone();
        terminal.title_editor = None;
        terminal.title_editor_initial_title = None;
        terminal.title_editor_subscription = None;
        let title_changed = terminal.refresh_title(cx);

        if focus_terminal {
            terminal_view.focus_handle(cx).focus(window, cx);
        }
        if title_changed {
            cx.emit(AgentPanelEvent::EntryChanged);
        }
        cx.notify();
    }

    fn handle_terminal_title_editor_event(
        &mut self,
        terminal_id: TerminalId,
        title_editor: &Entity<Editor>,
        event: &editor::EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            editor::EditorEvent::BufferEdited => {
                if !title_editor.read(cx).is_focused(window) {
                    return;
                }
                let Some((terminal_view, initial_title, terminal_title)) =
                    self.terminals.get(&terminal_id).and_then(|terminal| {
                        terminal
                            .title_editor
                            .as_ref()
                            .is_some_and(|current_editor| current_editor == title_editor)
                            .then(|| {
                                (
                                    terminal.view.clone(),
                                    terminal.title_editor_initial_title.clone(),
                                    terminal.terminal_title(cx),
                                )
                            })
                    })
                else {
                    return;
                };
                let new_title = title_editor.read(cx).text(cx);
                if initial_title.as_deref() == Some(new_title.as_str()) {
                    return;
                }
                let custom_title = normalize_terminal_custom_title(
                    terminal_title.as_ref(),
                    SharedString::from(new_title),
                );

                cx.defer(move |cx| {
                    terminal_view.update(cx, |terminal_view, cx| {
                        terminal_view
                            .set_custom_title(custom_title.map(|title| title.to_string()), cx);
                    });
                });
            }
            editor::EditorEvent::Blurred => {
                if self
                    .terminals
                    .get(&terminal_id)
                    .and_then(|terminal| terminal.title_editor.as_ref())
                    .is_some_and(|current_editor| current_editor == title_editor)
                {
                    self.stop_editing_terminal_title(terminal_id, false, window, cx);
                }
            }
            _ => {}
        }
    }

    fn mark_terminal_notification(
        &mut self,
        terminal_id: TerminalId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_terminal_visible(terminal_id, window, cx) {
            return;
        }
        let newly_notified = {
            let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
                return;
            };
            if terminal.has_notification {
                false
            } else {
                terminal.has_notification = true;
                true
            }
        };
        if newly_notified {
            cx.emit(AgentPanelEvent::EntryChanged);
            cx.notify();
            #[cfg(feature = "audio")]
            self.play_terminal_notification_sound(
                self.terminal_status_visible(terminal_id, window, cx),
                cx,
            );
            self.show_terminal_notification(terminal_id, window, cx);
        }
    }

    fn show_terminal_notification(
        &mut self,
        terminal_id: TerminalId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(terminal) = self.terminals.get(&terminal_id) else {
            return;
        };
        if terminal.notification_tag.is_some() {
            return;
        }
        let title = terminal.title(cx);
        if self.terminal_status_visible(terminal_id, window, cx) {
            return;
        }
        let settings = AgentSettings::get_global(cx);
        if settings.notify_when_agent_waiting != NotifyWhenAgentWaiting::Never {
            window.request_attention();
            self.post_terminal_system_notification(terminal_id, &title, window, cx);
        }
    }

    fn post_terminal_system_notification(
        &mut self,
        terminal_id: TerminalId,
        title: &SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tag = NotificationTag::new(format!(
            "agent-terminal-{:?}-{terminal_id:?}",
            cx.entity_id()
        ));
        let workspace = self.workspace.clone();
        let panel = cx.weak_entity();
        let handle = window.window_handle().downcast::<MultiWorkspace>();
        let project_name = workspace.upgrade().and_then(|workspace| {
            workspace
                .read(cx)
                .project()
                .read(cx)
                .visible_worktrees(cx)
                .next()
                .map(|worktree| worktree.read(cx).root_name_str().to_string())
        });
        super::system_notifications::show(
            cx,
            tag.clone(),
            title.clone(),
            project_name.unwrap_or_default().into(),
            move |cx| {
                if let Some(panel) = panel.upgrade() {
                    panel.update(cx, |panel, cx| {
                        panel.dismiss_terminal_notifications(terminal_id, cx)
                    });
                }
                let Some(handle) = handle else { return };
                cx.activate(true);
                handle
                    .update(cx, |multi_workspace, window, cx| {
                        window.activate_window();
                        let Some(workspace) = workspace.upgrade() else {
                            return;
                        };
                        multi_workspace.activate(workspace.clone(), None, window, cx);
                        workspace.update(cx, |workspace, cx| {
                            workspace.reveal_panel::<AgentPanel>(window, cx);
                            if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                                panel.update(cx, |panel, cx| {
                                    panel.activate_terminal(terminal_id, true, window, cx)
                                });
                            }
                            workspace.focus_panel::<AgentPanel>(window, cx);
                        });
                    })
                    .log_err();
            },
        );
        let this_panel = cx.entity();
        let window_activation_subscription =
            cx.observe_window_activation(window, move |this, window, cx| {
                this.dismiss_terminal_notification_if_visible(terminal_id, window, cx);
            });
        let multi_workspace_subscription =
            window
                .root::<MultiWorkspace>()
                .flatten()
                .map(|multi_workspace| {
                    cx.observe_in(&multi_workspace, window, move |this, _, window, cx| {
                        this.dismiss_terminal_notification_if_visible(terminal_id, window, cx);
                    })
                });
        let agent_panel_subscription = cx.subscribe_in(
            &this_panel,
            window,
            move |this, _, event: &AgentPanelEvent, window, cx| {
                if matches!(
                    event,
                    AgentPanelEvent::ActiveViewChanged | AgentPanelEvent::ActiveViewFocused
                ) {
                    this.dismiss_terminal_notification_if_visible(terminal_id, window, cx);
                }
            },
        );
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            super::system_notifications::dismiss(cx, &tag);
            return;
        };
        terminal.notification_tag = Some(tag);
        terminal
            .notification_subscriptions
            .push(window_activation_subscription);
        terminal
            .notification_subscriptions
            .push(agent_panel_subscription);
        if let Some(subscription) = multi_workspace_subscription {
            terminal.notification_subscriptions.push(subscription);
        }
    }

    fn dismiss_terminal_notifications(&mut self, terminal_id: TerminalId, cx: &mut App) {
        let Some(terminal) = self.terminals.get_mut(&terminal_id) else {
            return;
        };
        if let Some(tag) = terminal.notification_tag.take() {
            super::system_notifications::dismiss(cx, &tag);
        }
        terminal.notification_subscriptions.clear();
    }

    fn dismiss_all_terminal_notifications(&mut self, cx: &mut App) {
        let terminal_ids = self.terminals.keys().copied().collect::<Vec<_>>();
        for terminal_id in terminal_ids {
            self.dismiss_terminal_notifications(terminal_id, cx);
        }
    }

    pub fn dismiss_all_notifications(&mut self, cx: &mut Context<Self>) -> bool {
        let mut dismissed = false;
        for conversation_view in self.conversation_views() {
            dismissed |= conversation_view.update(cx, |view, cx| view.dismiss_notifications(cx));
        }
        let had_terminal_notifications = self
            .terminals
            .values()
            .any(|t| t.notification_tag.is_some());
        if had_terminal_notifications {
            self.dismiss_all_terminal_notifications(cx);
            dismissed = true;
        }
        dismissed
    }

    fn active_terminal_visible(&self, terminal_id: TerminalId, window: &Window, cx: &App) -> bool {
        if !window.is_window_active() {
            return false;
        }
        if !self.terminal_surface_visible(terminal_id) {
            return false;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return false;
        };
        if let Some(multi_workspace) = window.root::<MultiWorkspace>().flatten() {
            let multi_workspace = multi_workspace.read(cx);
            if multi_workspace.workspace() != &workspace {
                return false;
            }
        }
        AgentPanel::is_visible(&workspace, cx)
    }

    fn terminal_surface_visible(&self, terminal_id: TerminalId) -> bool {
        self.active_terminal_id() == Some(terminal_id)
            && matches!(self.visible_surface(), VisibleSurface::Terminal(_))
    }

    fn terminal_status_visible(&self, terminal_id: TerminalId, window: &Window, cx: &App) -> bool {
        if !window.is_window_active() {
            return false;
        }

        if let Some(multi_workspace) = window.root::<MultiWorkspace>().flatten() {
            let multi_workspace = multi_workspace.read(cx);
            if multi_workspace.sidebar_open() && multi_workspace.is_threads_list_view_active(cx) {
                return true;
            }

            let Some(workspace) = self.workspace.upgrade() else {
                return false;
            };

            return multi_workspace.workspace() == &workspace
                && self.terminal_surface_visible(terminal_id)
                && AgentPanel::is_visible(&workspace, cx);
        }

        self.workspace.upgrade().is_some_and(|workspace| {
            self.terminal_surface_visible(terminal_id) && AgentPanel::is_visible(&workspace, cx)
        })
    }

    fn dismiss_terminal_notification_if_visible(
        &mut self,
        terminal_id: TerminalId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.terminal_status_visible(terminal_id, window, cx) {
            return;
        }
        if self.active_terminal_visible(terminal_id, window, cx)
            && let Some(terminal) = self.terminals.get_mut(&terminal_id)
            && terminal.has_notification
        {
            terminal.has_notification = false;
            cx.emit(AgentPanelEvent::EntryChanged);
            cx.notify();
        }
        self.dismiss_terminal_notifications(terminal_id, cx);
    }

    #[cfg(feature = "audio")]
    fn play_terminal_notification_sound(&self, visible: bool, cx: &mut App) {
        let settings = AgentSettings::get_global(cx);
        if settings.play_sound_when_agent_done.should_play(visible) {
            Audio::play_sound(Sound::AgentDone, cx);
        }
    }

    fn default_terminal_working_directory(&self, cx: &App) -> Option<PathBuf> {
        // Reuse the workspace-based helper so behavior matches the regular
        // terminal panel (e.g. `WorkingDirectory::FirstProjectDirectory` falling
        // back to a file's parent directory when the worktree root is a file).
        self.workspace
            .upgrade()
            .and_then(|workspace| terminal_view::default_working_directory(workspace.read(cx), cx))
    }

    fn has_open_project(&self, cx: &App) -> bool {
        self.project.read(cx).visible_worktrees(cx).next().is_some()
    }

    pub fn activate_draft(
        &mut self,
        focus: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_open_project(cx) {
            return;
        }

        let draft = self.ensure_draft(source, window, cx);
        if let BaseView::AgentThread { conversation_view } = &self.base_view {
            if conversation_view.entity_id() == draft.entity_id() {
                if focus {
                    self.activation_focus_handle(cx).focus(window, cx);
                }
                return;
            }
        }
        self.set_base_view(
            BaseView::AgentThread {
                conversation_view: draft,
            },
            focus,
            window,
            cx,
        );
    }

    fn ensure_draft(
        &mut self,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ConversationView> {
        let desired_agent = self.selected_agent(cx);
        if let Some(draft) = &self.draft_thread {
            let draft_entity = draft.entity_id();
            let agent_matches = *draft.read(cx).agent_key() == desired_agent;
            let has_editor_content = draft.read(cx).root_thread_view().is_some_and(|tv| {
                !tv.read(cx)
                    .message_editor
                    .read(cx)
                    .text(cx)
                    .trim()
                    .is_empty()
            });
            // Only retarget the empty draft when the user is actively
            // viewing it — that's the case where switching agents in the
            // toolbar should replace the draft with one bound to the
            // newly-selected agent. When the draft is parked in its slot
            // while the user is viewing a real thread, `selected_agent`
            // reflects that real thread's agent and must not be allowed
            // to silently rebuild the draft.
            let draft_is_active = matches!(
                &self.base_view,
                BaseView::AgentThread { conversation_view }
                    if conversation_view.entity_id() == draft_entity
            );

            if agent_matches
                || has_editor_content
                || draft.read(cx).has_local_draft(cx)
                || draft.read(cx).has_pending_selections()
                || !draft_is_active
            {
                return draft.clone();
            }

            // Clean up the old empty draft's metadata so it doesn't
            // linger as a ghost entry in the sidebar.
            let old_draft_id = draft.read(cx).thread_id;
            self.discard_empty_draft(old_draft_id, cx);

            self.draft_thread = None;
            self._draft_editor_observation = None;
        }

        // A local draft has no server session or sidebar entry until the user connects.
        let active = self.active_conversation_view();
        let carry_over = active.is_none_or(|view| view.read(cx).agent_key() != &desired_agent);
        let parked_draft = self.retained_threads.iter().find_map(|(id, view)| {
            let view = view.read(cx);
            (carry_over && view.agent_key() == &desired_agent && view.has_local_draft(cx))
                .then_some(*id)
        });
        let draft =
            if let Some(draft) = parked_draft.and_then(|id| self.remove_retained_thread(&id)) {
                draft
            } else {
                self.create_agent_thread_with_server(
                    desired_agent,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    source,
                    window,
                    cx,
                )
                .conversation_view
            };

        self.draft_thread = Some(draft.clone());
        self.observe_draft_editor(&draft, cx);
        draft
    }

    fn observe_draft_editor(
        &mut self,
        conversation_view: &Entity<ConversationView>,
        cx: &mut Context<Self>,
    ) {
        if let Some(acp_thread) = conversation_view.read(cx).root_thread(cx) {
            self._draft_editor_observation = Some(cx.subscribe(
                &acp_thread,
                |this, acp_thread, event: &AcpThreadEvent, cx| {
                    if !acp_thread.read(cx).is_draft_thread()
                        && this.draft_thread.as_ref().is_some_and(|draft| {
                            draft
                                .read(cx)
                                .root_thread(cx)
                                .is_some_and(|thread| thread.entity_id() == acp_thread.entity_id())
                        })
                    {
                        this.draft_thread = None;
                        this._draft_editor_observation = None;
                        this.serialize(cx);
                        return;
                    }

                    if let AcpThreadEvent::PromptUpdated = event {
                        this.serialize(cx);
                    }
                },
            ));
        } else {
            let cv = conversation_view.clone();
            self._draft_editor_observation = Some(cx.observe(&cv, |this, cv, cx| {
                if cv.read(cx).root_thread(cx).is_some() {
                    this.observe_draft_editor(&cv, cx);
                }
            }));
        }
    }

    /// Sets up an editor observation on the active view that reclaims
    /// it as ephemeral when the editor becomes empty. Only activates
    /// for non-ephemeral draft threads.
    fn observe_active_draft_for_empty_editor(
        &mut self,
        conversation_view: &Entity<ConversationView>,
        cx: &mut Context<Self>,
    ) {
        let thread_id = conversation_view.read(cx).thread_id;
        let is_ephemeral = self
            .draft_thread
            .as_ref()
            .is_some_and(|d| d.read(cx).thread_id == thread_id);
        if is_ephemeral {
            self._active_draft_reclaim_observation = None;
            return;
        }
        let is_draft = conversation_view
            .read(cx)
            .root_thread(cx)
            .is_some_and(|t| t.read(cx).is_draft_thread());
        if !is_draft {
            self._active_draft_reclaim_observation = None;
            return;
        }
        let Some(editor) = conversation_view
            .read(cx)
            .active_thread()
            .map(|tv| tv.read(cx).message_editor.clone())
        else {
            self._active_draft_reclaim_observation = None;
            return;
        };
        let cv = conversation_view.clone();
        self._active_draft_reclaim_observation =
            Some(cx.observe(&editor, move |this, _editor, cx| {
                let editor_has_text = cv.read(cx).active_thread().is_some_and(|tv| {
                    !tv.read(cx)
                        .message_editor
                        .read(cx)
                        .text(cx)
                        .trim()
                        .is_empty()
                });
                if editor_has_text {
                    return;
                }
                if this.ephemeral_draft_thread_id(cx) == Some(thread_id) {
                    return;
                }
                if this.active_thread_id(cx) != Some(thread_id) {
                    return;
                }
                if this.try_make_empty_draft_ephemeral(cv.clone(), cx) {
                    this._active_draft_reclaim_observation = None;
                    cx.emit(AgentPanelEvent::EntryChanged);
                    cx.notify();
                }
            }));
    }

    fn try_make_empty_draft_ephemeral(
        &mut self,
        conversation_view: Entity<ConversationView>,
        cx: &mut Context<Self>,
    ) -> bool {
        let (thread_id, is_draft, is_empty) = {
            let conversation = conversation_view.read(cx);
            let thread_id = conversation.thread_id;
            let is_draft = conversation
                .root_thread(cx)
                .is_some_and(|thread| thread.read(cx).is_draft_thread());
            let is_empty = if let Some(thread_view) = conversation.active_thread() {
                thread_view
                    .read(cx)
                    .message_editor
                    .read(cx)
                    .text(cx)
                    .trim()
                    .is_empty()
            } else {
                !self.draft_has_content(&conversation_view, cx)
            };

            (thread_id, is_draft, is_empty)
        };

        if !is_draft || !is_empty {
            return false;
        }

        self.remove_retained_thread(&thread_id);
        self.set_ephemeral_draft(conversation_view, cx);
        true
    }

    /// Moves a conversation view into the ephemeral `draft_thread` slot,
    /// cleaning up any previous ephemeral draft and deleting the thread's
    /// metadata so it no longer appears in the sidebar.
    fn set_ephemeral_draft(
        &mut self,
        conversation_view: Entity<ConversationView>,
        cx: &mut Context<Self>,
    ) {
        if let Some(old_draft) = self.draft_thread.take() {
            let old_id = old_draft.read(cx).thread_id;
            let new_id = conversation_view.read(cx).thread_id;
            if old_id != new_id {
                self.discard_empty_draft(old_id, cx);
            }
            self._draft_editor_observation = None;
        }
        self.draft_thread = Some(conversation_view.clone());
        self.observe_draft_editor(&conversation_view, cx);
        self.serialize(cx);
    }

    /// Creates a new retained thread and inserts it into the sidebar without
    /// switching the active view to it. Used by the `create_thread` agent tool,
    /// which passes an initial prompt, and optionally an agent and model
    /// override.
    pub fn create_thread_with_options(
        &mut self,
        options: CreateThreadOptions,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ThreadId {
        let (agent, override_used) = if let Some(override_agent) = options.agent {
            (override_agent, true)
        } else {
            (self.selected_agent.clone(), false)
        };
        // If the caller explicitly overrode the agent (e.g., the `create_thread`
        // tool wants to spawn a sibling thread using a specific agent), we
        // shouldn't let that change the panel's selected_agent or the
        // last-used-agent preference. Snapshot and restore both.
        let saved_selected_agent = override_used.then(|| self.selected_agent.clone());
        let thread = self.create_agent_thread_with_server(
            agent,
            None,
            None,
            options.work_dirs,
            options.title.clone(),
            options.initial_content,
            options.model,
            source,
            window,
            cx,
        );
        if let Some(original) = saved_selected_agent {
            self.set_selected_agent_and_persist(original, cx);
        }
        let thread_id = thread.conversation_view.read(cx).thread_id;
        self.insert_retained_thread(thread_id, thread.conversation_view, cx);
        thread_id
    }

    pub fn active_thread_id(&self, cx: &App) -> Option<ThreadId> {
        match &self.base_view {
            BaseView::AgentThread { conversation_view } => {
                Some(conversation_view.read(cx).thread_id)
            }
            _ => None,
        }
    }

    pub(crate) fn close_external_thread(
        &mut self,
        id: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.conversation_view_for_id(&id, cx).cloned() else {
            return;
        };
        let conversation = view.read(cx);
        if !conversation.can_close_external_thread(cx)
            || conversation
                .as_connected()
                .is_some_and(|state| state.closing)
        {
            return;
        }
        if conversation.has_pending_work_or_input(cx) {
            Self::show_deferred_toast(
                &self.workspace,
                ui::t("Finish or stop pending work and save or clear unsent input before closing."),
                cx,
            );
            return;
        }
        let Some(root) = conversation.root_thread(cx) else {
            return;
        };
        let connection = root.read(cx).connection().clone();
        let session = root.read(cx).session_id().clone();
        if !connection.supports_close_session() {
            self.detach_external_thread(&view, &root, window, cx);
            return;
        }
        view.update(cx, |view, cx| {
            if let Some(state) = view.as_connected_mut() {
                state.closing = true;
                cx.notify();
            }
        });
        let closing = connection.close_session(&session, cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = closing.await;
            this.update_in(cx, |this, window, cx| {
                if this.conversation_view_for_id(&id, cx) != Some(&view)
                    || view.read(cx).root_thread(cx).as_ref() != Some(&root)
                {
                    return;
                }
                if result.is_err() {
                    view.update(cx, |view, cx| {
                        if let Some(state) = view.as_connected_mut() {
                            state.closing = false;
                            cx.notify();
                        }
                    });
                    Self::show_deferred_toast(
                        &this.workspace,
                        ui::t("Could not close the external thread. Try again."),
                        cx,
                    );
                    return;
                }
                this.detach_external_thread(&view, &root, window, cx);
            })
            .log_err();
        })
        .detach();
    }

    fn detach_external_thread(
        &mut self,
        view: &Entity<ConversationView>,
        root: &Entity<AcpThread>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = view.read(cx).thread_id;
        let key = view.read(cx).agent_key().clone();
        let connection = root.read(cx).connection().clone();
        // Drop the cache's last reference before activating a draft. Otherwise
        // the draft immediately opens a new session on the same transport.
        let shared = self
            .conversation_views()
            .iter()
            .chain(self.draft_thread.iter())
            .any(|other| other != view && other.read(cx).agent_key() == &key);
        if !shared {
            self.connection_store.update(cx, |store, cx| {
                store.forget_connection(&key, &connection, cx)
            });
        } else if !connection.supports_close_session() {
            Self::show_deferred_toast(
                &self.workspace,
                ui::t("This agent can only release sessions when all its threads are closed."),
                cx,
            );
        }
        self.remove_retained_thread(&id);
        if self
            .draft_thread
            .as_ref()
            .is_some_and(|view| view.read(cx).thread_id == id)
        {
            self.draft_thread = None;
            self._draft_editor_observation = None;
        }
        if self.active_thread_id(cx) == Some(id) {
            self.base_view = BaseView::Uninitialized;
            self.activate_draft(false, AgentThreadSource::AgentWorkspace, window, cx);
            if matches!(self.base_view, BaseView::Uninitialized) {
                self.refresh_base_view_subscriptions(window, cx);
            }
        }
        self.serialize(cx);
        cx.emit(AgentPanelEvent::ActiveViewChanged);
        cx.notify();
    }

    /// Drops a thread — retained or the active ephemeral draft — from
    /// the panel and deletes its metadata row. Used by the sidebar when
    /// the user dismisses a parked draft.
    pub fn remove_thread(&mut self, id: ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        self.remove_thread_internal(id, true, window, cx);
    }

    pub fn remove_thread_without_activating_draft(
        &mut self,
        id: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.remove_thread_internal(id, false, window, cx);
    }

    fn remove_thread_internal(
        &mut self,
        id: ThreadId,
        activate_draft_after_remove: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(id)
            .is_some_and(|entry| entry.agent_id == *agent::ZED_AGENT_ID)
        {
            return;
        }
        self.remove_retained_thread(&id);
        self.local_drafts.remove(&id);
        self.local_editors.remove(&id);
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.delete(id, cx);
        });

        if self
            .draft_thread
            .as_ref()
            .is_some_and(|d| d.read(cx).thread_id == id)
        {
            self.draft_thread = None;
            self._draft_editor_observation = None;
        }

        if self.active_thread_id(cx) == Some(id) {
            // Activating another view must not retain the thread that was explicitly removed
            self.base_view = BaseView::Uninitialized;
            if activate_draft_after_remove {
                self.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
            } else {
                self.refresh_base_view_subscriptions(window, cx);
            }
            self.serialize(cx);
            cx.emit(AgentPanelEvent::ActiveViewChanged);
            cx.notify();
        }
    }

    pub fn ephemeral_draft_thread_id(&self, cx: &App) -> Option<ThreadId> {
        let draft = self.draft_thread.as_ref()?;
        let draft = draft.read(cx);
        (draft.local_draft_editor().is_some()
            || draft
                .root_thread(cx)
                .is_some_and(|thread| thread.read(cx).is_draft_thread()))
        .then_some(draft.thread_id)
    }

    pub fn active_terminal_id(&self) -> Option<TerminalId> {
        match &self.base_view {
            BaseView::Terminal { terminal_id } => Some(*terminal_id),
            _ => None,
        }
    }

    pub fn has_terminal(&self, terminal_id: TerminalId) -> bool {
        self.terminals.contains_key(&terminal_id)
    }

    pub fn rename_terminal(
        &mut self,
        terminal_id: TerminalId,
        title: SharedString,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(terminal) = self.terminals.get(&terminal_id) else {
            return false;
        };
        let terminal_title = terminal.terminal_title(cx);
        let custom_title = normalize_terminal_custom_title(terminal_title.as_ref(), title);
        let terminal_view = terminal.view.clone();
        cx.defer(move |cx| {
            terminal_view.update(cx, |terminal_view, cx| {
                terminal_view.set_custom_title(custom_title.map(|title| title.to_string()), cx);
            });
        });
        true
    }

    pub fn terminals(&self, cx: &App) -> Vec<AgentPanelTerminalInfo> {
        self.terminals
            .iter()
            .map(|(id, terminal)| AgentPanelTerminalInfo {
                agent: terminal.provider.map(Agent::NativeRuntime),
                id: *id,
                title: terminal.title(cx),
                created_at: terminal.created_at,
                has_notification: terminal.has_notification,
                custom_title: terminal.custom_title(cx),
                working_directory: terminal.working_directory.clone(),
            })
            .collect()
    }

    pub fn editor_text(&self, id: ThreadId, cx: &App) -> Option<String> {
        self.editor_text_if_in_memory(id, cx).flatten()
    }

    pub fn editor_text_if_in_memory(&self, id: ThreadId, cx: &App) -> Option<Option<String>> {
        let cv = self
            .retained_threads
            .get(&id)
            .or_else(|| {
                self.draft_thread
                    .as_ref()
                    .filter(|draft| draft.read(cx).thread_id == id)
            })
            .or_else(|| match &self.base_view {
                BaseView::AgentThread { conversation_view }
                    if conversation_view.read(cx).thread_id == id =>
                {
                    Some(conversation_view)
                }
                _ => None,
            })?;
        let editor = cv.read(cx).local_draft_editor().cloned().or_else(|| {
            cv.read(cx)
                .root_thread_view()
                .map(|view| view.read(cx).message_editor.clone())
        })?;
        let text = editor.read(cx).text(cx);
        if text.trim().is_empty() {
            Some(None)
        } else {
            Some(Some(text))
        }
    }

    pub fn draft_prompt_blocks_if_in_memory(
        &self,
        id: ThreadId,
        cx: &App,
    ) -> Option<Vec<acp_v2::ContentBlock>> {
        let cv = self
            .retained_threads
            .get(&id)
            .or_else(|| {
                self.draft_thread
                    .as_ref()
                    .filter(|draft| draft.read(cx).thread_id == id)
            })
            .or_else(|| match &self.base_view {
                BaseView::AgentThread { conversation_view }
                    if conversation_view.read(cx).thread_id == id =>
                {
                    Some(conversation_view)
                }
                _ => None,
            })?;
        if let Some(editor) = cv.read(cx).local_draft_editor() {
            return Some(editor.read(cx).draft_content_blocks_snapshot(cx));
        }
        let thread_view = cv.read(cx).root_thread_view()?;
        let thread_view = thread_view.read(cx);
        if thread_view
            .message_editor
            .read(cx)
            .editor()
            .read(cx)
            .read_only(cx)
        {
            return Some(
                thread_view
                    .thread
                    .read(cx)
                    .draft_prompt()
                    .map(|blocks| blocks.to_vec())
                    .unwrap_or_default(),
            );
        }
        Some(
            thread_view
                .message_editor
                .read(cx)
                .draft_content_blocks_snapshot(cx),
        )
    }

    fn new_native_agent_thread_from_summary(
        &mut self,
        action: &NewNativeAgentThreadFromSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(AgentInitialContent::ThreadSummary { session_id, title }) =
            Self::initial_content_for_thread_summary(action.from_session_id.clone(), cx)
        {
            self.open_thread(session_id, None, title, window, cx);
        } else {
            Self::show_deferred_toast(
                &self.workspace,
                ui::t("No matching local history was found for this project."),
                cx,
            );
        }
    }

    fn initial_content_for_thread_summary(
        session_id: acp_v2::SessionId,
        cx: &App,
    ) -> Option<AgentInitialContent> {
        let thread = ThreadStore::global(cx)
            .read(cx)
            .entries()
            .find(|t| t.id == session_id)?;
        // The native thread store has no title for threads whose title was
        // never generated, e.g. with `auto_generate_thread_titles` off.
        let title = ThreadMetadataStore::try_global(cx)
            .and_then(|store| {
                store
                    .read(cx)
                    .entries()
                    .find(|entry| {
                        entry.agent_id == *agent::ZED_AGENT_ID
                            && entry.session_id.as_ref() == Some(&session_id)
                    })?
                    .title()
            })
            .unwrap_or(thread.title);

        Some(AgentInitialContent::ThreadSummary {
            session_id: thread.id,
            title: Some(title),
        })
    }

    fn external_thread(
        &mut self,
        agent_choice: Option<crate::Agent>,
        resume_thread_id: Option<ThreadId>,
        work_dirs: Option<PathList>,
        title: Option<SharedString>,
        initial_content: Option<AgentInitialContent>,
        focus: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if resume_thread_id.is_none() && !self.has_open_project(cx) {
            return;
        }

        let agent = agent_choice.unwrap_or_else(|| self.selected_agent(cx));
        if source == AgentThreadSource::GitPanel {
            // Git actions still hold the workspace. MessageEditor may consult
            // its active item while materializing the editable attachment.
            let roots = self.project.read(cx).default_path_list(cx);
            cx.defer_in(window, move |this, window, cx| {
                if this.selected_agent != agent
                    || this.project.read(cx).default_path_list(cx) != roots
                {
                    Self::show_deferred_toast(
                        &this.workspace,
                        ui::t("The selected project or agent is no longer available."),
                        cx,
                    );
                    return;
                }
                this.external_thread(
                    Some(agent),
                    None,
                    Some(roots),
                    title,
                    initial_content,
                    focus,
                    AgentThreadSource::Handoff,
                    window,
                    cx,
                );
            });
            return;
        }
        let thread = self.create_agent_thread_with_server(
            agent,
            None,
            resume_thread_id,
            work_dirs,
            title,
            initial_content,
            None,
            source,
            window,
            cx,
        );
        self.set_base_view(thread.into(), focus, window, cx);
    }

    fn manage_skills(
        &mut self,
        _action: &ManageSkills,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.dispatch_action(
            Box::new(zed_actions::OpenSettingsAt {
                path: zed_actions::AGENT_SKILLS_SETTINGS_PATH.to_string(),
                target: None,
            }),
            cx,
        );
    }

    pub fn refresh_skills(&mut self, cx: &mut Context<Self>) {
        cx.notify();
    }

    fn expand_message_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conversation_view) = self.active_conversation_view() else {
            return;
        };

        let Some(active_thread) = conversation_view.read(cx).root_thread_view() else {
            return;
        };

        active_thread.update(cx, |active_thread, cx| {
            active_thread.expand_message_editor(&ExpandMessageEditor, window, cx);
            active_thread.activation_focus_handle(cx).focus(window, cx);
        })
    }

    pub fn toggle_options_menu(
        &mut self,
        _: &ToggleOptionsMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        self.agent_panel_menu_handle.toggle(window, cx);
    }

    pub fn toggle_new_thread_menu(
        &mut self,
        _: &ToggleNewThreadMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_open_project(cx) {
            return;
        }

        // The menu reads live capabilities from both the panel and the workspace.
        // An action handler may still be updating both entities here.
        let handle = self.new_thread_menu_handle.clone();
        window.defer(cx, move |window, cx| handle.toggle(window, cx));
    }

    pub fn increase_font_size(
        &mut self,
        action: &IncreaseBufferFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_font_size_action(action.persist, px(1.0), cx);
    }

    pub fn decrease_font_size(
        &mut self,
        action: &DecreaseBufferFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_font_size_action(action.persist, px(-1.0), cx);
    }

    fn handle_font_size_action(&mut self, persist: bool, delta: Pixels, cx: &mut Context<Self>) {
        match self.visible_font_size() {
            WhichFontSize::AgentFont => {
                if persist {
                    update_settings_file(self.fs.clone(), cx, move |settings, cx| {
                        let agent_ui_font_size =
                            ThemeSettings::get_global(cx).agent_ui_font_size(cx) + delta;
                        let agent_buffer_font_size =
                            ThemeSettings::get_global(cx).agent_buffer_font_size(cx) + delta;

                        let _ = settings.theme.agent_ui_font_size.insert(
                            f32::from(theme_settings::clamp_font_size(agent_ui_font_size)).into(),
                        );
                        let _ = settings.theme.agent_buffer_font_size.insert(
                            f32::from(theme_settings::clamp_font_size(agent_buffer_font_size))
                                .into(),
                        );
                    });
                } else {
                    theme_settings::adjust_agent_ui_font_size(cx, |size| size + delta);
                    theme_settings::adjust_agent_buffer_font_size(cx, |size| size + delta);
                }
            }
            WhichFontSize::None => {
                // The agent panel does not own this font size (e.g. when a
                // terminal is the visible surface). Let the action bubble up
                // to the workspace handler so the global buffer font size is
                // adjusted instead.
                cx.propagate();
            }
        }
    }

    pub fn reset_font_size(
        &mut self,
        action: &ResetBufferFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.visible_font_size() {
            WhichFontSize::AgentFont => {
                if action.persist {
                    update_settings_file(self.fs.clone(), cx, move |settings, _| {
                        settings.theme.agent_ui_font_size = None;
                        settings.theme.agent_buffer_font_size = None;
                    });
                } else {
                    theme_settings::reset_agent_ui_font_size(cx);
                    theme_settings::reset_agent_buffer_font_size(cx);
                }
            }
            WhichFontSize::None => {
                // Let the workspace handler reset the global buffer font size
                // that the terminal uses.
                cx.propagate();
            }
        }
    }

    pub fn reset_agent_zoom(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        theme_settings::reset_agent_ui_font_size(cx);
        theme_settings::reset_agent_buffer_font_size(cx);
    }

    pub fn toggle_zoom(&mut self, _: &ToggleZoom, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_workspace_active {
            let workspace = self.workspace.clone();
            window.defer(cx, move |window, cx| {
                if let Some(workspace) = workspace.upgrade()
                    && workspace.read(cx).is_agent_mode()
                    && workspace.read(cx).agent_editor_open()
                {
                    workspace.update(cx, |workspace, cx| {
                        workspace.toggle_agent_editor(window, cx)
                    });
                }
            });
            return;
        }
        if self.zoomed {
            cx.emit(PanelEvent::ZoomOut);
        } else {
            if !self.focus_handle(cx).contains_focused(window, cx) {
                self.activation_focus_handle(cx).focus(window, cx);
            }
            cx.emit(PanelEvent::ZoomIn);
        }
    }

    pub(crate) fn open_configuration(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.dispatch_action(
            Box::new(zed_actions::OpenSettingsPage {
                page: "AI".to_string(),
                target: None,
            }),
            cx,
        );
    }

    pub(crate) fn open_active_thread_as_markdown(
        &mut self,
        _: &OpenActiveThreadAsMarkdown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(workspace) = self.workspace.upgrade()
            && let Some(conversation_view) = self.active_conversation_view()
            && let Some(active_thread) = conversation_view.read(cx).active_thread().cloned()
        {
            active_thread.update(cx, |thread, cx| {
                thread
                    .open_thread_as_markdown(workspace, window, cx)
                    .detach_and_log_err(cx);
            });
        }
    }

    pub fn open_thread_as_markdown(
        &mut self,
        thread_id: ThreadId,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(conversation_view) = self.conversation_view_for_id(&thread_id, cx).cloned() else {
            return false;
        };
        let Some(thread_view) = conversation_view.read(cx).root_thread_view() else {
            return false;
        };
        thread_view.update(cx, |thread, cx| {
            thread
                .open_thread_as_markdown(workspace, window, cx)
                .detach_and_log_err(cx);
        });
        true
    }

    fn copy_thread_to_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = self.active_native_agent_thread(cx) else {
            Self::show_deferred_toast(
                &self.workspace,
                ui::t("No active native thread to copy"),
                cx,
            );
            return;
        };

        let workspace = self.workspace.clone();
        let load_task = thread.read(cx).to_db(cx);

        cx.spawn_in(window, async move |_this, cx| {
            let db_thread = load_task.await;
            let shared_thread = SharedThread::from_db_thread(&db_thread);
            let thread_data = shared_thread.to_bytes()?;
            let encoded = base64::Engine::encode(&base64::prelude::BASE64_STANDARD, &thread_data);

            cx.update(|_window, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(encoded));
                if let Some(workspace) = workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        struct ThreadCopiedToast;
                        workspace.show_toast(
                            workspace::Toast::new(
                                workspace::notifications::NotificationId::unique::<ThreadCopiedToast>(),
                                ui::t("Thread copied to clipboard (base64 encoded)"),
                            )
                            .autohide(),
                            cx,
                        );
                    });
                }
            })?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    pub(super) fn show_deferred_toast(
        workspace: &WeakEntity<workspace::Workspace>,
        message: impl Into<std::borrow::Cow<'static, str>> + 'static,
        cx: &mut App,
    ) {
        let workspace = workspace.clone();
        cx.defer(move |cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    struct AgentPanelToast;
                    workspace.show_toast(
                        workspace::Toast::new(
                            workspace::notifications::NotificationId::unique::<AgentPanelToast>(),
                            message,
                        )
                        .autohide(),
                        cx,
                    );
                });
            }
        });
    }

    fn load_thread_from_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_open_project(cx) {
            Self::show_deferred_toast(
                &self.workspace,
                ui::t("Open a project to load a thread"),
                cx,
            );
            return;
        }

        let Some(clipboard) = cx.read_from_clipboard() else {
            Self::show_deferred_toast(&self.workspace, ui::t("No clipboard content available"), cx);
            return;
        };

        let Some(encoded) = clipboard.text() else {
            Self::show_deferred_toast(
                &self.workspace,
                ui::t("Clipboard does not contain text"),
                cx,
            );
            return;
        };

        let thread_data = match base64::Engine::decode(&base64::prelude::BASE64_STANDARD, &encoded)
        {
            Ok(data) => data,
            Err(_) => {
                Self::show_deferred_toast(
                    &self.workspace,
                    ui::t("Failed to decode clipboard content (expected base64)"),
                    cx,
                );
                return;
            }
        };

        let shared_thread = match SharedThread::from_bytes(&thread_data) {
            Ok(thread) => thread,
            Err(_) => {
                Self::show_deferred_toast(
                    &self.workspace,
                    ui::t("Failed to parse thread data from clipboard"),
                    cx,
                );
                return;
            }
        };

        let thread = shared_thread.to_db_thread();
        let text = Agent::legacy_history_text(&thread);
        self.open_history_buffer(thread.title, text, window, cx);
    }

    fn show_thread_metadata(
        &mut self,
        _: &ShowThreadMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.active_thread_id(cx) else {
            Self::show_deferred_toast(&self.workspace, ui::t("No active thread"), cx);
            return;
        };

        let Some(store) = ThreadMetadataStore::try_global(cx) else {
            Self::show_deferred_toast(
                &self.workspace,
                ui::t("Thread metadata store not available"),
                cx,
            );
            return;
        };

        let Some(metadata) = store.read(cx).entry(thread_id).cloned() else {
            Self::show_deferred_toast(
                &self.workspace,
                ui::t("No metadata found for active thread"),
                cx,
            );
            return;
        };

        let json = thread_metadata_to_debug_json(&metadata);
        let text = serde_json::to_string_pretty(&json).unwrap_or_default();
        let title = format!("Thread Metadata: {}", metadata.display_title());

        self.open_json_buffer(title, text, window, cx);
    }

    fn show_all_sidebar_thread_metadata(
        &mut self,
        _: &ShowAllSidebarThreadMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = ThreadMetadataStore::try_global(cx) else {
            Self::show_deferred_toast(
                &self.workspace,
                ui::t("Thread metadata store not available"),
                cx,
            );
            return;
        };

        let entries: Vec<serde_json::Value> = store
            .read(cx)
            .entries()
            .filter(|t| !t.archived)
            .map(thread_metadata_to_debug_json)
            .collect();

        let json = serde_json::Value::Array(entries);
        let text = serde_json::to_string_pretty(&json).unwrap_or_default();

        self.open_json_buffer("All Sidebar Thread Metadata".to_string(), text, window, cx);
    }

    fn open_json_buffer(
        &self,
        title: String,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let json_language = self.language_registry.language_for_name("JSON");
        let project = self.project.clone();
        let workspace = self.workspace.clone();

        window
            .spawn(cx, async move |cx| {
                let json_language = json_language.await.ok();

                let buffer = project
                    .update(cx, |project, cx| {
                        project.create_buffer(json_language, false, cx)
                    })
                    .await?;

                buffer.update(cx, |buffer, cx| {
                    buffer.set_text(text, cx);
                    buffer.set_capability(language::Capability::ReadWrite, cx);
                });

                workspace.update_in(cx, |workspace, window, cx| {
                    let buffer =
                        cx.new(|cx| MultiBuffer::singleton(buffer, cx).with_title(title.clone()));

                    workspace.add_item_to_active_pane(
                        Box::new(cx.new(|cx| {
                            let mut editor =
                                Editor::for_multibuffer(buffer, Some(project.clone()), window, cx);
                            editor.set_breadcrumb_header(title);
                            editor.disable_mouse_wheel_zoom();
                            editor
                        })),
                        None,
                        true,
                        window,
                        cx,
                    );
                })?;

                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
    }

    pub fn workspace_id(&self) -> Option<WorkspaceId> {
        self.workspace_id
    }

    pub fn retained_threads(&self) -> &HashMap<ThreadId, Entity<ConversationView>> {
        &self.retained_threads
    }

    pub fn active_conversation_view(&self) -> Option<&Entity<ConversationView>> {
        match &self.base_view {
            BaseView::AgentThread { conversation_view } => Some(conversation_view),
            _ => None,
        }
    }

    pub fn add_quality_context(
        workspace: Entity<Workspace>,
        buffer: Entity<language::Buffer>,
        range: std::ops::Range<text::Anchor>,
        summary: String,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<()> {
        let panel = workspace
            .read(cx)
            .panel::<Self>(cx)
            .filter(|panel| panel.read(cx).enabled(cx))
            .context("Enable the Agent panel to add this issue.")?;
        // Focusing an uninitialized panel can spawn the user's default terminal.
        let targets_terminal = match &panel.read(cx).base_view {
            BaseView::Terminal { .. } => true,
            BaseView::AgentThread { .. } => false,
            BaseView::Uninitialized => panel.read(cx).should_create_terminal_for_new_entry(cx),
        };
        anyhow::ensure!(
            !targets_terminal,
            ui::t(
                "Open an Agent thread to add this issue. Terminal sessions do not support drafts."
            )
        );
        // Capture the issue before opening the panel. Session startup can outlive the source revision.
        let snapshot = buffer.read(cx).snapshot();
        anyhow::ensure!(
            range.start.is_valid(&snapshot) && range.end.is_valid(&snapshot),
            ui::t("This issue has changed. Run code analysis again.")
        );
        let points = range.to_point(&snapshot);
        anyhow::ensure!(
            points.start < points.end,
            ui::t("This issue has no source selection.")
        );
        let abs_path = buffer
            .read(cx)
            .project_path(cx)
            .and_then(|path| {
                workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .absolute_path(&path, cx)
            })
            .context("The issue file is no longer in this project.")?;
        let context = QualityContext {
            buffer,
            uri: MentionUri::Selection {
                abs_path: Some(abs_path),
                line_range: points.start.row..=points.end.row,
                column: None,
            },
            content: snapshot.text_for_range(range).collect(),
            summary,
        };
        workspace
            .update(cx, |workspace, cx| {
                workspace.focus_panel::<Self>(window, cx)
            })
            .context("The Agent panel is unavailable.")?;
        let conversation = panel
            .read(cx)
            .active_conversation_view()
            .cloned()
            .context("Open an Agent thread to add this issue.")?;
        conversation.update(cx, |conversation, cx| {
            conversation.insert_quality_context(context, window, cx)
        })
    }

    pub(crate) fn visible_conversation_view(&self) -> Option<&Entity<ConversationView>> {
        match self.visible_surface() {
            VisibleSurface::AgentThread(conversation_view) => Some(conversation_view),
            _ => None,
        }
    }

    fn toggle_terminal_thread_search(
        &mut self,
        _: &crate::ToggleSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(terminal) = self
            .active_terminal_id()
            .and_then(|terminal_id| self.terminals.get_mut(&terminal_id))
        else {
            cx.propagate();
            return;
        };

        let terminal_view = terminal.view.clone();
        let search_bar = terminal
            .search_bar
            .get_or_insert_with(|| cx.new(|cx| BufferSearchBar::new(None, window, cx)))
            .clone();
        let deployed = search_bar.update(cx, |search_bar, cx| {
            let terminal_item: &dyn ItemHandle = &terminal_view;
            search_bar.set_active_pane_item(Some(terminal_item), window, cx);
            search_bar.deploy(&DeployBufferSearch::find(), None, window, cx)
        });
        if deployed {
            cx.stop_propagation();
        } else {
            cx.propagate();
        }
    }

    pub fn conversation_view_for_id(
        &self,
        thread_id: &ThreadId,
        cx: &App,
    ) -> Option<&Entity<ConversationView>> {
        self.retained_threads.get(thread_id).or_else(|| {
            if let Some(view) = self.active_conversation_view()
                && view.read(cx).thread_id == *thread_id
            {
                Some(view)
            } else {
                None
            }
        })
    }

    pub fn regenerate_thread_title(
        &mut self,
        thread_id: ThreadId,
        cx: &mut Context<Self>,
    ) -> ThreadTitleRegenerationResult {
        let Some(conversation_view) = self.conversation_view_for_id(&thread_id, cx).cloned() else {
            return ThreadTitleRegenerationResult::NotOpen;
        };
        Self::regenerate_conversation_thread_title(conversation_view, cx)
    }

    fn regenerate_conversation_thread_title(
        conversation_view: Entity<ConversationView>,
        cx: &mut App,
    ) -> ThreadTitleRegenerationResult {
        let Some(thread) = conversation_view.read(cx).as_native_thread(cx) else {
            return ThreadTitleRegenerationResult::NotOpen;
        };
        let thread_id = conversation_view.read(cx).parent_id();
        thread.update(cx, |thread, cx| {
            if thread.is_generating_title() {
                ThreadTitleRegenerationResult::AlreadyGenerating
            } else if thread.summarization_model().is_none() {
                ThreadTitleRegenerationResult::NoModel
            } else if thread.regenerate_title_with_callback(cx, move |title, cx| {
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    store.set_generated_title(thread_id, title, cx);
                });
            }) {
                ThreadTitleRegenerationResult::Started
            } else {
                ThreadTitleRegenerationResult::AlreadyGenerating
            }
        })
    }

    pub fn conversation_views(&self) -> Vec<Entity<ConversationView>> {
        self.active_conversation_view()
            .into_iter()
            .cloned()
            .chain(self.retained_threads.values().cloned())
            .collect()
    }

    pub fn active_thread_view(&self, cx: &App) -> Option<Entity<ThreadView>> {
        let server_view = self.active_conversation_view()?;
        server_view.read(cx).root_thread_view()
    }

    pub fn active_agent_thread(&self, cx: &App) -> Option<Entity<AcpThread>> {
        match &self.base_view {
            BaseView::AgentThread { conversation_view } => {
                conversation_view.read(cx).root_thread(cx)
            }
            _ => None,
        }
    }

    pub fn is_retained_thread(&self, id: &ThreadId) -> bool {
        self.retained_threads.contains_key(id)
    }

    pub fn cancel_thread(&self, thread_id: &ThreadId, cx: &mut Context<Self>) -> bool {
        let conversation_views = self
            .active_conversation_view()
            .into_iter()
            .chain(self.retained_threads.values());

        for conversation_view in conversation_views {
            if *thread_id == conversation_view.read(cx).thread_id {
                if let Some(thread_view) = conversation_view.read(cx).root_thread_view() {
                    thread_view.update(cx, |view, cx| view.cancel_generation(cx));
                    return true;
                }
            }
        }
        false
    }

    fn update_thread_work_dirs(&self, cx: &mut Context<Self>) {
        let new_work_dirs = self.project.read(cx).default_path_list(cx);
        let new_worktree_paths = self.project.read(cx).worktree_paths(cx);

        let mut thread_ids = Vec::new();
        for conversation_view in self
            .active_conversation_view()
            .into_iter()
            .chain(self.retained_threads.values())
        {
            // The runtime binds a session to its original cwd. A changed workspace
            // must not rewrite its history to point at a different project.
            let conversation = conversation_view.read(cx);
            if matches!(
                conversation.agent_key(),
                Agent::NativeRuntime(_) | Agent::NativeAgent
            ) {
                continue;
            }
            thread_ids.push(conversation.thread_id);
            conversation_view.update(cx, |conversation_view, cx| {
                conversation_view.set_work_dirs(new_work_dirs.clone(), cx);
            });
        }

        if self.project.read(cx).is_via_collab() {
            return;
        }

        // Update metadata store so threads' path lists stay in sync with
        // the project's current worktrees. Without this, threads saved
        // before a worktree was added would have stale paths and not
        // appear under the correct sidebar group.
        if !thread_ids.is_empty() {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.update_worktree_paths(&thread_ids, new_worktree_paths, cx);
            });
        }
    }

    fn retain_running_thread(&mut self, old_view: BaseView, cx: &mut Context<Self>) {
        let BaseView::AgentThread { conversation_view } = old_view else {
            return;
        };

        if self
            .draft_thread
            .as_ref()
            .is_some_and(|d| d.entity_id() == conversation_view.entity_id())
        {
            if self.draft_has_content(&conversation_view, cx) {
                let thread_id = conversation_view.read(cx).thread_id;
                self.draft_thread = None;
                self._draft_editor_observation = None;
                self.insert_retained_thread(thread_id, conversation_view, cx);
                self.cleanup_retained_threads(cx);
            }
            return;
        }

        let thread_id = conversation_view.read(cx).thread_id;

        if self.retained_threads.contains_key(&thread_id) {
            return;
        }

        self.insert_retained_thread(thread_id, conversation_view, cx);
        self.cleanup_retained_threads(cx);
    }

    fn insert_retained_thread(
        &mut self,
        thread_id: ThreadId,
        conversation_view: Entity<ConversationView>,
        cx: &mut Context<Self>,
    ) {
        self.retained_threads
            .insert(thread_id, conversation_view.clone());
        self.observe_retained_thread(thread_id, conversation_view, cx);
    }

    fn observe_retained_thread(
        &mut self,
        thread_id: ThreadId,
        conversation_view: Entity<ConversationView>,
        cx: &mut Context<Self>,
    ) {
        let subscription = if let Some(acp_thread) = conversation_view.read(cx).root_thread(cx) {
            let subscription = cx.subscribe(&acp_thread, |this, acp_thread, event, cx| {
                if matches!(
                    event,
                    AcpThreadEvent::StatusChanged
                        | AcpThreadEvent::SubmissionUpdated(_)
                        | AcpThreadEvent::ToolAuthorizationReceived(_)
                        | AcpThreadEvent::ElicitationResponded(_)
                ) && acp_thread.read(cx).is_idle_for_retention()
                {
                    this.cleanup_retained_threads(cx);
                }
            });
            subscription
        } else {
            cx.observe(&conversation_view, move |this, conversation_view, cx| {
                if conversation_view.read(cx).root_thread(cx).is_some() {
                    this.observe_retained_thread(thread_id, conversation_view, cx);
                }
            })
        };
        self.retained_thread_subscriptions
            .insert(thread_id, subscription);
    }

    fn remove_retained_thread(&mut self, thread_id: &ThreadId) -> Option<Entity<ConversationView>> {
        self.retained_thread_subscriptions.remove(thread_id);
        self.retained_threads.remove(thread_id)
    }

    fn cleanup_retained_threads(&mut self, cx: &App) {
        let mut potential_removals = self
            .retained_threads
            .iter()
            .filter(|(_id, view)| {
                let view = view.read(cx);
                if view.as_connected().is_some_and(|state| state.closing)
                    || view.has_pending_selections()
                    || view.has_saved_input()
                    || view.has_local_draft(cx)
                {
                    return false;
                }
                let Some(thread_view) = view.root_thread_view() else {
                    return true;
                };
                let thread = thread_view.read(cx).thread.read(cx);
                thread.connection().supports_load_session() && thread.is_idle_for_retention()
            })
            .collect::<Vec<_>>();

        let max_idle = AgentSettings::get_global(cx).max_idle_retained_threads;

        potential_removals.sort_unstable_by_key(|(_, view)| view.read(cx).updated_at(cx));
        let n = potential_removals.len().saturating_sub(max_idle);
        let to_remove = potential_removals
            .into_iter()
            .map(|(id, _)| *id)
            .take(n)
            .collect::<Vec<_>>();
        for id in to_remove {
            self.remove_retained_thread(&id);
        }
    }

    pub(crate) fn active_native_agent_thread(&self, cx: &App) -> Option<Entity<agent::Thread>> {
        match &self.base_view {
            BaseView::AgentThread { conversation_view } => {
                conversation_view.read(cx).as_native_thread(cx)
            }
            _ => None,
        }
    }

    fn set_base_view(
        &mut self,
        new_view: BaseView,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_terminal_spawn = None;
        let old_view = std::mem::replace(&mut self.base_view, new_view);
        if let BaseView::AgentThread { conversation_view } = &old_view
            && let Some(view) = conversation_view.read(cx).active_thread().cloned()
        {
            view.update(cx, |view, cx| view.set_transcript_hidden(true, cx));
        }
        self.retain_running_thread(old_view, cx);

        if let BaseView::AgentThread { conversation_view } = &self.base_view {
            let conversation_view = conversation_view.read(cx);
            let thread_agent = conversation_view.agent_key().clone();
            if let Some(view) = conversation_view.active_thread().cloned() {
                view.update(cx, |view, cx| view.set_transcript_hidden(false, cx));
            }
            if self.selected_agent != thread_agent {
                self.selected_agent = thread_agent;
                self.serialize(cx);
            }
        } else if let BaseView::Terminal { terminal_id } = &self.base_view
            && let Some(provider) = self
                .terminals
                .get(terminal_id)
                .and_then(|terminal| terminal.provider)
        {
            self.selected_agent = Agent::NativeRuntime(provider);
            self.terminal_preferences.insert(provider);
            self.last_created_entry_kind = AgentPanelEntryKind::Thread;
        }

        self.refresh_base_view_subscriptions(window, cx);

        if focus {
            self.activation_focus_handle(cx).focus(window, cx);
        }
        cx.emit(AgentPanelEvent::ActiveViewChanged);
    }

    fn refresh_base_view_subscriptions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._base_view_observation = match &self.base_view {
            BaseView::AgentThread { conversation_view } => {
                self._thread_view_subscription =
                    Self::subscribe_to_active_thread_view(conversation_view, window, cx);
                let focus_handle = conversation_view.focus_handle(cx);
                self._active_thread_focus_subscription =
                    Some(cx.on_focus_in(&focus_handle, window, |_this, _window, cx| {
                        cx.emit(AgentPanelEvent::ActiveViewFocused);
                        cx.notify();
                    }));
                let cv = conversation_view.clone();
                self.observe_active_draft_for_empty_editor(&cv, cx);
                Some(cx.observe_in(&cv, window, |this, server_view, window, cx| {
                    this._thread_view_subscription =
                        Self::subscribe_to_active_thread_view(&server_view, window, cx);
                    this.observe_active_draft_for_empty_editor(&server_view, cx);
                    cx.emit(AgentPanelEvent::ActiveViewChanged);
                    this.serialize(cx);
                    cx.notify();
                }))
            }
            BaseView::Terminal { terminal_id } => {
                self._thread_view_subscription = None;
                if let Some(terminal) = self.terminals.get(terminal_id) {
                    let terminal_id = *terminal_id;
                    let focus_handle = terminal.view.focus_handle(cx);
                    self._active_thread_focus_subscription =
                        Some(
                            cx.on_focus_in(&focus_handle, window, move |this, _window, cx| {
                                if let Some(terminal) = this.terminals.get_mut(&terminal_id) {
                                    terminal.has_notification = false;
                                }
                                cx.emit(AgentPanelEvent::ActiveViewFocused);
                                cx.notify();
                            }),
                        );
                } else {
                    self._active_thread_focus_subscription = None;
                }
                None
            }
            BaseView::Uninitialized => {
                self._thread_view_subscription = None;
                self._active_thread_focus_subscription = None;
                None
            }
        };
        self.serialize(cx);
    }

    fn visible_surface(&self) -> VisibleSurface<'_> {
        match &self.base_view {
            BaseView::Uninitialized => VisibleSurface::Uninitialized,
            BaseView::AgentThread { conversation_view } => {
                VisibleSurface::AgentThread(conversation_view)
            }
            BaseView::Terminal { terminal_id } => self
                .terminals
                .get(terminal_id)
                .map(|terminal| VisibleSurface::Terminal(&terminal.view))
                .unwrap_or(VisibleSurface::Uninitialized),
        }
    }

    fn visible_font_size(&self) -> WhichFontSize {
        self.base_view.which_font_size_used()
    }

    fn subscribe_to_active_thread_view(
        server_view: &Entity<ConversationView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Subscription> {
        server_view.read(cx).root_thread_view().map(|tv| {
            cx.subscribe_in(
                &tv,
                window,
                |this, _view, event: &AcpThreadViewEvent, _window, cx| match event {
                    AcpThreadViewEvent::Interacted => {
                        let Some(thread_id) = this.active_thread_id(cx) else {
                            return;
                        };
                        // If the draft was the active thread, it has now been
                        // promoted to a real thread. Clear the ephemeral
                        // pointer; the ConversationView itself stays put as
                        // the active base view.
                        if this
                            .draft_thread
                            .as_ref()
                            .is_some_and(|draft| draft.read(cx).thread_id == thread_id)
                        {
                            this.draft_thread = None;
                            this._draft_editor_observation = None;
                        }
                        this.remove_retained_thread(&thread_id);
                        cx.emit(AgentPanelEvent::ThreadInteracted { thread_id });
                    }
                },
            )
        })
    }

    fn migrate_agent_server_from_extensions(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        self.project.update(cx, |project, cx| {
            project.agent_server_store().update(cx, |store, cx| {
                store.migrate_agent_server_from_extensions(id, project.fs().clone(), cx);
            });
        });
    }

    pub fn new_agent_thread_with_external_source_prompt(
        &mut self,
        external_source_prompt: Option<ExternalSourcePrompt>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.external_thread(
            None,
            None,
            None,
            None,
            external_source_prompt.map(AgentInitialContent::from),
            true,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
    }

    pub fn load_agent_thread(
        &mut self,
        agent: Agent,
        thread_id: ThreadId,
        work_dirs: Option<PathList>,
        title: Option<SharedString>,
        focus: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let stored = ThreadMetadataStore::try_global(cx)
            .and_then(|store| store.read(cx).entry(thread_id).cloned());
        if agent.id() == *agent::ZED_AGENT_ID {
            if let Some(metadata) = stored.filter(|entry| entry.agent_id == *agent::ZED_AGENT_ID) {
                self.read_legacy_history(metadata, window, cx);
            } else {
                Self::show_deferred_toast(
                    &self.workspace,
                    ui::t("No matching local history was found for this project."),
                    cx,
                );
            }
            return;
        }
        if let Some(store) = ThreadMetadataStore::try_global(cx) {
            if let Some(metadata) = stored.as_ref()
                && (metadata.agent_id != agent.id()
                    || (matches!(agent, Agent::NativeRuntime(_))
                        && !self.metadata_matches_project(metadata, cx)))
            {
                Self::show_deferred_toast(
                    &self.workspace,
                    ui::t("This thread belongs to another runtime."),
                    cx,
                );
                return;
            }
            store.update(cx, |store, cx| {
                store.unarchive(thread_id, cx);
            });
        }

        // Check if the active view already holds this thread.
        if let BaseView::AgentThread { conversation_view } = &self.base_view {
            if conversation_view.read(cx).thread_id == thread_id {
                cx.emit(AgentPanelEvent::ActiveViewChanged);
                return;
            }
        }

        // Check if the thread is already in memory — either as the
        // ephemeral draft pointer or in retained_threads. Either way we
        // can just reactivate without touching storage.
        if let Some(draft) = self.draft_thread.clone()
            && draft.read(cx).thread_id == thread_id
        {
            self.set_base_view(
                BaseView::AgentThread {
                    conversation_view: draft,
                },
                focus,
                window,
                cx,
            );
            return;
        }
        if let Some(conversation_view) = self.remove_retained_thread(&thread_id) {
            self.try_make_empty_draft_ephemeral(conversation_view.clone(), cx);
            self.set_base_view(
                BaseView::AgentThread { conversation_view },
                focus,
                window,
                cx,
            );
            return;
        }

        // Not in memory. Build a fresh ConversationView. For drafts we
        // also seed the message editor with any prompt text the user had
        // typed before closing the window (persisted in the scoped kvp
        // draft-prompt store).
        let saved = ThreadMetadataStore::try_global(cx).and_then(|store| {
            store
                .read(cx)
                .entry(thread_id)
                .map(|metadata| (metadata.is_draft(), metadata.title.clone()))
        });
        if saved.is_none() && matches!(agent, Agent::NativeRuntime(_)) {
            Self::show_deferred_toast(
                &self.workspace,
                ui::t("The agent could not restore this session. Retry or start a new thread."),
                cx,
            );
            return;
        }
        let (is_draft, saved_title) = saved.unwrap_or((false, None));
        // Callers such as thread mentions pass a title captured when they were
        // created, which can be stale or the default title. Restoring that on
        // load would overwrite the title this thread last showed.
        let title = saved_title.or(title);
        let initial_content = is_draft
            .then(|| crate::draft_prompt_store::read(thread_id, cx))
            .flatten()
            .map(|blocks| AgentInitialContent::ContentBlock {
                blocks,
                auto_submit: false,
            });

        self.external_thread(
            Some(agent),
            Some(thread_id),
            work_dirs,
            title,
            initial_content,
            focus,
            source,
            window,
            cx,
        );
    }

    pub(crate) fn create_agent_thread_with_server(
        &mut self,
        agent: Agent,
        server_override: Option<Rc<dyn AgentServer>>,
        resume_thread_id: Option<ThreadId>,
        work_dirs: Option<PathList>,
        title: Option<SharedString>,
        initial_content: Option<AgentInitialContent>,
        model_override: Option<String>,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AgentThread {
        let resume_session_id = resume_thread_id.and_then(|tid| {
            ThreadMetadataStore::try_global(cx)
                .and_then(|store| store.read(cx).entry(tid).and_then(|m| m.session_id.clone()))
        });
        self.create_agent_thread_inner(
            agent,
            server_override,
            resume_thread_id,
            resume_session_id,
            work_dirs,
            title,
            initial_content,
            model_override,
            source,
            window,
            cx,
        )
    }

    /// Legacy entry that resumes a thread by raw ACP session id when no
    /// local [`ThreadMetadata`] row exists yet (share-link imports and
    /// clipboard imports).
    ///
    /// TODO(legacy-session-id): migrate remaining callers (share-link
    /// handler, clipboard import) to mint a [`ThreadId`] + seed metadata
    /// so they can route through [`create_agent_thread_with_server`] and
    /// this entry can be deleted.
    fn create_agent_thread_with_server_for_external_session(
        &mut self,
        agent: Agent,
        server_override: Option<Rc<dyn AgentServer>>,
        resume_session_id: acp_v2::SessionId,
        work_dirs: Option<PathList>,
        title: Option<SharedString>,
        initial_content: Option<AgentInitialContent>,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AgentThread {
        self.create_agent_thread_inner(
            agent,
            server_override,
            None,
            Some(resume_session_id),
            work_dirs,
            title,
            initial_content,
            None,
            source,
            window,
            cx,
        )
    }

    fn create_agent_thread_inner(
        &mut self,
        agent: Agent,
        server_override: Option<Rc<dyn AgentServer>>,
        resume_thread_id: Option<ThreadId>,
        resume_session_id: Option<acp_v2::SessionId>,
        work_dirs: Option<PathList>,
        title: Option<SharedString>,
        initial_content: Option<AgentInitialContent>,
        model_override: Option<String>,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AgentThread {
        let thread_id = resume_thread_id.unwrap_or_else(ThreadId::new);
        let workspace = self.workspace.clone();
        let project = self.project.clone();

        if source != AgentThreadSource::AgentWorkspace
            && source != AgentThreadSource::Handoff
            && resume_thread_id.is_none()
            && resume_session_id.is_none()
            && self.should_restore_agent(&agent, cx)
        {
            self.set_selected_agent_and_persist(agent.clone(), cx);
        }

        let server = server_override
            .unwrap_or_else(|| agent.server(self.fs.clone(), self.thread_store.clone()));
        let thread_store = server
            .clone()
            .downcast::<agent::NativeAgentServer>()
            .is_some()
            .then(|| self.thread_store.clone());

        let connection_store = self.connection_store.clone();

        let conversation_view = cx.new(|cx| {
            crate::ConversationView::new(
                server,
                connection_store,
                agent,
                resume_session_id,
                Some(thread_id),
                work_dirs,
                title,
                initial_content,
                workspace.clone(),
                project,
                thread_store,
                source,
                window,
                cx,
            )
        });

        self.track_local_editor(&conversation_view, cx);
        cx.observe_in(
            &conversation_view,
            window,
            |this, server_view, window, cx| {
                this.track_local_editor(&server_view, cx);
                let is_active = this
                    .active_conversation_view()
                    .is_some_and(|active| active.entity_id() == server_view.entity_id());
                if is_active {
                    cx.emit(AgentPanelEvent::ActiveViewChanged);
                    this.serialize(cx);
                } else {
                    cx.emit(AgentPanelEvent::EntryChanged);
                }
                this.ensure_sibling_host_installed(&server_view, window, cx);
                cx.notify();
            },
        )
        .detach();

        // Try installing the host eagerly as well, in case the connection is
        // already established by the time the observe fires.
        self.ensure_sibling_host_installed(&conversation_view, window, cx);

        if let Some(model) = model_override {
            // The native thread is constructed asynchronously after the
            // connection establishes. Wait for the first `RootThreadUpdated`
            // event that yields a native thread, then apply the override once.
            let applied = Cell::new(false);
            cx.subscribe(
                &conversation_view,
                move |_this, view, _event: &RootThreadUpdated, cx| {
                    if applied.get() {
                        return;
                    }
                    let Some(native_thread) = view.read(cx).as_native_thread(cx) else {
                        return;
                    };
                    apply_native_model_override(&native_thread, &model, cx);
                    applied.set(true);
                },
            )
            .detach();
        }

        AgentThread { conversation_view }
    }

    fn ensure_sibling_host_installed(
        &self,
        conversation_view: &Entity<ConversationView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !cx.has_flag::<CreateThreadToolFeatureFlag>() {
            return;
        }
        let Some(native_connection) = conversation_view.read(cx).as_native_connection(cx) else {
            return;
        };
        let host = Rc::new(AgentPanelSiblingHost::new(
            cx.weak_entity(),
            window.window_handle(),
        )) as Rc<dyn agent::SiblingThreadHost>;
        native_connection.0.update(cx, |native_agent, _cx| {
            native_agent.set_sibling_thread_host(host);
        });
    }

    fn active_thread_has_messages(&self, cx: &App) -> bool {
        self.active_agent_thread(cx)
            .is_some_and(|thread| !thread.read(cx).entries().is_empty())
    }

    /// Whether the active view is in the **ephemeral** new-draft slot
    pub fn active_view_is_new_draft(&self, cx: &App) -> bool {
        self.ephemeral_draft_thread_id(cx)
            .is_some_and(|id| self.active_thread_id(cx) == Some(id))
    }

    pub fn active_thread_is_draft(&self, cx: &App) -> bool {
        self.active_conversation_view().is_some_and(|view| {
            let view = view.read(cx);
            view.local_draft_editor().is_some()
                || view
                    .root_thread(cx)
                    .is_some_and(|thread| thread.read(cx).is_draft_thread())
        })
    }
}

/// Apply a `provider/model-id` model override to a freshly-created native thread.
/// Best-effort: logs an error and leaves the default model in place if the
/// string can't be parsed or the model isn't registered.
pub(crate) fn apply_native_model_override(
    thread: &Entity<agent::Thread>,
    model_id: &str,
    cx: &mut App,
) {
    let Some(selected) = parse_provider_slash_model(model_id) else {
        log::warn!(
            "create_thread: could not parse model override {model_id:?}; expected `provider/model-id`"
        );
        return;
    };
    let model = LanguageModelRegistry::global(cx)
        .update(cx, |registry, cx| registry.select_model(&selected, cx));
    let Some(model) = model else {
        log::warn!(
            "create_thread: no model registered for {model_id:?}; using thread's default model"
        );
        return;
    };
    thread.update(cx, |thread, cx| {
        thread.set_model(model, cx);
    });
}

fn parse_provider_slash_model(input: &str) -> Option<language_model::SelectedModel> {
    let (provider, model) = input.split_once('/')?;
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    Some(language_model::SelectedModel {
        provider: language_model::LanguageModelProviderId::from(provider.to_string()),
        model: language_model::LanguageModelId::from(model.to_string()),
    })
}

/// Bridges agent-side `SiblingThreadHost` calls to `AgentPanel`. Constructed
/// and installed on a `NativeAgent` by the agent panel when a native-agent
/// thread is created.
pub(crate) struct AgentPanelSiblingHost {
    panel: WeakEntity<AgentPanel>,
    window: gpui::AnyWindowHandle,
}

impl AgentPanelSiblingHost {
    pub(crate) fn new(panel: WeakEntity<AgentPanel>, window: gpui::AnyWindowHandle) -> Self {
        Self { panel, window }
    }

    fn target(panel: &AgentPanel, id: Option<&str>, cx: &App) -> Result<Agent> {
        let agent = id
            .map(|id| Agent::from(AgentId::new(id.to_owned())))
            .unwrap_or_else(|| panel.selected_agent(cx));
        let project = panel.project.read(cx);
        let available = match &agent {
            Agent::NativeAgent => false,
            Agent::NativeRuntime(_) => native_runtime_available(project, cx),
            Agent::Custom { id } => {
                !project.is_via_collab()
                    && NativeProvider::from_id(id).is_none()
                    && project
                        .agent_server_store()
                        .read(cx)
                        .external_agents()
                        .any(|candidate| candidate == id)
            }
            #[cfg(any(test, feature = "test-support"))]
            Agent::Stub => true,
        };
        anyhow::ensure!(
            available,
            "Unavailable agent id {:?}. Call `list_agents_and_models` to see the agents available for `create_thread`.",
            agent.id()
        );
        Ok(agent)
    }
}

impl agent::SiblingThreadHost for AgentPanelSiblingHost {
    fn create_sibling_thread(
        &self,
        request: agent::SiblingThreadRequest,
        cx: &mut gpui::AsyncApp,
    ) -> Task<Result<agent::SiblingThreadInfo>> {
        let panel = self.panel.clone();
        let window = self.window;
        cx.spawn(async move |cx| {
            // Resolve unspecified agents once so a worktree opening in another
            // panel cannot replace the user's choice with its own default.
            let agent_choice = panel.read_with(cx, |panel, cx| {
                Self::target(panel, request.agent_id.as_deref(), cx)
            })??;
            anyhow::ensure!(
                request.model.is_none(),
                "Select the model in the handoff draft"
            );
            anyhow::ensure!(
                request.prompt.len() <= HANDOFF_TEXT_LIMIT,
                ui::t("This draft is too large to hand off. Shorten it to 16 KiB or less.")
            );
            crate::message_editor::context::check_text(&request.prompt)?;

            let initial_content = AgentInitialContent::ContentBlock {
                blocks: vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    request.prompt.clone(),
                ))],
                auto_submit: false,
            };

            let title: SharedString = request.title.clone();
            // If the caller asked for a fresh worktree, open a new workspace
            // backed by a linked git worktree of each git repo in the parent
            // project — the same flow the user gets when they pick "Create
            // worktree" from the worktree picker. The sibling thread is then
            // created inside the new workspace's agent panel, so it lives
            // alongside any threads the user would create there manually.
            let mut worktree_warning: Option<String> = None;
            let target_panel = if request.use_new_worktree {
                let workspace = panel.read_with(cx, |panel, _cx| panel.workspace.clone())?;
                let workspace = workspace
                    .upgrade()
                    .ok_or_else(|| anyhow!("Source workspace is no longer available"))?;
                // The branch target follows the existing UI semantics: when
                // `base_ref` is set, treat it as the ref to base off of
                // (resolved like `git switch --detach <ref>`); otherwise base
                // off the current HEAD. Either way the new worktrees are in
                // detached HEAD state — the agent can attach to a branch via
                // git afterwards.
                let branch_target = match request.base_ref.as_ref() {
                    Some(ref_name) => zed_actions::NewWorktreeBranchTarget::ExistingBranch {
                        name: ref_name.clone(),
                    },
                    None => zed_actions::NewWorktreeBranchTarget::CurrentBranch,
                };
                let action = zed_actions::CreateWorktree {
                    worktree_name: request.worktree_name.clone(),
                    branch_target,
                };
                let creation = window.update(cx, |_root, window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        git_ui_core::worktree_service::create_worktree_workspace(
                            workspace, &action, window, None, cx,
                        )
                    })
                })?;
                let created = creation
                    .await
                    .context("failed to create worktree workspace")?;
                // The creation flow tells us when the project had multiple
                // worktrees of the same underlying repo, which it consolidates
                // into one new worktree — flag it so the calling agent knows
                // the result may not reflect every source worktree's state.
                if created.consolidated_worktrees {
                    worktree_warning = Some(
                        "The project contained multiple worktrees backed by the same git \
                         repository, so they were consolidated into a single new worktree. \
                         The new thread's worktree is based on one of them and may not \
                         reflect the exact state of the others."
                            .to_string(),
                    );
                }
                // Locate the agent panel on the new workspace. We rely on
                // the panel having registered by the time
                // `create_worktree_workspace` returns — `open_worktree_workspace`
                // explicitly awaits `take_panels_task` and the initial scan.
                created
                    .workspace
                    .read_with(cx, |workspace, cx| workspace.panel::<AgentPanel>(cx))
                    .ok_or_else(|| anyhow!("new workspace did not register an agent panel"))?
                    .downgrade()
            } else {
                panel.clone()
            };
            // Both the source panel and any newly-opened worktree workspace
            // live in the same OS window (the new workspace is a tab on the
            // existing MultiWorkspace), so the original window handle is
            // still the right context for the `create_thread_with_options`
            // call regardless of which panel ends up the target.
            let target_window = window;

            // We deliberately don't wait for the new thread's session to
            // become available here: there are currently no agent tools that
            // operate on sibling threads by session ID, so requiring one would
            // just introduce a race for no benefit.
            let resolved_agent_id = target_window.update(cx, |_root, window, cx| {
                target_panel.update(cx, |panel, cx| -> Result<AgentId> {
                    let resolved = Self::target(panel, Some(agent_choice.id().as_ref()), cx)?;
                    panel.external_thread(
                        Some(resolved.clone()),
                        None,
                        None,
                        Some(title.clone()),
                        Some(initial_content),
                        true,
                        AgentThreadSource::Handoff,
                        window,
                        cx,
                    );
                    Ok(resolved.id())
                })
            })???;

            let note = "An editable handoff draft was opened. The user must review and send it.";
            worktree_warning = Some(
                worktree_warning
                    .map_or_else(|| note.to_owned(), |warning| format!("{warning} {note}")),
            );

            Ok(agent::SiblingThreadInfo {
                title,
                agent_id: resolved_agent_id.0.to_string(),
                model: request.model,
                warning: worktree_warning,
            })
        })
    }

    fn list_available_agents(&self, cx: &mut App) -> Result<agent::AvailableAgents> {
        let panel = self
            .panel
            .upgrade()
            .ok_or_else(|| anyhow!("Agent panel is no longer available"))?;

        let mut agents = Vec::new();

        let project = panel.read(cx).project.clone();
        if native_runtime_available(project.read(cx), cx) {
            agents.extend(
                NativeProvider::ALL
                    .into_iter()
                    .map(|provider| agent::AvailableAgent {
                        id: provider.id().to_string(),
                        name: provider.brand().into(),
                        is_native: false,
                        models: Vec::new(),
                    }),
            );
        }
        let agent_server_store = project.read(cx).agent_server_store().clone();
        let store = agent_server_store.read(cx);
        for agent_id in store.external_agents().filter(|id| {
            !project.read(cx).is_via_collab()
                && NativeProvider::from_id(id).is_none()
                && **id != *agent::ZED_AGENT_ID
        }) {
            let display = store
                .agent_display_name(agent_id)
                .unwrap_or_else(|| agent_id.0.clone());
            agents.push(agent::AvailableAgent {
                id: agent_id.0.to_string(),
                name: display,
                is_native: false,
                // External agents pick their own models dynamically; we don't
                // try to enumerate them ahead of time.
                models: Vec::new(),
            });
        }

        Ok(agent::AvailableAgents { agents })
    }
}

impl Focusable for AgentPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn agent_panel_dock_position(cx: &App) -> DockPosition {
    AgentSettings::get_global(cx).dock.into()
}

pub enum AgentPanelEvent {
    ActiveViewChanged,
    ActiveViewFocused,
    EntryChanged,
    TerminalCloseRequested { metadata: TerminalThreadMetadata },
    ThreadInteracted { thread_id: ThreadId },
}

impl EventEmitter<PanelEvent> for AgentPanel {}
impl EventEmitter<AgentPanelEvent> for AgentPanel {}

impl Panel for AgentPanel {
    fn persistent_name() -> &'static str {
        "AgentPanel"
    }

    fn panel_key() -> &'static str {
        AGENT_PANEL_KEY
    }

    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        match self.visible_surface() {
            VisibleSurface::Uninitialized => self.focus_handle.clone(),
            VisibleSurface::AgentThread(conversation_view) => {
                conversation_view.read(cx).activation_focus_handle(cx)
            }
            VisibleSurface::Terminal(terminal_view) => terminal_view.focus_handle(cx),
        }
    }

    fn position(&self, _window: &Window, cx: &App) -> DockPosition {
        agent_panel_dock_position(cx)
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        position != DockPosition::Bottom
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        let side = match position {
            DockPosition::Left => "left",
            DockPosition::Right | DockPosition::Bottom => "right",
        };
        telemetry::event!("Agent Panel Side Changed", side = side);
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            settings
                .agent
                .get_or_insert_default()
                .set_dock(position.into());
        });
    }

    fn default_size(&self, window: &Window, cx: &App) -> Pixels {
        let settings = AgentSettings::get_global(cx);
        match self.position(window, cx) {
            DockPosition::Left | DockPosition::Right => settings.default_width,
            DockPosition::Bottom => settings.default_height,
        }
    }

    fn min_size(&self, window: &Window, cx: &App) -> Option<Pixels> {
        match self.position(window, cx) {
            DockPosition::Left | DockPosition::Right => Some(MIN_PANEL_WIDTH),
            DockPosition::Bottom => None,
        }
    }

    fn supports_flexible_size(&self) -> bool {
        true
    }

    fn has_flexible_size(&self, _window: &Window, cx: &App) -> bool {
        AgentSettings::get_global(cx).flexible
    }

    fn set_flexible_size(&mut self, flexible: bool, _window: &mut Window, cx: &mut Context<Self>) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            settings
                .agent
                .get_or_insert_default()
                .set_flexible_size(flexible);
        });
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.is_active = active;
        if active && !self.agent_workspace_active && !self.showing_history {
            self.ensure_thread_initialized(window, cx);
        } else if !active && self.showing_history {
            let workspace = self.workspace.clone();
            window.defer(cx, move |window, cx| {
                if let Some(workspace) = workspace.upgrade()
                    && !workspace.read(cx).is_agent_mode()
                    && !Self::is_visible(&workspace, cx)
                    && let Some(multi) = window.root::<MultiWorkspace>().flatten()
                    && multi.read(cx).workspace() == &workspace
                    && multi.read(cx).sidebar_open()
                {
                    multi.update(cx, |multi, cx| multi.close_sidebar(window, cx));
                }
            });
        }
    }

    fn set_agent_workspace_active(
        &mut self,
        active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.agent_workspace_active = active;
        if active {
            self.ensure_agent_workspace_draft(window, cx);
        }
        cx.notify();
    }

    fn remote_id() -> Option<proto::PanelId> {
        Some(proto::PanelId::AssistantPanel)
    }

    fn icon(&self, _window: &Window, cx: &App) -> Option<IconName> {
        (self.enabled(cx) && AgentSettings::get_global(cx).button)
            .then_some(IconName::LumaAssistant)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some(ui::t("Agent Panel"))
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn activation_priority(&self) -> u32 {
        0
    }

    fn enabled(&self, cx: &App) -> bool {
        AgentSettings::get_global(cx).enabled(cx)
    }

    fn hide_button_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        Some(workspace::HideStatusItem::new(|settings| {
            settings.agent.get_or_insert_default().button = Some(false);
        }))
    }

    fn is_zoomed(&self, _window: &Window, _cx: &App) -> bool {
        self.zoomed
    }

    fn set_zoomed(&mut self, zoomed: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.zoomed = zoomed;
        cx.notify();
    }
}

impl AgentPanel {
    fn sync_thread_history(
        &mut self,
        multi: Entity<MultiWorkspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let multi = multi.read(cx);
        let workspace = multi.workspace();
        let open = multi.sidebar_open();
        let showing = open
            && multi.sidebar().is_some()
            && !self.agent_workspace_active
            && workspace.entity_id() == self.workspace.entity_id();
        if showing == self.showing_history {
            return;
        }
        self.showing_history = showing;
        cx.notify();
        if showing {
            // Opening the dock activates this panel. Mark history visible first so
            // browsing saved threads cannot start a new draft or terminal.
            let workspace = self.workspace.clone();
            window.defer(cx, move |window, cx| {
                if let Some(workspace) = workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        workspace.reveal_panel::<Self>(window, cx);
                    });
                }
            });
        } else if self.is_active && !self.agent_workspace_active && !open {
            self.ensure_thread_initialized(window, cx);
            if self.focus_handle.is_focused(window) {
                self.activation_focus_handle(cx).focus(window, cx);
            }
        }
    }

    fn ensure_agent_workspace_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.base_view, BaseView::Uninitialized)
            && self.pending_terminal_spawn.is_none()
        {
            let focus = self.focus_handle.is_focused(window);
            self.activate_draft(focus, AgentThreadSource::AgentWorkspace, window, cx);
        }
    }

    fn ensure_thread_initialized(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.base_view, BaseView::Uninitialized) {
            if self.pending_terminal_spawn.is_some() {
                return;
            }
            if self.should_create_terminal_for_new_entry(cx) {
                let terminal_id = TerminalId::new();
                self.pending_terminal_spawn = Some(terminal_id);
                cx.defer_in(window, move |this, window, cx| {
                    if matches!(this.base_view, BaseView::Uninitialized)
                        && this.pending_terminal_spawn == Some(terminal_id)
                        && this.should_create_terminal_for_new_entry(cx)
                    {
                        this.create_initial_terminal(
                            terminal_id,
                            AgentThreadSource::AgentPanel,
                            window,
                            cx,
                        );
                    } else if this.pending_terminal_spawn == Some(terminal_id) {
                        this.pending_terminal_spawn = None;
                    }
                });
            } else {
                self.activate_default_draft(window, cx);
            }
        }
    }

    fn activate_default_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_draft(false, AgentThreadSource::AgentWorkspace, window, cx);
    }

    fn create_initial_terminal(
        &mut self,
        terminal_id: TerminalId,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.supports_terminal(cx) {
            if self.pending_terminal_spawn == Some(terminal_id) {
                self.pending_terminal_spawn = None;
            }
            return;
        }
        let working_directory = self.terminal_working_directory(None, cx);
        self.spawn_initial_terminal(terminal_id, working_directory, source, window, cx);
    }

    #[cfg(not(test))]
    fn spawn_initial_terminal(
        &mut self,
        terminal_id: TerminalId,
        working_directory: Option<PathBuf>,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.spawn_terminal(
            terminal_id,
            working_directory,
            None,
            None,
            None,
            true,
            false,
            true,
            source,
            window,
            cx,
        );
    }

    #[cfg(test)]
    fn spawn_initial_terminal(
        &mut self,
        terminal_id: TerminalId,
        working_directory: Option<PathBuf>,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = self.insert_display_only_terminal(
            terminal_id,
            None,
            working_directory,
            None,
            None,
            None,
            true,
            false,
            true,
            source,
            window,
            cx,
        ) {
            log::error!("failed to spawn test agent panel terminal: {error:#}");
            if self.pending_terminal_spawn == Some(terminal_id) {
                self.pending_terminal_spawn = None;
                cx.notify();
            }
        }
    }

    fn destination_has_meaningful_state(&self, cx: &App) -> bool {
        if !self.retained_threads.is_empty() || !self.terminals.is_empty() {
            return true;
        }

        match &self.base_view {
            BaseView::Uninitialized => false,
            BaseView::Terminal { .. } => true,
            BaseView::AgentThread { conversation_view } => {
                if conversation_view.read(cx).has_local_draft(cx) {
                    return true;
                }
                let has_entries = conversation_view
                    .read(cx)
                    .root_thread_view()
                    .is_some_and(|tv| !tv.read(cx).thread.read(cx).entries().is_empty());
                if has_entries {
                    return true;
                }

                conversation_view
                    .read(cx)
                    .root_thread_view()
                    .is_some_and(|thread_view| {
                        let thread_view = thread_view.read(cx);
                        thread_view
                            .thread
                            .read(cx)
                            .draft_prompt()
                            .is_some_and(|draft| !draft.is_empty())
                            || !thread_view
                                .message_editor
                                .read(cx)
                                .text(cx)
                                .trim()
                                .is_empty()
                    })
            }
        }
    }

    fn active_initial_content(&self, cx: &App) -> Option<AgentInitialContent> {
        if let Some(view) = self.active_conversation_view()
            && let Some(editor) = view.read(cx).local_draft_editor()
            && !editor.read(cx).is_empty(cx)
        {
            return Some(AgentInitialContent::ContentBlock {
                blocks: crate::message_editor::MessageEditor::without_editor_context(
                    &editor.read(cx).draft_content_blocks_snapshot(cx),
                ),
                auto_submit: false,
            });
        }
        let thread_view = self.active_thread_view(cx)?;
        let thread_view = thread_view.read(cx);
        let saved = thread_view
            .thread
            .read(cx)
            .draft_prompt()
            .map(|blocks| blocks.to_vec())
            .filter(|blocks| !blocks.is_empty());
        let blocks = saved.unwrap_or_else(|| {
            thread_view
                .message_editor
                .read(cx)
                .draft_content_blocks_snapshot(cx)
        });
        let blocks = crate::message_editor::MessageEditor::without_editor_context(&blocks);
        if blocks.is_empty() {
            return None;
        }
        Some(AgentInitialContent::ContentBlock {
            blocks,
            auto_submit: false,
        })
    }

    fn source_panel_initialization(
        source_workspace: &WeakEntity<Workspace>,
        cx: &App,
    ) -> Option<SourcePanelInitialization> {
        let source_workspace = source_workspace.upgrade()?;
        let source_panel = source_workspace.read(cx).panel::<AgentPanel>(cx)?;
        let source_panel = source_panel.read(cx);
        Some(SourcePanelInitialization {
            agent: source_panel.selected_agent(cx),
            initial_content: source_panel.active_initial_content(cx),
        })
    }

    pub fn initialize_from_source_workspace_if_needed(
        &mut self,
        source_workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.has_open_project(cx) {
            return false;
        }

        if self.destination_has_meaningful_state(cx) {
            return false;
        }

        let Some(initialization) = Self::source_panel_initialization(&source_workspace, cx) else {
            return false;
        };

        let mut initialized = false;
        if self.selected_agent != initialization.agent {
            self.selected_agent = initialization.agent.clone();
            self.serialize(cx);
            initialized = true;
        }

        if let Some(initial_content) = initialization.initial_content {
            let thread = self.create_agent_thread_with_server(
                initialization.agent,
                None,
                None,
                None,
                None,
                Some(initial_content),
                None,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
            self.draft_thread = Some(thread.conversation_view.clone());
            self.observe_draft_editor(&thread.conversation_view, cx);
            self.set_base_view(thread.into(), false, window, cx);
            true
        } else {
            if initialized
                && matches!(
                    &self.base_view,
                    BaseView::AgentThread { conversation_view }
                        if self.draft_thread.as_ref().is_some_and(|draft| {
                            draft.entity_id() == conversation_view.entity_id()
                        })
                )
            {
                self.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
            } else if initialized {
                cx.notify();
            }
            initialized
        }
    }

    fn is_title_editor_focused(&self, window: &Window, cx: &Context<Self>) -> bool {
        match self.visible_surface() {
            VisibleSurface::AgentThread(conversation_view) => conversation_view
                .read(cx)
                .root_thread_view()
                .is_some_and(|view| view.read(cx).title_editor.read(cx).is_focused(window)),
            VisibleSurface::Terminal(_) => self
                .active_terminal_id()
                .and_then(|id| self.terminals.get(&id))
                .and_then(|terminal| terminal.title_editor.as_ref())
                .is_some_and(|editor| editor.read(cx).is_focused(window)),
            _ => false,
        }
    }

    fn should_show_title_edit(&self, window: &Window, cx: &Context<Self>) -> bool {
        matches!(
            self.visible_surface(),
            VisibleSurface::AgentThread(_) | VisibleSurface::Terminal(_)
        ) && self.has_open_project(cx)
            && !self.is_title_editor_focused(window, cx)
    }

    pub fn set_thread_menu_builder(
        &mut self,
        builder: impl Fn(ThreadId, &mut Window, &mut App) -> Option<Entity<ContextMenu>> + 'static,
        cx: &mut Context<Self>,
    ) {
        self.thread_menu_builder = Some(Rc::new(builder));
        cx.notify();
    }

    fn render_title_view(&self, window: &mut Window, cx: &Context<Self>) -> AnyElement {
        let content = match self.visible_surface() {
            VisibleSurface::AgentThread(conversation_view) => {
                let server_view_ref = conversation_view.read(cx);
                let native_thread = server_view_ref.as_native_thread(cx);
                let is_generating_title = native_thread
                    .as_ref()
                    .is_some_and(|thread| thread.read(cx).is_generating_title());
                let title_generation_error = native_thread
                    .as_ref()
                    .and_then(|thread| thread.read(cx).title_generation_error());

                if let Some(title_editor) = server_view_ref
                    .root_thread_view()
                    .map(|r| r.read(cx).title_editor.clone())
                {
                    if is_generating_title {
                        Label::new(server_view_ref.title(cx))
                            .color(Color::Muted)
                            .truncate()
                            .with_animation(
                                "generating_title",
                                Animation::new(Duration::from_secs(2))
                                    .repeat()
                                    .with_easing(pulsating_between(0.4, 0.8)),
                                |label, delta| label.alpha(delta),
                            )
                            .into_any_element()
                    } else {
                        let editable_title = div()
                            .flex_1()
                            .on_action({
                                let conversation_view = conversation_view.downgrade();
                                move |_: &menu::Confirm, window, cx| {
                                    if let Some(conversation_view) = conversation_view.upgrade() {
                                        conversation_view
                                            .read(cx)
                                            .activation_focus_handle(cx)
                                            .focus(window, cx);
                                    }
                                }
                            })
                            .on_action({
                                let conversation_view = conversation_view.downgrade();
                                move |_: &editor::actions::Cancel, window, cx| {
                                    if let Some(conversation_view) = conversation_view.upgrade() {
                                        conversation_view
                                            .read(cx)
                                            .activation_focus_handle(cx)
                                            .focus(window, cx);
                                    }
                                }
                            })
                            .child(title_editor);

                        if let Some(title_generation_error) = title_generation_error {
                            h_flex()
                                .w_full()
                                .gap_1()
                                .child(editable_title)
                                .child(
                                    IconButton::new("retry-thread-title", IconName::XCircle)
                                        .icon_color(Color::Error)
                                        .icon_size(IconSize::Small)
                                        .tooltip(move |_window, cx| {
                                            Tooltip::with_meta(
                                                ui::t("Title generation failed. Click to retry."),
                                                None,
                                                title_generation_error.clone(),
                                                cx,
                                            )
                                        })
                                        .on_click({
                                            let conversation_view = conversation_view.clone();
                                            let workspace = self.workspace.clone();
                                            move |_event, _window, cx| {
                                                Self::handle_regenerate_thread_title(
                                                    conversation_view.clone(),
                                                    workspace.clone(),
                                                    cx,
                                                );
                                            }
                                        }),
                                )
                                .into_any_element()
                        } else {
                            editable_title.w_full().into_any_element()
                        }
                    }
                } else {
                    Label::new(conversation_view.read(cx).title(cx))
                        .color(Color::Muted)
                        .truncate()
                        .into_any_element()
                }
            }
            VisibleSurface::Terminal(_) => {
                if let Some((terminal_id, title_editor, title)) =
                    self.active_terminal_id().and_then(|terminal_id| {
                        self.terminals.get(&terminal_id).map(|terminal| {
                            (
                                terminal_id,
                                terminal.title_editor.clone(),
                                terminal.title(cx),
                            )
                        })
                    })
                {
                    if let Some(title_editor) = title_editor {
                        div()
                            .flex_1()
                            .on_action(cx.listener(move |this, _: &menu::Confirm, window, cx| {
                                this.stop_editing_terminal_title(terminal_id, true, window, cx);
                            }))
                            .on_action(cx.listener(
                                move |this, _: &editor::actions::Cancel, window, cx| {
                                    this.stop_editing_terminal_title(terminal_id, true, window, cx);
                                },
                            ))
                            .child(title_editor)
                            .into_any_element()
                    } else {
                        div()
                            .id("terminal-title")
                            .flex_1()
                            .cursor_text()
                            .overflow_x_scroll()
                            .child(Label::new(title).color(Color::Muted).single_line())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.edit_terminal_title(terminal_id, window, cx);
                            }))
                            .into_any_element()
                    }
                } else {
                    Label::new(ui::t("Terminal")).into_any_element()
                }
            }

            VisibleSurface::Uninitialized => {
                Label::new(ui::t("Agent")).truncate().into_any_element()
            }
        };

        if let VisibleSurface::AgentThread(view) = self.visible_surface()
            && let Some(builder) = self.thread_menu_builder.clone()
            && let Some(root) = view.read(cx).root_thread_view()
            && !self.is_title_editor_focused(window, cx)
            && ThreadMetadataStore::global(cx)
                .read(cx)
                .entry(view.read(cx).parent_id())
                .is_some_and(|entry| !entry.archived && !entry.is_draft())
        {
            let thread_id = view.read(cx).parent_id();
            let title: SharedString = root.read(cx).title_editor.read(cx).text(cx).into();
            let title_editor = root.read(cx).title_editor.clone();
            let title = if title.is_empty() {
                view.read(cx).title(cx)
            } else {
                title
            };
            let menu = PopoverMenu::new(("thread-title-menu", view.entity_id()))
                .trigger_with_tooltip(
                    IconButton::new("thread-title-menu-button", IconName::ChevronDown)
                        .aria_label(ui::t("Thread actions"))
                        .tab_index(0isize)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted),
                    Tooltip::text(ui::t("Thread actions")),
                )
                .anchor(Anchor::TopLeft)
                .menu(move |window, cx| builder(thread_id, window, cx));
            return h_flex()
                .min_w_0()
                .max_w_full()
                .child(
                    div()
                        .id("thread-title-label")
                        .min_w_0()
                        .cursor_text()
                        .tooltip(Tooltip::text(title.clone()))
                        .child(Label::new(title).truncate())
                        .on_click(cx.listener(move |_, _, window, cx| {
                            title_editor.focus_handle(cx).focus(window, cx);
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .flex_none()
                        .debug_selector(|| "thread-title-menu".into())
                        .child(menu),
                )
                .into_any_element();
        }

        let toolbar_bg = if self.agent_workspace_active {
            cx.theme().colors().editor_background
        } else {
            cx.theme().colors().tab_bar_background
        };
        let gradient_overlay = GradientFade::new(toolbar_bg, toolbar_bg, toolbar_bg)
            .width(px(64.0))
            .right(px(0.0))
            .gradient_stop(0.75);
        // The fade gradient renders as a visible patch on transparent windows
        // (the title already truncates).
        let opaque_window =
            cx.theme().window_background_appearance() == gpui::WindowBackgroundAppearance::Opaque;

        h_flex()
            .key_context("TitleEditor")
            .group("title_editor")
            .flex_grow_1()
            .w_full()
            .min_w_0()
            .max_w_full()
            .overflow_x_hidden()
            .child(content)
            .when(self.should_show_title_edit(window, cx), |this| {
                this.when(opaque_window, |this| this.child(gradient_overlay))
                    .child(
                        h_flex()
                            .visible_on_hover("title_editor")
                            .absolute()
                            .right_0()
                            .h_full()
                            .bg(toolbar_bg)
                            .child(
                                IconButton::new("edit_tile", IconName::Pencil)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text(ui::t("Edit Thread Title"))),
                            ),
                    )
            })
            .into_any()
    }

    fn show_no_thread_summary_model_toast(workspace: Entity<Workspace>, cx: &mut App) {
        workspace.update(cx, |workspace, cx| {
            let toast = StatusToast::new(
                ui::t("No model is configured for summarizing thread titles."),
                cx,
                |this, _cx| {
                    this.icon(
                        Icon::new(IconName::Warning)
                            .size(IconSize::Small)
                            .color(Color::Warning),
                    )
                    .dismiss_button(true)
                },
            );
            workspace.toggle_status_toast(toast, cx);
        });
    }

    fn handle_regenerate_thread_title(
        conversation_view: Entity<ConversationView>,
        workspace: WeakEntity<Workspace>,
        cx: &mut App,
    ) {
        match Self::regenerate_conversation_thread_title(conversation_view, cx) {
            ThreadTitleRegenerationResult::NoModel => {
                if let Some(workspace) = workspace.upgrade() {
                    Self::show_no_thread_summary_model_toast(workspace, cx);
                }
            }
            ThreadTitleRegenerationResult::NotOpen
            | ThreadTitleRegenerationResult::Started
            | ThreadTitleRegenerationResult::AlreadyGenerating => {}
        }
    }

    pub fn thread_has_pending_work_or_input(&self, thread_id: ThreadId, cx: &App) -> bool {
        self.conversation_view_for_id(&thread_id, cx)
            .is_some_and(|view| view.read(cx).has_pending_work_or_input(cx))
    }

    pub fn add_thread_continuation_actions(
        mut menu: ContextMenu,
        panel: WeakEntity<Self>,
        view: &Entity<ConversationView>,
        cx: &App,
    ) -> ContextMenu {
        let conversation = view.read(cx);
        let Some(root) = conversation.root_thread(cx) else {
            return menu;
        };
        let thread = root.read(cx);
        if !conversation.has_user_submitted_prompt(cx)
            || thread.status() != acp_thread::ThreadStatus::Idle
            || conversation.agent_key().is_native()
        {
            return menu;
        }
        let project = thread.project().read(cx);
        let roots = project.default_path_list(cx);
        if conversation
            .agent_key()
            .unavailable_reason(project, cx)
            .is_some()
            || thread
                .work_dirs()
                .is_some_and(|directories| *directories != roots)
        {
            return menu;
        }
        let can_handoff = native_runtime_available(project, cx);
        let can_fork = thread
            .connection()
            .supports_session_fork(thread.session_id());
        if can_handoff || can_fork {
            menu = menu.separator();
        }
        if can_handoff {
            let source = view.downgrade();
            menu = menu.submenu_with_icon(
                ui::t("Create handoff draft"),
                IconName::ArrowUpRight,
                move |menu, window, cx| Self::handoff_menu(menu, source.clone(), window, cx),
            );
        }
        if can_fork {
            let work_dirs = thread
                .work_dirs()
                .cloned()
                .unwrap_or_else(|| thread.project().read(cx).default_path_list(cx));
            let folders = work_dirs
                .ordered_paths()
                .map(|path| path.display().to_string())
                .join(" · ");
            let names = work_dirs
                .ordered_paths()
                .map(|path| {
                    path.file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy()
                })
                .join(", ");
            let cursor = thread.fork_cursor_at_end();
            let position = if cursor.is_some()
                || matches!(conversation.agent_key(), Agent::NativeRuntime(_))
            {
                ui::t("Fork from the end · {folder}")
            } else {
                ui::t("Agent chooses the fork point · {folder}")
            };
            let summary = position.replace("{folder}", &folders);
            let revision = panel
                .upgrade()
                .map(|panel| panel.read(cx).directory_generation);
            let original = root.downgrade();
            let entries = thread.entries().len();
            let thread_id = conversation.parent_id();
            let source = view.downgrade();
            menu = menu.item(
                ContextMenuEntry::new(position.replace("{folder}", &names))
                    .documentation_aside(ui::DocumentationSide::Left, move |_| {
                        div()
                            .p_2()
                            .max_w(px(300.))
                            .child(Label::new(summary.clone()).size(LabelSize::Small))
                            .into_any_element()
                    })
                    .icon(IconName::GitBranch)
                    .handler(move |window, cx| {
                        let Some(panel) = panel.upgrade() else { return };
                        if revision != Some(panel.read(cx).directory_generation)
                            || panel
                                .read(cx)
                                .conversation_view_for_id(&thread_id, cx)
                                .is_none_or(|view| {
                                    view.entity_id() != source.entity_id()
                                        || view.read(cx).root_thread(cx).is_none_or(|root| {
                                            let thread = root.read(cx);
                                            root.entity_id() != original.entity_id()
                                                || thread.entries().len() != entries
                                                || thread.fork_cursor_at_end() != cursor
                                                || !thread
                                                    .connection()
                                                    .supports_session_fork(thread.session_id())
                                        })
                                })
                        {
                            let workspace = panel.read(cx).workspace.clone();
                            Self::show_deferred_toast(
                                &workspace,
                                ui::t("The selected project or agent is no longer available."),
                                cx,
                            );
                            return;
                        }
                        if let Some(multi) = window.root::<MultiWorkspace>().flatten() {
                            let Some(workspace) = panel.read(cx).workspace.upgrade() else {
                                return;
                            };
                            if !multi
                                .read(cx)
                                .workspaces()
                                .any(|candidate| candidate == &workspace)
                            {
                                return;
                            }
                            if multi.read(cx).workspace() != &workspace {
                                multi.update(cx, |multi, cx| {
                                    multi.activate(workspace, None, window, cx)
                                });
                            }
                        }
                        panel.update(cx, |panel, cx| panel.fork_thread(thread_id, window, cx));
                    }),
            );
        }
        menu
    }

    pub(crate) fn branch_from_entry(
        &mut self,
        thread_id: ThreadId,
        original: Entity<AcpThread>,
        index: usize,
        draft: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = self.active_conversation_view() else {
            return;
        };
        let source = source.read(cx);
        let agent = source.agent_key().clone();
        let roots = self.project.read(cx).default_path_list(cx);
        if source.parent_id() != thread_id
            || source.root_thread(cx).as_ref() != Some(&original)
            || agent.is_native()
            || agent
                .unavailable_reason(self.project.read(cx), cx)
                .is_some()
            || original.read(cx).project() != &self.project
            || original
                .read(cx)
                .work_dirs()
                .is_some_and(|dirs| *dirs != roots)
            || ai_disabled(self.project.read(cx), cx)
        {
            return;
        }
        if let Some(text) = draft {
            if text.len() > HANDOFF_TEXT_LIMIT {
                Self::show_deferred_toast(
                    &self.workspace,
                    ui::t("This draft is too large to hand off. Shorten it to 16 KiB or less."),
                    cx,
                );
                return;
            }
            let folders = original.read(cx).work_dirs().cloned();
            let content = AgentInitialContent::ContentBlock {
                blocks: vec![text.into()],
                auto_submit: false,
            };
            let connection = original.read(cx).connection().clone();
            let session = original.read(cx).session_id().clone();
            if matches!(agent, Agent::Custom { .. })
                && connection.supports_session_fork(&session)
                && let Some(cursor) = original.read(cx).fork_cursor_before_entry(index)
            {
                let revision = self.directory_generation;
                let dirs = folders.unwrap_or_else(|| roots.clone());
                let fork = connection.fork_session(
                    session.clone(),
                    Some(cursor),
                    self.project.clone(),
                    dirs.clone(),
                    cx,
                );
                let workspace = self.workspace.clone();
                cx.spawn_in(window, async move |this, cx| {
                    let forked = fork.await?;
                    this.update_in(cx, |this, window, cx| {
                        anyhow::ensure!(
                            forked != session
                                && this.directory_generation == revision
                                && this.active_agent_thread(cx).as_ref() == Some(&original)
                                && this.project.read(cx).default_path_list(cx) == roots
                                && original
                                    .read(cx)
                                    .work_dirs()
                                    .is_none_or(|folders| *folders == roots)
                                && agent
                                    .unavailable_reason(this.project.read(cx), cx)
                                    .is_none(),
                            ui::t("The selected project or agent is no longer available.")
                        );
                        let next = this.create_agent_thread_with_server_for_external_session(
                            agent,
                            None,
                            forked,
                            Some(dirs),
                            None,
                            Some(content),
                            AgentThreadSource::AgentPanel,
                            window,
                            cx,
                        );
                        this.set_base_view(next.into(), true, window, cx);
                        anyhow::Ok(())
                    })?
                })
                .detach_and_notify_err(workspace, window, cx);
            } else {
                self.external_thread(
                    Some(agent),
                    None,
                    folders,
                    None,
                    Some(content),
                    true,
                    AgentThreadSource::Handoff,
                    window,
                    cx,
                );
            }
        } else if original.read(cx).entries().len() == index + 1
            && original.read(cx).status() == acp_thread::ThreadStatus::Idle
            && original
                .read(cx)
                .connection()
                .supports_session_fork(original.read(cx).session_id())
        {
            self.fork_thread(thread_id, window, cx);
        }
    }

    fn fork_thread(&mut self, thread_id: ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conversation_view) = self.conversation_view_for_id(&thread_id, cx) else {
            return;
        };
        let conversation_view = conversation_view.read(cx);
        let Some(original) = conversation_view.root_thread(cx) else {
            return;
        };
        let agent = conversation_view.agent_key().clone();
        let thread = original.read(cx);
        let connection = thread.connection().clone();
        let session_id = thread.session_id().clone();
        let work_dirs = self.project.read(cx).default_path_list(cx);
        if agent
            .unavailable_reason(self.project.read(cx), cx)
            .is_some()
            || thread.status() != acp_thread::ThreadStatus::Idle
            || thread.project() != &self.project
            || thread
                .work_dirs()
                .is_some_and(|folders| *folders != work_dirs)
            || (matches!(agent, Agent::NativeRuntime(_))
                && !connection.supports_session_fork(&session_id))
        {
            Self::show_deferred_toast(
                &self.workspace,
                ui::t("The selected project or agent is no longer available."),
                cx,
            );
            return;
        }
        let cursor_id = thread.fork_cursor_at_end();
        let title = thread.title();
        let revision = self.directory_generation;
        let fork = connection.fork_session(
            session_id.clone(),
            cursor_id,
            self.project.clone(),
            work_dirs.clone(),
            cx,
        );
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            let forked = fork.await?;
            this.update_in(cx, |this, window, cx| {
                anyhow::ensure!(
                    forked != session_id
                        && this.directory_generation == revision
                        && this
                            .conversation_view_for_id(&thread_id, cx)
                            .is_some_and(|view| view.read(cx).root_thread(cx).as_ref()
                                == Some(&original)
                                && view.read(cx).agent_key() == &agent)
                        && this.project.read(cx).default_path_list(cx) == work_dirs
                        && original
                            .read(cx)
                            .work_dirs()
                            .is_none_or(|folders| *folders == work_dirs)
                        && agent
                            .unavailable_reason(this.project.read(cx), cx)
                            .is_none(),
                    ui::t("The selected project or agent is no longer available.")
                );
                this.external_thread_by_session(
                    agent,
                    forked,
                    Some(work_dirs),
                    title,
                    true,
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                );
                anyhow::Ok(())
            })?
        })
        .detach_and_notify_err(workspace, window, cx);
    }

    fn handoff_menu(
        mut menu: ContextMenu,
        source: WeakEntity<ConversationView>,
        window: &mut Window,
        cx: &App,
    ) -> ContextMenu {
        let Some(source_view) = source.upgrade() else {
            return menu;
        };
        let Some(origin) = source_view.read(cx).root_thread(cx) else {
            return menu;
        };
        let source_project = origin.read(cx).project().clone();
        let entry_count = origin.read(cx).entries().len();
        let workspaces = window
            .root::<MultiWorkspace>()
            .flatten()
            .map(|multi| multi.read(cx).workspaces().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        for target in &workspaces {
            let workspace = target.read(cx);
            let project = workspace.project().read(cx);
            if !native_runtime_available(project, cx) || workspace.panel::<AgentPanel>(cx).is_none()
            {
                continue;
            }
            let dirs = if &source_project == workspace.project() {
                source_view
                    .read(cx)
                    .root_thread(cx)
                    .and_then(|thread| thread.read(cx).work_dirs().cloned())
            } else {
                None
            }
            .unwrap_or_else(|| project.default_path_list(cx));
            let location = dirs
                .ordered_paths()
                .map(|path| path.display().to_string())
                .join(" · ");
            let target = target.downgrade();
            let source = source.clone();
            let origin = origin.downgrade();
            let choices = move |menu, _window: &mut Window, cx: &mut Context<ContextMenu>| {
                let Some(workspace) = target.upgrade() else {
                    return menu;
                };
                let source = source.clone();
                let origin = origin.clone();
                let target = target.clone();
                let dirs = dirs.clone();
                NewThreadChoice::choices(
                    menu,
                    workspace.read(cx),
                    None,
                    cx,
                    move |choice, window, cx| {
                        let Some(target) = target.upgrade() else {
                            return;
                        };
                        if source
                            .upgrade()
                            .and_then(|view| view.read(cx).root_thread(cx))
                            .is_none_or(|thread| {
                                thread.entity_id() != origin.entity_id()
                                    || thread.read(cx).entries().len() != entry_count
                            })
                        {
                            Self::show_deferred_toast(
                                &target.downgrade(),
                                ui::t("The selected project or agent is no longer available."),
                                cx,
                            );
                            return;
                        }
                        let result =
                            Self::handoff(&source, &target, choice, dirs.clone(), window, cx);
                        if let Err(error) = result {
                            Self::show_deferred_toast(&target.downgrade(), error.to_string(), cx);
                        }
                    },
                )
            };
            menu = menu.submenu_with_icon(location, IconName::Folder, choices);
        }
        menu
    }

    fn handoff(
        source: &WeakEntity<ConversationView>,
        target: &Entity<Workspace>,
        choice: NewThreadChoice,
        dirs: PathList,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<()> {
        let unavailable = ui::t("The selected project or agent is no longer available.");
        let multi = window
            .root::<MultiWorkspace>()
            .flatten()
            .context(unavailable)?;
        let source = source.upgrade().context(unavailable)?;
        let thread_id = source.read(cx).parent_id();
        let thread = source.read(cx).root_thread(cx).context(unavailable)?;
        // A sidebar menu may refer to a retained conversation in another open project.
        // Resolve by both the stable id and the original view before moving any text.
        let source_available = multi.read(cx).workspaces().any(|workspace| {
            workspace
                .read(cx)
                .panel::<AgentPanel>(cx)
                .is_some_and(|panel| {
                    let panel = panel.read(cx);
                    let project = panel.project.read(cx);
                    panel.conversation_view_for_id(&thread_id, cx) == Some(&source)
                        && thread.read(cx).project() == &panel.project
                        && thread
                            .read(cx)
                            .work_dirs()
                            .is_none_or(|dirs| *dirs == project.default_path_list(cx))
                        && source
                            .read(cx)
                            .agent_key()
                            .unavailable_reason(project, cx)
                            .is_none()
                        && native_runtime_available(project, cx)
                })
        });
        let workspace = target.read(cx);
        let project = workspace.project().read(cx);
        anyhow::ensure!(
            source_available
                && multi
                    .read(cx)
                    .workspaces()
                    .any(|workspace| workspace == target)
                && native_runtime_available(project, cx)
                && dirs == project.default_path_list(cx)
                && choice.available_in(workspace, cx),
            unavailable
        );
        let agent = match choice {
            NewThreadChoice::NativeRuntime(provider) => Agent::NativeRuntime(provider),
            NewThreadChoice::External(id) => Agent::Custom { id },
            _ => return Err(anyhow!(unavailable)),
        };
        let content = handoff_content(thread.read(cx))
            .context(ui::t("No message text is available to hand off."))?;
        let panel = workspace.panel::<AgentPanel>(cx).context(unavailable)?;
        multi.update(cx, |multi, cx| {
            multi.activate(target.clone(), None, window, cx)
        });
        panel.update(cx, |panel, cx| {
            panel.external_thread(
                Some(agent),
                None,
                Some(dirs),
                None,
                Some(content),
                true,
                AgentThreadSource::Handoff,
                window,
                cx,
            );
        });
        target.update(cx, |workspace, cx| {
            workspace.focus_panel::<AgentPanel>(window, cx)
        });
        Ok(())
    }

    fn render_panel_options_menu(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let focus_handle = self.focus_handle(cx);
        // Resolve menu shortcuts at the thread root; the active editor can
        // shadow panel-level commands such as ManageSkills.
        let menu_action_context = match &self.base_view {
            BaseView::AgentThread { conversation_view } => conversation_view
                .read(cx)
                .active_thread()
                .map(|thread| thread.read(cx).focus_handle.clone())
                .unwrap_or_else(|| focus_handle.clone()),
            _ => focus_handle.clone(),
        };
        let showing_terminal = matches!(self.visible_surface(), VisibleSurface::Terminal(_));

        let conversation_view = match &self.base_view {
            BaseView::AgentThread { conversation_view } => Some(conversation_view.clone()),
            _ => None,
        };

        let can_regenerate_thread_title =
            conversation_view.as_ref().is_some_and(|conversation_view| {
                let conversation_view = conversation_view.read(cx);
                conversation_view.has_user_submitted_prompt(cx)
                    && conversation_view
                        .as_native_thread(cx)
                        .is_some_and(|thread| !thread.read(cx).is_generating_title())
            });

        let has_thread_messages = conversation_view.as_ref().is_some_and(|conversation_view| {
            conversation_view.read(cx).has_user_submitted_prompt(cx)
        });

        let runtime = matches!(self.selected_agent, Agent::NativeRuntime(_));
        let agent_panel = cx.weak_entity();

        let has_auth_methods = match &self.base_view {
            BaseView::AgentThread { conversation_view } => {
                conversation_view.read(cx).has_auth_methods()
            }
            _ => false,
        };
        let supports_logout = self
            .active_conversation_view()
            .is_some_and(|conversation_view| conversation_view.read(cx).supports_logout());

        let project_agents_md_path = project_agents_md_path(&self.project, true, cx);

        let global_agents_md_loaded = UserAgentsMd::global(cx)
            .and_then(|md| md.content())
            .is_some();

        let workspace = self.workspace.clone();

        let agent_workspace = self.agent_workspace_active;
        PopoverMenu::new("agent-options-menu")
            .trigger_with_tooltip(
                IconButton::new("agent-options-menu", IconName::Ellipsis)
                    .aria_label(ui::t("Toggle Agent Menu"))
                    .tab_index(0isize)
                    .icon_color(Color::Muted)
                    .icon_size(IconSize::Medium)
                    .size(ButtonSize::Medium)
                    .width(rems_from_px(28_f32)),
                move |_window, cx| {
                    Tooltip::for_action_in(
                        ui::t("Toggle Agent Menu"),
                        &ToggleOptionsMenu,
                        &focus_handle,
                        cx,
                    )
                },
            )
            .anchor(Anchor::TopRight)
            .with_handle(self.agent_panel_menu_handle.clone())
            .menu({
                move |window, cx| {
                    Some(ContextMenu::build(window, cx, |mut menu, _window, cx| {
                        menu = menu.context(menu_action_context.clone());

                        let close_thread = conversation_view.as_ref().and_then(|view| {
                            view.read(cx)
                                .close_external_thread_entry(agent_panel.clone(), cx)
                        });
                        if has_thread_messages || close_thread.is_some() {
                            menu = menu.header(ui::t("Current Thread"));

                            if let Some(conversation_view) = conversation_view.as_ref() {
                                if can_regenerate_thread_title {
                                    menu = menu.item(
                                        ContextMenuEntry::new(ui::t("Regenerate Thread Title"))
                                            .icon(IconName::RefreshTitle)
                                            .handler({
                                                let conversation_view = conversation_view.clone();
                                                let workspace = workspace.clone();
                                                move |_, cx| {
                                                    Self::handle_regenerate_thread_title(
                                                        conversation_view.clone(),
                                                        workspace.clone(),
                                                        cx,
                                                    );
                                                }
                                            }),
                                    );
                                }

                                let root_thread_view =
                                    conversation_view.read(cx).root_thread_view();
                                if let Some(thread_view) = root_thread_view {
                                    let workspace = workspace.clone();
                                    menu = menu.item(
                                        ContextMenuEntry::new(ui::t("Open Thread as Markdown"))
                                            .icon(IconName::FileMarkdown)
                                            .handler({
                                                move |window, cx| {
                                                    if let Some(workspace) = workspace.upgrade() {
                                                        thread_view.update(
                                                            cx,
                                                            |thread_view, cx| {
                                                                thread_view
                                                                    .open_thread_as_markdown(
                                                                        workspace, window, cx,
                                                                    )
                                                                    .detach_and_log_err(cx);
                                                            },
                                                        );
                                                    }
                                                }
                                            }),
                                    );
                                }

                                menu = Self::add_thread_continuation_actions(
                                    menu,
                                    agent_panel.clone(),
                                    conversation_view,
                                    cx,
                                );

                                if let Some(entry) = close_thread {
                                    menu = menu.item(entry);
                                }

                                menu = menu.separator();
                            }
                        }

                        if !showing_terminal && !runtime {
                            menu = menu
                                .header(ui::t("MCP Servers"))
                                .action_with_icon(
                                    ui::t("Add Server…"),
                                    IconName::AgentMcp,
                                    Box::new(zed_actions::OpenSettingsAt {
                                        path: "context_servers".to_string(),
                                        target: None,
                                    }),
                                )
                                .action_with_icon(
                                    ui::t("Install New Servers…"),
                                    IconName::AgentPlugin,
                                    Box::new(zed_actions::Extensions {
                                        category_filter: Some(
                                            zed_actions::ExtensionCategoryFilter::ContextServers,
                                        ),
                                        id: None,
                                    }),
                                )
                                .separator()
                                .header(ui::t("Context"))
                                .action_with_icon(
                                    ui::t("Extensions"),
                                    IconName::Blocks,
                                    Box::new(zed_actions::Extensions::default()),
                                )
                                .action_with_icon(
                                    ui::t("Tool Permissions"),
                                    IconName::AgentShield,
                                    Box::new(zed_actions::OpenSettingsAt {
                                        path: "agent.tool_permissions".to_string(),
                                        target: None,
                                    }),
                                )
                                .action_with_icon(
                                    ui::t("Skills"),
                                    IconName::AgentSkill,
                                    Box::new(ManageSkills),
                                );

                            if project_agents_md_path.is_some() || global_agents_md_loaded {
                                if global_agents_md_loaded {
                                    let workspace = workspace.clone();

                                    menu = menu.custom_entry(
                                        |_window, _cx| {
                                            h_flex()
                                                .w_full()
                                                .gap_1()
                                                .child(
                                                    Icon::new(IconName::AgentMemory)
                                                        .size(IconSize::Medium)
                                                        .color(Color::Muted),
                                                )
                                                .child(Label::new(ui::t("Open Global Rules")))
                                                .child(
                                                    Label::new("(AGENTS.md)")
                                                        .color(Color::Muted)
                                                        .size(LabelSize::Small),
                                                )
                                                .into_any_element()
                                        },
                                        move |window, cx| {
                                            workspace
                                                .update(cx, |workspace, cx| {
                                                    open_global_rules(workspace, window, cx);
                                                })
                                                .log_err();
                                        },
                                    );
                                }

                                if project_agents_md_path.is_some() {
                                    let workspace = workspace.clone();
                                    menu = menu.custom_entry(
                                        |_window, _cx| {
                                            h_flex()
                                                .w_full()
                                                .gap_1()
                                                .child(
                                                    Icon::new(IconName::Book)
                                                        .size(IconSize::Medium)
                                                        .color(Color::Muted),
                                                )
                                                .child(Label::new(ui::t("Open Project Rules")))
                                                .child(
                                                    Label::new("(AGENTS.md)")
                                                        .color(Color::Muted)
                                                        .size(LabelSize::Small),
                                                )
                                                .into_any_element()
                                        },
                                        move |window, cx| {
                                            workspace
                                                .update(cx, |workspace, cx| {
                                                    open_project_rules(workspace, window, cx);
                                                })
                                                .log_err();
                                        },
                                    );
                                }
                            }
                        }

                        menu = menu
                            .action_with_icon(
                                ui::t("Settings"),
                                IconName::Settings,
                                Box::new(OpenSettings),
                            )
                            .when(agent_workspace, |menu| {
                                menu.separator().action_with_icon(
                                    ui::t("Toggle Threads Sidebar"),
                                    IconName::ThreadsSidebarLeftOpen,
                                    Box::new(ToggleWorkspaceSidebar),
                                )
                            });

                        let auth_status = conversation_view
                            .as_ref()
                            .and_then(|view| view.read(cx).agent_auth_status());
                        if has_auth_methods || supports_logout || auth_status.is_some() {
                            menu = menu.separator()
                        }
                        if let Some(status) = auth_status {
                            menu = menu
                                .embedded_view(cx.new(|cx| AgentAccountLabels::new(status, cx)));
                        }
                        if has_auth_methods {
                            menu = menu.action_with_icon(
                                ui::t("Reauthenticate"),
                                IconName::RotateCw,
                                Box::new(ReauthenticateAgent),
                            )
                        }
                        if supports_logout {
                            menu = menu.action_with_icon(
                                ui::t("Log Out"),
                                IconName::Exit,
                                Box::new(LogoutAgent),
                            )
                        }

                        if let Some(conversation_view) = conversation_view.as_ref() {
                            menu = menu.item(
                                ContextMenuEntry::new(ui::t("Reload Agent"))
                                    .icon(IconName::RefreshTitle)
                                    .handler({
                                        let conversation_view = conversation_view.clone();
                                        move |window, cx| {
                                            conversation_view.update(
                                                cx,
                                                |conversation_view, cx| {
                                                    conversation_view.retry_connection(window, cx);
                                                },
                                            );
                                        }
                                    }),
                            );
                        }

                        menu
                    }))
                }
            })
    }

    fn render_no_project_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let focus_handle = self.focus_handle(cx);

        ProjectEmptyState::new(
            "Agent Panel",
            focus_handle.clone(),
            KeyBinding::for_action_in(&workspace::Open::default(), &focus_handle, cx),
        )
        .on_open_project(|_, window, cx| {
            telemetry::event!("Agent Panel Add Project Clicked");
            window.dispatch_action(workspace::Open::default().boxed_clone(), cx);
        })
        .on_clone_repo(|_, window, cx| {
            telemetry::event!("Agent Panel Clone Repo Clicked");
            window.dispatch_action(git::Clone.boxed_clone(), cx);
        })
    }

    fn render_agent_editor_toggle(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let workspace = self.workspace.upgrade()?;
        let workspace = workspace.read(cx);
        if !workspace.is_agent_mode() {
            return None;
        }
        let editor_open = workspace.agent_editor_open();
        let (icon, label) = if editor_open {
            (IconName::PanelRightClose, ui::t("Hide tool area"))
        } else {
            (IconName::PanelRightOpen, ui::t("Show tool area"))
        };
        let workspace = self.workspace.clone();
        Some(
            div()
                .debug_selector(|| "agent-workspace-editor-toggle".into())
                .flex_none()
                .child(
                    IconButton::new("agent-editor-toggle", icon)
                        .icon_size(IconSize::Medium)
                        .icon_color(Color::Muted)
                        .size(ButtonSize::Medium)
                        .width(rems_from_px(28_f32))
                        .aria_label(label)
                        .aria_expanded(editor_open)
                        .toggle_state(editor_open)
                        .tab_index(0isize)
                        .tooltip(Tooltip::text(label))
                        .on_click(move |_, window, cx| {
                            workspace
                                .update(cx, |workspace, cx| {
                                    workspace.toggle_agent_editor(window, cx)
                                })
                                .log_err();
                        }),
                )
                .into_any_element(),
        )
    }

    fn render_thread_history_button(&self, window: &Window, cx: &App) -> Option<Div> {
        let multi = window.root::<MultiWorkspace>().flatten()?;
        let sidebar = multi.read(cx).sidebar()?;
        let label = ui::t("Show Thread History");
        let button = IconButton::new("agent-thread-history", IconName::HistoryRerun)
            .aria_label(label)
            .tab_index(0isize)
            .icon_size(IconSize::Small)
            .icon_color(Color::Muted)
            .when(sidebar.has_notifications(cx), |button| {
                button
                    .indicator(Indicator::dot().color(Color::Accent))
                    .indicator_border_color(Some(cx.theme().colors().panel_background))
            })
            .tooltip(Tooltip::for_action_title(label, &ToggleWorkspaceSidebar))
            .on_click(|_, window, cx| {
                window.dispatch_action(ToggleWorkspaceSidebar.boxed_clone(), cx);
            });
        Some(
            div()
                .debug_selector(|| "agent-thread-history".into())
                .child(button),
        )
    }

    fn render_toolbar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let agent_server_store = self.project.read(cx).agent_server_store().clone();

        let focus_handle = self.focus_handle(cx);

        let can_create_entries = self.has_open_project(cx);
        let showing_terminal = matches!(self.visible_surface(), VisibleSurface::Terminal(_));

        let active_cli = self
            .active_terminal_id()
            .and_then(|id| self.terminals.get(&id))
            .and_then(|terminal| terminal.provider);
        let (selected_agent_custom_icon, selected_agent_label) = if showing_terminal {
            (
                None,
                SharedString::from(
                    active_cli
                        .map(NativeProvider::brand)
                        .unwrap_or_else(|| ui::t("Terminal")),
                ),
            )
        } else if let Agent::Custom { id, .. } = &self.selected_agent {
            let store = agent_server_store.read(cx);
            let icon = store.agent_icon(&id);

            let label = store
                .agent_display_name(&id)
                .map(Agent::external_label)
                .map(|label| entry::connection_label(id, label))
                .unwrap_or_else(|| self.selected_agent.label());
            (icon, label)
        } else {
            (None, self.selected_agent.label())
        };

        let workspace = self.workspace.clone();
        let new_thread_menu_builder = move |window: &mut Window, cx: &mut App| {
            let workspace = workspace.upgrade()?;
            Some(ContextMenu::build(window, cx, |menu, _, cx| {
                let target = workspace.downgrade();
                NewThreadChoice::menu(
                    menu,
                    workspace.read(cx),
                    AgentThreadSource::AgentPanel,
                    cx,
                    move |choice, window, cx| {
                        if let Some(workspace) = target.upgrade() {
                            workspace.update(cx, |workspace, cx| {
                                choice.open(workspace, AgentThreadSource::AgentPanel, window, cx);
                            });
                        }
                    },
                )
            }))
        };

        let is_thread_loading = self
            .active_conversation_view()
            .map(|thread| thread.read(cx).is_loading())
            .unwrap_or(false);

        let has_custom_icon = selected_agent_custom_icon.is_some();
        let selected_agent_builtin_icon = if showing_terminal {
            active_cli
                .map(|provider| provider.logo())
                .unwrap_or(IconName::Terminal)
        } else {
            self.selected_agent.icon().unwrap_or(IconName::Sparkle)
        };
        let selected_agent_label_for_tooltip = selected_agent_label.clone();

        let selected_agent = h_flex()
            .id("selected_agent_icon")
            .flex_none()
            .justify_center()
            .size_5()
            .when_some(selected_agent_custom_icon, |this, icon_path| {
                this.child(
                    Icon::from_external_svg(icon_path)
                        .color(Color::Muted)
                        .size(IconSize::Small),
                )
            })
            .when(!has_custom_icon, |this| {
                this.child(Icon::new(selected_agent_builtin_icon).color(Color::Accent))
            })
            .tooltip(move |_, cx| {
                Tooltip::with_meta(
                    selected_agent_label_for_tooltip.clone(),
                    None,
                    ui::t("Selected Agent"),
                    cx,
                )
            });

        let selected_agent = if is_thread_loading {
            selected_agent
                .with_animation(
                    "pulsating-icon",
                    Animation::new(Duration::from_secs(1))
                        .repeat()
                        .with_easing(pulsating_between(0.2, 0.6)),
                    |icon, delta| icon.opacity(delta),
                )
                .into_any_element()
        } else {
            selected_agent.into_any_element()
        };

        enum ToolbarMode {
            Terminal,
            EmptyThread,
            ActiveThread,
        }

        let mode = if matches!(self.base_view, BaseView::Terminal { .. }) {
            ToolbarMode::Terminal
        } else if self.active_thread_has_messages(cx) {
            ToolbarMode::ActiveThread
        } else {
            ToolbarMode::EmptyThread
        };

        let is_full_screen = self.is_zoomed(window, cx);
        let (icon_name, tooltip_text) = if is_full_screen {
            (IconName::Minimize, ui::t("Disable Full Screen"))
        } else {
            (IconName::Maximize, ui::t("Enable Full Screen"))
        };
        let full_screen_button = IconButton::new("toggle-full-screen", icon_name)
            .icon_size(IconSize::Small)
            .icon_color(Color::Muted)
            .aria_label(tooltip_text)
            .toggle_state(is_full_screen)
            .tooltip(move |_, cx| Tooltip::for_action(tooltip_text, &ToggleZoom, cx))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.toggle_zoom(&ToggleZoom, window, cx);
            }));

        let agent_workspace = self.agent_workspace_active;
        let max_content_width = AgentSettings::get_global(cx)
            .max_content_width
            .filter(|_| !agent_workspace);

        let base_container = h_flex()
            .size_full()
            .when(
                matches!(mode, ToolbarMode::EmptyThread | ToolbarMode::ActiveThread),
                |this| this.when_some(max_content_width, |this, max_w| this.max_w(max_w).mx_auto()),
            )
            .flex_none()
            .justify_between();

        let empty_thread_title = matches!(mode, ToolbarMode::EmptyThread).then(|| {
            if self
                .active_conversation_view()
                .is_some_and(|view| view.read(cx).has_local_draft(cx))
                && !self.selected_agent.is_native()
            {
                let label = ui::t("Draft for {agent}").replace("{agent}", &selected_agent_label);
                return div()
                    .id("handoff-recipient")
                    .debug_selector(|| "handoff-recipient".into())
                    .min_w_0()
                    .overflow_hidden()
                    .child(
                        Label::new(label.clone())
                            .weight(gpui::FontWeight::MEDIUM)
                            .truncate_middle(),
                    )
                    .tooltip(Tooltip::text(label))
                    .into_any_element();
            }
            Label::new(if self.selected_agent.is_native() {
                ui::t("Choose an agent").into()
            } else {
                selected_agent_label.clone()
            })
            .weight(gpui::FontWeight::MEDIUM)
            .truncate()
            .into_any_element()
        });
        let paths = self
            .active_agent_thread(cx)
            .and_then(|thread| thread.read(cx).work_dirs().cloned())
            .or_else(|| {
                self.active_thread_id(cx)
                    .and_then(|id| self.local_drafts.get(&id))
                    .map(|draft| PathList::deserialize(&draft.folders))
            })
            .unwrap_or_else(|| self.project.read(cx).default_path_list(cx));
        let path_label = paths
            .ordered_paths()
            .map(|path| {
                path.file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
            })
            .join(", ");
        let full_path = paths
            .ordered_paths()
            .map(|path| path.display().to_string())
            .join("\n");
        let worktree = div()
            .id("agent-worktree")
            .debug_selector(|| "agent-worktree".into())
            .flex_none()
            .w(gpui::relative(0.30))
            .max_w(px(144.))
            .overflow_hidden()
            .child(
                Label::new(path_label)
                    .size(LabelSize::Small)
                    .alpha(0.8)
                    .truncate_middle(),
            )
            .tooltip(Tooltip::text(full_path));
        let toolbar_content = {
            let new_thread_menu = PopoverMenu::new("new_thread_menu")
                .trigger_with_tooltip(
                    IconButton::new("new_thread_menu_btn", IconName::Plus)
                        .aria_label(ui::t("New Thread"))
                        .tab_index(0isize)
                        .icon_color(Color::Muted)
                        .icon_size(IconSize::Small),
                    move |_window, cx| {
                        Tooltip::for_action_in(
                            format!("{}…", ui::t("New Thread")),
                            &ToggleNewThreadMenu,
                            &focus_handle,
                            cx,
                        )
                    },
                )
                .anchor(Anchor::TopRight)
                .with_handle(self.new_thread_menu_handle.clone())
                .menu(new_thread_menu_builder);

            let sandbox_status = self
                .active_conversation_view()
                .and_then(|conversation_view| conversation_view.read(cx).root_thread_view())
                .and_then(|thread_view| {
                    thread_view.update(cx, |thread_view, cx| thread_view.render_sandbox_status(cx))
                });

            base_container
                .child(
                    h_flex()
                        .relative()
                        .h_full()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .gap(DynamicSpacing::Base06.rems(cx))
                        .pl(DynamicSpacing::Base08.rems(cx))
                        .when(agent_workspace, |this| this.pl_4().gap_2())
                        .child(selected_agent.into_any_element())
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1p5()
                                .overflow_hidden()
                                .child(h_flex().min_w_0().flex_initial().overflow_hidden().child(
                                    match empty_thread_title {
                                        Some(title) => title,
                                        None => self.render_title_view(window, cx),
                                    },
                                ))
                                .child(Label::new("·").size(LabelSize::Small).color(Color::Muted))
                                .child(worktree),
                        ),
                )
                .child(
                    h_flex()
                        .px_1()
                        .h_full()
                        .flex_none()
                        .gap_1()
                        .children(sandbox_status)
                        .children(self.render_thread_history_button(window, cx))
                        .when(can_create_entries, |this| {
                            this.child(
                                div()
                                    .debug_selector(|| "agent-new-thread".into())
                                    .child(new_thread_menu),
                            )
                        })
                        .when(!agent_workspace, |this| {
                            this.children(self.active_thread_view(cx).map(|view| {
                                view.update(cx, |view, cx| view.render_details_toggle(cx))
                            }))
                            .child(full_screen_button)
                        })
                        .child(self.render_panel_options_menu(window, cx)),
                )
                .into_any_element()
        };

        h_flex()
            .id("agent-panel-toolbar")
            .debug_selector(|| "agent-chat-toolbar".into())
            .h(px(40.))
            .flex_shrink_0()
            .max_w_full()
            .bg(cx.theme().colors().panel_background)
            .when(agent_workspace, |this| {
                this.h(px(40.)).bg(cx.theme().colors().editor_background)
            })
            .when(!agent_workspace, |this| {
                this.border_b_1()
                    .border_color(cx.theme().colors().border_variant)
            })
            .child(toolbar_content)
    }

    fn should_render_trial_end_upsell(&self, cx: &mut Context<Self>) -> bool {
        if self.active_native_agent_thread(cx).is_none() || TrialEndUpsell::dismissed(cx) {
            return false;
        }

        match &self.base_view {
            BaseView::AgentThread { .. } => {
                if LanguageModelRegistry::global(cx)
                    .read(cx)
                    .default_model()
                    .is_some_and(|model| model.provider_id != language_model::ZED_CLOUD_PROVIDER_ID)
                {
                    return false;
                }
            }
            BaseView::Terminal { .. } | BaseView::Uninitialized => {
                return false;
            }
        }

        let plan = self.user_store.read(cx).plan();
        let has_previous_trial = self.user_store.read(cx).trial_started_at().is_some();

        plan.is_some_and(|plan| plan == Plan::ZedFree) && has_previous_trial
    }

    fn dismiss_ai_onboarding(&mut self, cx: &mut Context<Self>) {
        self.new_user_onboarding_upsell_dismissed
            .store(true, Ordering::Release);
        OnboardingUpsell::set_dismissed(true, cx);
        cx.notify();
    }

    fn should_render_new_user_onboarding(&mut self, cx: &mut Context<Self>) -> bool {
        if self.active_native_agent_thread(cx).is_none() {
            return false;
        }
        if self
            .new_user_onboarding_upsell_dismissed
            .load(Ordering::Acquire)
        {
            return false;
        }

        let user_store = self.user_store.read(cx);

        if user_store.plan().is_some_and(|plan| plan == Plan::ZedPro)
            && user_store
                .subscription_period()
                .and_then(|period| period.0.checked_add_days(chrono::Days::new(1)))
                .is_some_and(|date| date < chrono::Utc::now())
        {
            if !self
                .new_user_onboarding_upsell_dismissed
                .load(Ordering::Acquire)
            {
                self.dismiss_ai_onboarding(cx);
            }
            return false;
        }

        let has_configured_non_zed_providers = LanguageModelRegistry::read_global(cx)
            .providers()
            .iter()
            .any(|provider| {
                provider.is_authenticated(cx)
                    && provider.id() != language_model::ZED_CLOUD_PROVIDER_ID
            });

        match &self.base_view {
            BaseView::Uninitialized | BaseView::Terminal { .. } => false,
            BaseView::AgentThread { conversation_view } => {
                if conversation_view.read(cx).as_native_thread(cx).is_some() {
                    let history_is_empty = ThreadStore::global(cx).read(cx).is_empty();
                    history_is_empty || !has_configured_non_zed_providers
                } else {
                    false
                }
            }
        }
    }

    fn render_new_user_onboarding(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        if self.agent_workspace_active || !self.should_render_new_user_onboarding(cx) {
            return None;
        }

        Some(
            div()
                .bg(cx.theme().colors().panel_background)
                .child(self.new_user_onboarding.clone()),
        )
    }

    fn render_trial_end_upsell(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        if !self.should_render_trial_end_upsell(cx) {
            return None;
        }

        Some(
            v_flex()
                .absolute()
                .inset_0()
                .size_full()
                .bg(cx.theme().colors().panel_background)
                .opacity(0.85)
                .block_mouse_except_scroll()
                .child(EndTrialUpsell::new(Arc::new({
                    let this = cx.entity();
                    move |_, cx| {
                        this.update(cx, |_this, cx| {
                            TrialEndUpsell::set_dismissed(true, cx);
                            cx.notify();
                        });
                    }
                }))),
        )
    }

    fn render_drag_target(&self, cx: &Context<Self>) -> Div {
        let is_local = self.project.read(cx).is_local();
        div()
            .invisible()
            .absolute()
            .top_0()
            .right_0()
            .bottom_0()
            .left_0()
            .bg(cx.theme().colors().drop_target_background)
            .drag_over::<DraggedTab>(|this, _, _, _| this.visible())
            .drag_over::<DraggedSelection>(|this, _, _, _| this.visible())
            .when(is_local, |this| {
                this.drag_over::<ExternalPaths>(|this, _, _, _| this.visible())
            })
            .on_drop(cx.listener(move |this, tab: &DraggedTab, window, cx| {
                if this.handle_dragged_terminal_tab(tab, window, cx) {
                    return;
                }

                let item = tab.pane.read(cx).item_for_index(tab.ix);
                let project_paths = item
                    .and_then(|item| item.project_path(cx))
                    .into_iter()
                    .collect::<Vec<_>>();
                this.handle_drop(project_paths, vec![], window, cx);
            }))
            .on_drop(
                cx.listener(move |this, selection: &DraggedSelection, window, cx| {
                    let project_paths = selection
                        .items()
                        .filter_map(|item| this.project.read(cx).path_for_entry(item.entry_id, cx))
                        .collect::<Vec<_>>();
                    this.handle_drop(project_paths, vec![], window, cx);
                }),
            )
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                this.handle_external_paths_drop(paths, window, cx);
            }))
    }

    fn handle_external_paths_drop(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(&self.base_view, BaseView::Terminal { .. }) {
            // Terminal drops should match normal terminal views by pasting raw OS paths.
            // The agent-thread path below converts paths to project paths, which can add
            // worktrees and is only needed when attaching files to a conversation.
            self.paste_external_paths_into_active_terminal(paths, window, cx);
            return;
        }

        let BaseView::AgentThread { conversation_view } = &self.base_view else {
            return;
        };
        let conversation_view = conversation_view.clone();
        let tasks = paths
            .paths()
            .iter()
            .map(|path| Workspace::project_path_for_path(self.project.clone(), path, false, cx))
            .collect::<Vec<_>>();
        cx.spawn_in(window, async move |_this, cx| {
            let mut paths = vec![];
            let mut added_worktrees = vec![];
            let opened_paths = futures::future::join_all(tasks).await;
            for entry in opened_paths {
                if let Some((worktree, project_path)) = entry.log_err() {
                    added_worktrees.push(worktree);
                    paths.push(project_path);
                }
            }
            conversation_view
                .update_in(cx, |conversation_view, window, cx| {
                    conversation_view.insert_dragged_files(paths, added_worktrees, window, cx);
                })
                .log_err();
        })
        .detach();
    }

    fn paste_external_paths_into_active_terminal(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let BaseView::Terminal { terminal_id } = &self.base_view else {
            return;
        };

        if !self.project.read(cx).is_local() {
            return;
        }

        self.paste_paths(*terminal_id, paths.paths(), window, cx);
    }

    fn paste_paths(
        &self,
        id: TerminalId,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(terminal) = self.terminals.get(&id) else {
            return;
        };
        if let Err(error) = terminal.validate_drop(paths, &self.project, cx) {
            Self::show_deferred_toast(&self.workspace, error.to_string(), cx);
            return;
        }
        terminal
            .view
            .update(cx, |view, cx| view.add_paths_to_terminal(paths, window, cx));
    }

    fn handle_dragged_terminal_tab(
        &mut self,
        tab: &DraggedTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.supports_terminal(cx) {
            return false;
        }

        let Some(terminal_view) = tab
            .pane
            .read(cx)
            .item_for_index(tab.ix)
            .and_then(|item| item.downcast::<TerminalView>())
        else {
            return false;
        };

        if let Some((&terminal_id, _)) = self
            .terminals
            .iter()
            .find(|(_, terminal)| terminal.view == terminal_view)
        {
            self.activate_terminal(terminal_id, true, window, cx);
            return true;
        }

        let (working_directory, custom_title, initial_title) = {
            let terminal_view = terminal_view.read(cx);
            let working_directory = terminal_view.terminal().read(cx).working_directory();
            let custom_title = terminal_view
                .custom_title()
                .map(|title| SharedString::from(title.to_string()));
            let initial_title = Some(AgentTerminal::terminal_title_for_view(terminal_view, cx));
            (working_directory, custom_title, initial_title)
        };

        let item_id = terminal_view.item_id();
        tab.pane.update(cx, |pane, cx| {
            pane.remove_item(item_id, false, true, window, cx);
        });

        terminal_view.update(cx, |terminal_view, cx| {
            terminal_view.set_show_workspace_actions(false, cx);
        });

        let terminal_id = TerminalId::new();
        self.set_last_created_entry_kind_from_user_action(AgentPanelEntryKind::Terminal, cx);
        self.insert_terminal(
            terminal_id,
            None,
            terminal_view,
            working_directory,
            custom_title,
            initial_title,
            None,
            true,
            true,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        true
    }

    fn handle_drop(
        &mut self,
        paths: Vec<ProjectPath>,
        added_worktrees: Vec<Entity<Worktree>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &self.base_view {
            BaseView::AgentThread { conversation_view } => {
                conversation_view.update(cx, |conversation_view, cx| {
                    conversation_view.insert_dragged_files(paths, added_worktrees, window, cx);
                });
            }
            BaseView::Terminal { terminal_id } => {
                let resolved = paths
                    .iter()
                    .filter_map(|path| self.project.read(cx).absolute_path(path, cx))
                    .collect::<Vec<_>>();
                if self
                    .terminals
                    .get(terminal_id)
                    .is_some_and(|terminal| terminal.provider.is_some())
                    && resolved.len() != paths.len()
                {
                    Self::show_deferred_toast(
                        &self.workspace,
                        crate::message_editor::context::unavailable(),
                        cx,
                    );
                    return;
                }
                if !resolved.is_empty() {
                    self.paste_paths(*terminal_id, &resolved, window, cx);
                }
            }
            BaseView::Uninitialized => {}
        }
    }

    fn key_context(&self, cx: &App) -> KeyContext {
        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("AgentPanel");
        key_context
    }
}

impl Render for AgentPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.showing_history
            && !self.agent_workspace_active
            && let Some(multi) = window.root::<MultiWorkspace>().flatten()
            && let Some(sidebar) = multi.read(cx).sidebar()
        {
            return div()
                .size_full()
                .track_focus(&self.focus_handle)
                .child(sidebar.to_any())
                .into_any_element();
        }
        // WARNING: Changes to this element hierarchy can have
        // non-obvious implications to the layout of children.
        //
        // If you need to change it, please confirm:
        // - The message editor expands (cmd-option-esc) correctly
        // - When expanded, the buttons at the bottom of the panel are displayed correctly
        // - Font size works as expected and can be changed with cmd-+/cmd-
        // - Scrolling in all views works as expected
        // - Files can be dropped into the panel
        let content =
            v_flex()
                .key_context(self.key_context(cx))
                .relative()
                .size_full()
                .justify_between()
                .track_focus(&self.focus_handle)
                .bg(cx.theme().colors().panel_background)
                .when(self.agent_workspace_active, |this| {
                    this.bg(cx.theme().colors().editor_background)
                })
                .on_action(cx.listener(|this, action: &NewThread, window, cx| {
                    this.new_thread(action, window, cx);
                }))
                .on_action(cx.listener(|this, _: &NewTerminalThread, window, cx| {
                    cx.stop_propagation();
                    this.new_terminal(None, AgentThreadSource::AgentPanel, window, cx);
                }))
                .on_action(cx.listener(|this, _: &RenameSelectedThread, window, cx| {
                    let Some(terminal_id) = this.active_terminal_id() else {
                        return;
                    };
                    this.edit_terminal_title(terminal_id, window, cx);
                }))
                .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                    this.open_configuration(window, cx);
                }))
                .on_action(cx.listener(Self::open_active_thread_as_markdown))
                .on_action(cx.listener(Self::manage_skills))
                .on_action(cx.listener(Self::toggle_options_menu))
                .on_action(cx.listener(Self::increase_font_size))
                .on_action(cx.listener(Self::decrease_font_size))
                .on_action(cx.listener(Self::reset_font_size))
                .on_action(cx.listener(Self::toggle_zoom))
                .on_action(cx.listener(Self::toggle_terminal_thread_search))
                .on_action(cx.listener(|this, _: &ReauthenticateAgent, window, cx| {
                    if let Some(conversation_view) = this.active_conversation_view() {
                        conversation_view.update(cx, |conversation_view, cx| {
                            conversation_view.reauthenticate(window, cx)
                        })
                    }
                }))
                .on_action(cx.listener(|this, _: &LogoutAgent, window, cx| {
                    if let Some(conversation_view) = this.active_conversation_view() {
                        conversation_view.update(cx, |conversation_view, cx| {
                            conversation_view.logout(window, cx)
                        })
                    }
                }))
                .map(|parent| {
                    if !self.agent_workspace_active {
                        return parent.child(self.render_toolbar(window, cx));
                    }
                    parent.child(div().w_full().flex_none().h(px(40.)).child(
                        gpui::container_query(cx.processor(
                            |panel, size: gpui::Size<Pixels>, window, cx| {
                                let view =
                                    panel.active_conversation_view().and_then(|conversation| {
                                        conversation.read(cx).active_thread().cloned()
                                    });
                                let width = view.as_ref().and_then(|view| {
                                    view.read(cx).session_width(size.width, window)
                                });
                                let controls =
                                    h_flex()
                                        .flex_none()
                                        .h_full()
                                        .gap_1()
                                        .pr_3()
                                        .when_some(width, |row, width| {
                                            row.debug_selector(|| "session-tabs".into())
                                                .w(width)
                                                .pl_2()
                                                .border_l_1()
                                                .border_color(cx.theme().colors().border_variant)
                                                .children(view.as_ref().and_then(|view| {
                                                    view.update(cx, |view, cx| {
                                                        view.render_session_tabs(cx)
                                                    })
                                                }))
                                        })
                                        .when_some(view, |row, view| {
                                            row.child(view.update(cx, |view, cx| {
                                                view.render_details_toggle(cx)
                                            }))
                                        })
                                        .children(panel.render_agent_editor_toggle(cx));
                                h_flex()
                                    .size_full()
                                    .child(
                                        div()
                                            .h_full()
                                            .min_w_0()
                                            .flex_1()
                                            .child(panel.render_toolbar(window, cx)),
                                    )
                                    .child(controls)
                            },
                        )),
                    ))
                })
                .children(self.render_new_user_onboarding(window, cx))
                .map(|parent| match self.visible_surface() {
                    VisibleSurface::Uninitialized if !self.has_open_project(cx) => {
                        parent.child(self.render_no_project_state(cx))
                    }
                    VisibleSurface::Uninitialized => parent,
                    VisibleSurface::AgentThread(conversation_view) => parent
                        .child(conversation_view.clone())
                        .child(self.render_drag_target(cx)),
                    VisibleSurface::Terminal(terminal_view) => {
                        let search_bar = self
                            .active_terminal_id()
                            .and_then(|terminal_id| self.terminals.get(&terminal_id))
                            .and_then(|terminal| terminal.search_bar.clone());
                        let paired = self.active_terminal_id().and_then(|id| {
                            self.terminals
                                .get(&id)?
                                .pairing
                                .as_ref()
                                .map(|(label, _)| (id, label.clone()))
                        });
                        let terminal_content =
                            v_flex()
                                .size_full()
                                .when_some(paired, |this, (id, label)| {
                                    this.child(
                                        h_flex()
                                            .justify_between()
                                            .flex_wrap()
                                            .px_2()
                                            .py_1()
                                            .gap_1()
                                            .child(
                                                Label::new(format!(
                                                    "{} · {label}",
                                                    ui::t("IDE overview · Ask every time")
                                                ))
                                                .size(LabelSize::Small)
                                                .color(Color::Muted),
                                            )
                                            .child(
                                                Button::new(
                                                    "revoke-claude-terminal",
                                                    ui::t("Revoke pairing"),
                                                )
                                                .size(ButtonSize::Compact)
                                                .tab_index(0isize)
                                                .on_click(cx.listener(move |panel, _, _, cx| {
                                                    if let Some(terminal) =
                                                        panel.terminals.get_mut(&id)
                                                    {
                                                        terminal.pairing.take();
                                                    }
                                                    cx.notify();
                                                })),
                                            ),
                                    )
                                })
                                .when_some(search_bar, |this, search_bar| {
                                    this.when(!search_bar.read(cx).is_dismissed(), |this| {
                                        this.child(
                                            v_flex()
                                                .group("toolbar")
                                                .relative()
                                                .py(DynamicSpacing::Base06.rems(cx))
                                                .px(DynamicSpacing::Base08.rems(cx))
                                                .border_b_1()
                                                .border_color(cx.theme().colors().border_variant)
                                                .bg(cx.theme().colors().toolbar_background)
                                                .child(search_bar),
                                        )
                                    })
                                })
                                .child(terminal_view.clone());

                        parent
                            .child(terminal_content)
                            .child(self.render_drag_target(cx))
                    }
                })
                .children(self.render_trial_end_upsell(window, cx));

        match self.visible_font_size() {
            WhichFontSize::AgentFont => {
                let theme_settings = ThemeSettings::get_global(cx);
                WithRemSize::new(theme_settings.agent_ui_font_size(cx))
                    .size_full()
                    .font_family(theme_settings.agent_ui_font_family().clone())
                    .child(content)
                    .into_any()
            }
            _ => content.into_any(),
        }
    }
}

struct OnboardingUpsell;

impl Dismissable for OnboardingUpsell {
    const KEY: &'static str = "dismissed-trial-upsell";
}

struct TrialEndUpsell;

impl Dismissable for TrialEndUpsell {
    const KEY: &'static str = "dismissed-trial-end-upsell";
}

/// Test-only helper methods
#[cfg(any(test, feature = "test-support"))]
impl AgentPanel {
    pub fn test_new(workspace: &Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new(workspace, window, cx)
    }

    pub fn test_close_external_thread(
        &mut self,
        id: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_external_thread(id, window, cx);
    }

    pub fn test_handoff(
        source: &Entity<ConversationView>,
        target: &Entity<Workspace>,
        choice: NewThreadChoice,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<()> {
        let dirs = target.read(cx).project().read(cx).default_path_list(cx);
        Self::handoff(&source.downgrade(), target, choice, dirs, window, cx)
    }

    /// Drops a thread's `ConversationView` from `retained_threads` without
    /// deleting its metadata or kvp state. Simulates the post-restart
    pub fn test_unload_retained_thread(&mut self, id: ThreadId) -> bool {
        self.remove_retained_thread(&id).is_some()
    }

    /// Opens an external thread using an arbitrary AgentServer.
    ///
    /// This is a test-only helper that allows visual tests and integration tests
    /// to inject a stub server without modifying production code paths.
    /// Not compiled into production builds.
    pub fn open_external_thread_with_server(
        &mut self,
        server: Rc<dyn AgentServer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ext_agent = Agent::Custom {
            id: server.agent_id(),
        };

        let thread = self.create_agent_thread_with_server(
            ext_agent,
            Some(server),
            None,
            None,
            None,
            None,
            None,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        self.set_base_view(thread.into(), true, window, cx);
    }

    /// Opens a restored external thread with an arbitrary AgentServer and
    /// a specific `resume_session_id` — as if we just restored from the KVP.
    ///
    /// Test-only helper. Not compiled into production builds.
    pub fn open_restored_thread_with_server(
        &mut self,
        server: Rc<dyn AgentServer>,
        resume_session_id: acp_v2::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ext_agent = Agent::Custom {
            id: server.agent_id(),
        };

        // The panel addresses threads by `ThreadId` after the draft work;
        // map the test-provided `session_id` back through the metadata
        // store so this helper still resumes the right thread.
        let resume_thread_id = ThreadMetadataStore::try_global(cx).and_then(|store| {
            store
                .read(cx)
                .entry_by_session(&resume_session_id)
                .map(|m| m.thread_id)
        });

        let thread = self.create_agent_thread_with_server(
            ext_agent,
            Some(server),
            resume_thread_id,
            None,
            None,
            None,
            None,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        self.set_base_view(thread.into(), true, window, cx);
    }

    /// Returns the currently active thread view, if any.
    ///
    /// This is a test-only accessor that exposes the private `active_thread_view()`
    /// method for test assertions. Not compiled into production builds.
    pub fn active_thread_view_for_tests(&self) -> Option<&Entity<ConversationView>> {
        self.active_conversation_view()
    }

    /// Creates a draft thread using a stub server and sets it as the active view.
    #[cfg(any(test, feature = "test-support"))]
    pub fn open_draft_with_server(
        &mut self,
        server: Rc<dyn AgentServer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ext_agent = Agent::Custom {
            id: server.agent_id(),
        };
        let thread = self.create_agent_thread_with_server(
            ext_agent,
            Some(server),
            None,
            None,
            None,
            None,
            None,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        self.draft_thread = Some(thread.conversation_view.clone());
        self.set_base_view(thread.into(), true, window, cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn insert_test_terminal(
        &mut self,
        title: impl Into<String>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<TerminalId> {
        let terminal_id = TerminalId::new();
        self.set_last_created_entry_kind_from_user_action(AgentPanelEntryKind::Terminal, cx);
        self.insert_display_only_terminal(
            terminal_id,
            None,
            None,
            Some(SharedString::from(title.into())),
            None,
            None,
            focus,
            focus,
            true,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        )?;
        Ok(terminal_id)
    }

    pub fn insert_test_agent_terminal(
        &mut self,
        agent: Agent,
        title: impl Into<String>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<TerminalId> {
        let Agent::NativeRuntime(provider) = agent else {
            anyhow::bail!("Agent terminal fixtures require a CLI provider")
        };
        let id = TerminalId::new();
        self.insert_display_only_terminal(
            id,
            Some(provider),
            self.project.read(cx).first_project_directory(cx),
            Some(SharedString::from(title.into())),
            None,
            None,
            focus,
            focus,
            false,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        )?;
        Ok(id)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn restore_test_terminal(
        &mut self,
        metadata: TerminalThreadMetadata,
        focus: bool,
        source: AgentThreadSource,
        workspace: Option<&Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        if self.has_terminal(metadata.terminal_id) {
            self.activate_terminal(metadata.terminal_id, focus, window, cx);
            return Ok(());
        }

        if !self.supports_terminal(cx) {
            return Ok(());
        }

        let working_directory = self.terminal_restore_working_directory(&metadata, workspace, cx);
        let initial_title = Self::terminal_restore_initial_title(&metadata);
        self.insert_display_only_terminal(
            metadata.terminal_id,
            None,
            working_directory,
            metadata.custom_title.clone(),
            initial_title,
            Some(metadata.created_at),
            true,
            focus,
            true,
            source,
            window,
            cx,
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    fn build_display_only_terminal(&self, cx: &mut Context<Self>) -> Entity<terminal::Terminal> {
        let settings = TerminalSettings::get_global(cx).clone();
        let path_style = self.project.read(cx).path_style(cx);
        let builder = terminal::TerminalBuilder::new_display_only(
            settings.cursor_shape,
            settings.alternate_scroll,
            settings.max_scroll_history_lines,
            cx.entity_id().as_u64(),
            cx.background_executor(),
            path_style,
        );
        cx.new(|cx| builder.subscribe(cx))
    }

    #[cfg(any(test, feature = "test-support"))]
    fn insert_display_only_terminal(
        &mut self,
        terminal_id: TerminalId,
        provider: Option<NativeProvider>,
        working_directory: Option<PathBuf>,
        custom_title: Option<SharedString>,
        initial_title: Option<SharedString>,
        created_at: Option<DateTime<Utc>>,
        select: bool,
        focus: bool,
        run_init_command: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let init_command = Self::terminal_init_command(run_init_command, cx);
        let terminal = self.build_display_only_terminal(cx);
        let terminal_for_init_command = terminal.clone();
        let terminal_view = cx.new(|cx| {
            let mut view = TerminalView::new(
                terminal,
                self.workspace.clone(),
                self.workspace_id,
                self.project.downgrade(),
                window,
                cx,
            );
            view.set_show_workspace_actions(false, cx);
            view
        });
        self.insert_terminal(
            terminal_id,
            provider,
            terminal_view,
            working_directory,
            custom_title,
            initial_title,
            created_at,
            select,
            focus,
            source,
            window,
            cx,
        );
        Self::write_terminal_init_command(&terminal_for_init_command, init_command, cx);
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn emit_test_terminal_bell(&mut self, terminal_id: TerminalId, cx: &mut Context<Self>) {
        let Some(terminal_entity) = self
            .terminals
            .get(&terminal_id)
            .map(|terminal| terminal.view.read(cx).terminal().clone())
        else {
            return;
        };
        terminal_entity.update(cx, |_terminal, cx| {
            cx.emit(TerminalEvent::Bell);
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn emit_test_terminal_close(&mut self, terminal_id: TerminalId, cx: &mut Context<Self>) {
        let Some(terminal_entity) = self
            .terminals
            .get(&terminal_id)
            .map(|terminal| terminal.view.read(cx).terminal().clone())
        else {
            return;
        };
        terminal_entity.update(cx, |_terminal, cx| {
            cx.emit(TerminalEvent::CloseTerminal);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NewWorktreeBranchTarget;
    use crate::conversation_view::tests::{StubAgentServer, init_test};
    use crate::test_support::{
        active_session_id, active_thread_id, open_thread_with_connection,
        open_thread_with_custom_connection, register_test_sidebar, send_message,
    };
    use acp_thread::{AgentConnection, StubAgentConnection, ThreadStatus};
    use action_log::ActionLog;
    use agent_client_protocol::v1::schema as acp;
    use anyhow::{Result, anyhow};
    use feature_flags::FeatureFlagAppExt;
    use fs::FakeFs;
    use gpui::{App, Modifiers, TestAppContext, UpdateGlobal, VisualTestContext, px, size};
    use parking_lot::Mutex;
    use project::{Project, WorktreePaths};
    use settings::{SettingsStore, WorkingDirectory};
    use std::any::Any;

    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Instant;

    fn install_custom_agent(id: &str, cx: &mut App) {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |content| {
                content.agent_servers.get_or_insert_default().insert(
                    id.to_string(),
                    settings::CustomAgentServerSettings::Custom {
                        path: PathBuf::from("/usr/bin/fake-agent"),
                        args: Vec::new(),
                        env: Default::default(),
                        default_mode: None,
                        default_config_options: Default::default(),
                        favorite_config_option_values: Default::default(),
                    },
                );
            });
        });
    }

    fn uninstall_custom_agent(id: &str, cx: &mut App) {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |content| {
                if let Some(agent_servers) = content.agent_servers.as_mut() {
                    agent_servers.remove(id);
                }
            });
        });
    }

    #[test]
    fn test_is_known_terminal_agent_command() {
        assert!(is_known_terminal_agent_command("claude"));
        assert!(is_known_terminal_agent_command("codex"));
        assert!(!is_known_terminal_agent_command("cargo"));
        assert!(!is_known_terminal_agent_command("internal-agent"));
    }

    #[test]
    fn test_terminal_program_reports_known_agent_transitions() {
        let mut last_observed_program = None;

        assert_eq!(
            terminal_program_to_report(&mut last_observed_program, Some("codex".to_string())),
            Some("codex".to_string())
        );
        assert_eq!(
            terminal_program_to_report(&mut last_observed_program, Some("codex".to_string())),
            None
        );
        assert_eq!(
            terminal_program_to_report(&mut last_observed_program, Some("zsh".to_string())),
            None
        );
        assert_eq!(
            terminal_program_to_report(
                &mut last_observed_program,
                Some("customer-data-export".to_string())
            ),
            None
        );
        assert_eq!(
            terminal_program_to_report(&mut last_observed_program, Some("codex".to_string())),
            Some("codex".to_string())
        );
        assert_eq!(
            terminal_program_to_report(&mut last_observed_program, None),
            None
        );
        assert_eq!(
            terminal_program_to_report(&mut last_observed_program, Some("codex".to_string())),
            Some("codex".to_string())
        );
    }

    #[derive(Clone, Default)]
    struct SessionTrackingConnection {
        next_session_number: Arc<Mutex<usize>>,
        sessions: Arc<Mutex<HashSet<acp_v2::SessionId>>>,
    }

    impl SessionTrackingConnection {
        fn new() -> Self {
            Self::default()
        }

        fn create_session(
            self: Rc<Self>,
            session_id: acp_v2::SessionId,
            project: Entity<Project>,
            work_dirs: PathList,
            title: Option<SharedString>,
            cx: &mut App,
        ) -> Entity<AcpThread> {
            self.sessions.lock().insert(session_id.clone());

            let action_log = cx.new(|_| ActionLog::new(project.clone()));
            cx.new(|cx| {
                AcpThread::new(
                    None,
                    title,
                    Some(work_dirs),
                    self,
                    project,
                    action_log,
                    session_id,
                    watch::Receiver::constant(
                        acp_v2::PromptCapabilities::new()
                            .image(acp_v2::PromptImageCapabilities::new())
                            .audio(acp_v2::PromptAudioCapabilities::new())
                            .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                    ),
                    cx,
                )
            })
        }
    }

    impl AgentConnection for SessionTrackingConnection {
        fn agent_id(&self) -> AgentId {
            agent::ZED_AGENT_ID.clone()
        }

        fn telemetry_id(&self) -> SharedString {
            "session-tracking-test".into()
        }

        fn new_session(
            self: Rc<Self>,
            project: Entity<Project>,
            work_dirs: PathList,
            cx: &mut App,
        ) -> Task<Result<Entity<AcpThread>>> {
            let session_id = {
                let mut next_session_number = self.next_session_number.lock();
                let session_id = acp_v2::SessionId::new(format!(
                    "session-tracking-session-{}",
                    *next_session_number
                ));
                *next_session_number += 1;
                session_id
            };
            let thread = self.create_session(session_id, project, work_dirs, None, cx);
            Task::ready(Ok(thread))
        }

        fn supports_load_session(&self) -> bool {
            true
        }

        fn load_session(
            self: Rc<Self>,
            session_id: acp_v2::SessionId,
            project: Entity<Project>,
            work_dirs: PathList,
            title: Option<SharedString>,
            cx: &mut App,
        ) -> Task<Result<Entity<AcpThread>>> {
            let thread = self.create_session(session_id, project, work_dirs, title, cx);
            thread.update(cx, |thread, cx| {
                thread
                    .handle_session_update(
                        acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(
                            "Restored user message".into(),
                        )),
                        cx,
                    )
                    .expect("restored user message should be applied");
                thread
                    .handle_session_update(
                        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                            "Restored assistant message".into(),
                        )),
                        cx,
                    )
                    .expect("restored assistant message should be applied");
            });
            Task::ready(Ok(thread))
        }

        fn supports_close_session(&self) -> bool {
            true
        }

        fn close_session(
            self: Rc<Self>,
            session_id: &acp_v2::SessionId,
            _cx: &mut App,
        ) -> Task<Result<()>> {
            self.sessions.lock().remove(session_id);
            Task::ready(Ok(()))
        }

        fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
            &[]
        }

        fn authenticate(
            &self,
            _method_id: acp_v2::AuthMethodId,
            _cx: &mut App,
        ) -> Task<Result<()>> {
            Task::ready(Ok(()))
        }

        fn prompt(
            &self,
            params: acp_v2::PromptRequest,
            _cx: &mut App,
        ) -> Task<Result<acp::PromptResponse>> {
            let session_id = params.session_id;
            if !self.sessions.lock().contains(&session_id) {
                return Task::ready(Err(anyhow!("Session not found")));
            }

            Task::ready(Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)))
        }

        fn cancel(&self, _session_id: &acp_v2::SessionId, _cx: &mut App) -> anyhow::Result<()> {
            Ok(())
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    #[gpui::test]
    async fn test_clicking_tool_call_output_keeps_agent_panel_focused_and_zoomed(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        cx.simulate_resize(size(px(900.), px(700.)));

        let connection = StubAgentConnection::new();
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.focus_panel::<AgentPanel>(window, cx);
            panel
        });
        open_thread_with_connection(&panel, connection.clone(), cx);

        let session_id = active_session_id(&panel, cx);
        let tool_call_id = acp_v2::ToolCallId::new("tool-call-output-focus-regression");
        cx.update(|_window, cx| {
            connection.send_update(
                session_id.clone(),
                acp::SessionUpdate::ToolCall(
                    acp::ToolCall::new(acp::ToolCallId::new(tool_call_id.0.clone()), "Read file")
                        .kind(acp::ToolKind::Fetch)
                        .status(acp::ToolCallStatus::InProgress),
                ),
                cx,
            );
            connection.send_update(
                session_id,
                acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(
                    acp::ToolCallId::new(tool_call_id.0.clone()),
                    acp::ToolCallUpdateFields::new()
                        .status(acp::ToolCallStatus::Completed)
                        .content(vec![acp::ToolCallContent::Content(acp::Content::new(
                            acp::ContentBlock::Text(acp::TextContent::new(
                                "tool output text".to_string(),
                            )),
                        ))]),
                )),
                cx,
            );
        });
        cx.run_until_parked();

        let thread_view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        thread_view.update(cx, |thread_view, cx| {
            thread_view.entry_view_state.update(cx, |state, _cx| {
                state.expand_tool_call(tool_call_id);
            });
            cx.notify();
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_zoom(&ToggleZoom, window, cx);
        });

        // The thread receives only tool-call updates, so entry index 0 should remain stable.
        let output_bounds = cx
            .debug_bounds("tool-call-output-0-0")
            .expect("tool call output should be rendered");
        cx.simulate_click(output_bounds.center(), Modifiers::default());
        cx.run_until_parked();

        panel.update_in(cx, |panel, window, cx| {
            assert!(
                panel.focus_handle(cx).contains_focused(window, cx),
                "clicking tool call output should keep focus within the agent panel"
            );
            assert!(
                panel.is_zoomed(window, cx),
                "clicking tool call output should not close Zen Mode"
            );
        });

        let title_editor_focus_handle = panel.read_with(cx, |panel, cx| {
            panel
                .active_thread_view(cx)
                .expect("active thread view should be present")
                .read(cx)
                .title_editor
                .focus_handle(cx)
        });
        cx.update(|window, cx| {
            title_editor_focus_handle.focus(window, cx);
        });
        cx.run_until_parked();

        panel.update_in(cx, |panel, window, cx| {
            assert!(
                panel.focus_handle(cx).contains_focused(window, cx),
                "focusing the thread title editor should keep focus within the agent panel"
            );
            assert!(
                panel.is_zoomed(window, cx),
                "focusing the thread title editor should not close Zen Mode"
            );
        });
    }

    #[gpui::test]
    async fn test_resubmitting_edited_message_keeps_zoomed_agent_panel_open(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        cx.simulate_resize(size(px(900.), px(700.)));

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("Response".into()),
        )]);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.focus_panel::<AgentPanel>(window, cx);
            panel
        });
        open_thread_with_connection(&panel, connection.clone(), cx);
        send_message(&panel, cx);

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_zoom(&ToggleZoom, window, cx);
        });
        cx.run_until_parked();

        let thread_view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let user_message_editor = thread_view.read_with(cx, |thread_view, cx| {
            thread_view
                .entry_view_state
                .read(cx)
                .entry(0)
                .unwrap()
                .message_editor()
                .unwrap()
                .clone()
        });
        cx.focus(&user_message_editor);
        cx.run_until_parked();
        user_message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Edited message", window, cx);
        });

        connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("New response".into()),
        )]);
        user_message_editor.update_in(cx, |_editor, window, cx| {
            window.dispatch_action(Box::new(zed_actions::agent::Chat), cx);
        });
        cx.update(|window, cx| window.blur(cx));
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            let position = panel.read(cx).position(window, cx);
            assert!(
                workspace.dock_at_position(position).read(cx).is_open(),
                "resubmitting an edited message should not hide the agent panel"
            );
            assert!(
                panel.read(cx).is_zoomed(window, cx),
                "resubmitting an edited message should not close Zen Mode"
            );
            assert!(
                panel.read(cx).focus_handle(cx).contains_focused(window, cx),
                "focus should stay within the agent panel after resubmitting"
            );
        });
    }

    #[gpui::test]
    async fn test_active_thread_serialize_and_load_round_trip(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        // Create a MultiWorkspace window with two workspaces.
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project_a", json!({ "file.txt": "" }))
            .await;
        let project_a = Project::test(fs.clone(), [Path::new("/project_a")], cx).await;
        let project_b = Project::test(fs, [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));

        let workspace_a = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        let workspace_b = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project_b.clone(), window, cx)
            })
            .unwrap();

        workspace_a.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        workspace_b.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        // Set up workspace A: with an active thread.
        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        panel_a.update_in(cx, |panel, window, cx| {
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::default_response()),
                window,
                cx,
            );
        });

        cx.run_until_parked();

        panel_a.read_with(cx, |panel, cx| {
            assert!(
                panel.active_agent_thread(cx).is_some(),
                "workspace A should have an active thread after connection"
            );
        });

        send_message(&panel_a, cx);

        let agent_type_a = panel_a.read_with(cx, |panel, _cx| panel.selected_agent.clone());

        // Set up workspace B: ClaudeCode, no active thread.
        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        cx.update(|_window, cx| install_custom_agent("claude-acp", cx));
        panel_b.update(cx, |panel, _cx| {
            panel.selected_agent = Agent::Custom {
                id: "claude-acp".into(),
            };
        });

        // Serialize both panels.
        panel_a.update(cx, |panel, cx| panel.serialize(cx));
        panel_b.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        let workspace_a_id = workspace_a
            .read_with(cx, |workspace, _cx| workspace.database_id())
            .expect("workspace A should have a database id");
        let kvp = cx.update(|_window, cx| KeyValueStore::global(cx));
        let serialized_a: SerializedAgentPanel = cx
            .background_spawn(async move { read_serialized_panel(workspace_a_id, &kvp) })
            .await
            .expect("workspace A should serialize panel state");
        assert!(
            serialized_a.last_active_thread.is_some(),
            "active thread should be the thread restore target"
        );
        assert!(
            serialized_a.last_active_terminal_id.is_none(),
            "active thread serialization should not also include a terminal restore target"
        );

        cx.update(|_window, cx| {
            ThreadMetadataStore::init_global(cx);
        });

        // Load fresh panels for each workspace and verify independent state.
        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_a = AgentPanel::load(workspace_a.downgrade(), async_cx)
            .await
            .expect("panel A load should succeed");
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_b = AgentPanel::load(workspace_b.downgrade(), async_cx)
            .await
            .expect("panel B load should succeed");
        cx.run_until_parked();

        // Workspace A should restore its thread and agent type
        loaded_a.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, agent_type_a,
                "workspace A agent type should be restored"
            );
            assert!(
                panel.active_conversation_view().is_some(),
                "workspace A should have its active thread restored"
            );
        });

        // Workspace B should restore its own agent type but have no active thread.
        loaded_b.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent,
                Agent::Custom {
                    id: "claude-acp".into()
                },
                "workspace B agent type should be restored"
            );
            assert!(
                panel.active_conversation_view().is_none(),
                "workspace B should have no active thread when it had no prior conversation"
            );
        });
    }

    #[gpui::test]
    async fn test_active_terminal_serialize_and_load_round_trip(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            TerminalThreadMetadataStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.activate_new_thread(false, AgentThreadSource::AgentPanel, window, cx);
        });
        let terminal_id = panel
            .update_in(cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", true, window, cx)
            })
            .expect("test terminal should be inserted");
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        let workspace_id = workspace
            .read_with(cx, |workspace, _cx| workspace.database_id())
            .expect("workspace should have a database id");
        let kvp = cx.update(|_window, cx| KeyValueStore::global(cx));
        let serialized: SerializedAgentPanel = cx
            .background_spawn(async move { read_serialized_panel(workspace_id, &kvp) })
            .await
            .expect("workspace should serialize panel state");
        assert_eq!(
            serialized.last_active_terminal_id,
            Some(terminal_id.to_key_string())
        );
        assert!(
            serialized.last_active_thread.is_none(),
            "active terminal serialization should not also include a thread restore target"
        );

        cx.update(|_window, cx| {
            TerminalThreadMetadataStore::init_global(cx);
        });
        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        for _ in 0..8 {
            cx.run_until_parked();
        }

        loaded.read_with(cx, |panel, cx| {
            assert_eq!(panel.active_terminal_id(), Some(terminal_id));
            assert!(
                panel.active_conversation_view().is_none(),
                "the restored terminal should remain active instead of falling back to a draft"
            );
            assert!(
                panel
                    .terminals(cx)
                    .into_iter()
                    .any(|terminal| terminal.id == terminal_id),
                "active terminal metadata should be restored into the loaded panel"
            );
        });
    }

    #[gpui::test]
    async fn test_terminal_restore_working_directory_does_not_read_leased_workspace(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);

            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .terminal
                        .get_or_insert_default()
                        .project
                        .working_directory = Some(WorkingDirectory::AlwaysHome);
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        project.update(cx, |project, _cx| {
            project.mark_as_collab_for_testing();
        });
        project.read_with(cx, |project, _cx| {
            assert!(project.is_remote());
        });

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .expect("multi workspace should have an active workspace");
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        assert_eq!(
            workspace.read_with(cx, |workspace, cx| {
                terminal_view::default_working_directory(workspace, cx)
            }),
            None
        );

        let metadata = TerminalThreadMetadata {
            terminal_id: TerminalId::new(),
            title: "Dev Server".into(),
            custom_title: None,
            created_at: Utc::now(),
            worktree_paths: project.read_with(cx, |project, cx| project.worktree_paths(cx)),
            remote_connection: None,
            working_directory: None,
        };
        assert_eq!(metadata.working_directory, None);

        let working_directory = workspace.update_in(cx, |workspace, _window, cx| {
            panel
                .read(cx)
                .terminal_restore_working_directory(&metadata, Some(workspace), cx)
        });

        assert_eq!(working_directory, None);
    }

    #[gpui::test]
    async fn test_agent_workspace_preserves_terminal_and_pending_restore(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        panel.update_in(&mut cx, |panel, window, cx| {
            let pending = TerminalId::new();
            panel.pending_terminal_spawn = Some(pending);
            panel.set_agent_workspace_active(true, window, cx);
            assert!(panel.active_conversation_view().is_none());
            assert_eq!(panel.pending_terminal_spawn, Some(pending));
            panel.pending_terminal_spawn = None;
            let terminal = panel
                .insert_test_terminal("Shell", true, window, cx)
                .expect("terminal");
            panel.set_agent_workspace_active(false, window, cx);
            panel.set_agent_workspace_active(true, window, cx);
            assert_eq!(panel.active_terminal_id(), Some(terminal));
            assert_eq!(panel.terminals(cx).len(), 1);
        });
    }

    #[gpui::test]
    async fn terminal_request_stays_unique_until_resolved(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        trust_fixture(&mut cx);
        panel.update_in(&mut cx, |panel, window, cx| {
            let provider = NativeProvider::Codex;
            panel.new_agent_terminal(provider, AgentThreadSource::AgentPanel, window, cx);
            let request = panel.pending_terminal_spawn.expect("first launch");
            panel.new_agent_terminal(provider, AgentThreadSource::AgentPanel, window, cx);
            assert_eq!(panel.pending_terminal_spawn, Some(request));
            // Keep the competing Chat action on GPUI's test executor. A native
            // Chat would resolve the fake project path on a real filesystem worker.
            panel.selected_agent = Agent::Stub;
            panel.activate_new_chat(true, AgentThreadSource::AgentPanel, window, cx);
            assert!(panel.pending_terminal_spawn.is_none());
        });
        cx.run_until_parked();
        panel.read_with(&cx, |panel, cx| {
            assert!(panel.terminals(cx).is_empty());
            assert!(panel.terminal_preferences.is_empty());
            assert_eq!(panel.selected_agent(cx), Agent::Stub);
            assert!(
                panel
                    .connection_store
                    .read(cx)
                    .entry(&Agent::default())
                    .is_none()
            );
        });
    }

    #[gpui::test]
    async fn handoff_excludes_assistant_only_text_and_rejects_binary_text(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let thread = panel.read_with(&cx, |panel, cx| {
            panel.active_agent_thread(cx).expect("source")
        });
        thread.update(&mut cx, |thread, cx| {
            thread
                .upsert_user_message(
                    acp_v2::UserMessage::new("private").content(vec![acp_v2::ContentBlock::Text(
                        acp_v2::TextContent::new("for the model alone").annotations(
                            acp_v2::Annotations::new().audience(vec![acp_v2::Role::Assistant]),
                        ),
                    )]),
                    cx,
                )
                .expect("assistant only");
            assert!(handoff_content(thread).is_none());
            thread
                .upsert_user_message(
                    acp_v2::UserMessage::new("binary").content(vec!["a\0b".into()]),
                    cx,
                )
                .expect("binary");
            assert!(handoff_content(thread).is_none());
            let large = "多".repeat(HANDOFF_TEXT_LIMIT);
            thread
                .upsert_user_message(
                    acp_v2::UserMessage::new("long").content(vec![large.clone().into()]),
                    cx,
                )
                .expect("long visible input");
            let Some(AgentInitialContent::ContentBlock {
                blocks,
                auto_submit: false,
            }) = handoff_content(thread)
            else {
                panic!("expected an editable truncated draft");
            };
            let [acp_v2::ContentBlock::Text(block)] = blocks.as_slice() else {
                panic!("expected plain text");
            };
            assert!(block.text.len() <= HANDOFF_TEXT_LIMIT && block.text.ends_with('…'));
            thread
                .upsert_user_message(
                    acp_v2::UserMessage::new("sensitive")
                        .content(vec![format!("{large}\npassword=fixture").into()]),
                    cx,
                )
                .expect("sensitive suffix");
            assert!(handoff_content(thread).is_none());
        });
    }

    #[gpui::test]
    async fn selecting_an_open_cli_restores_its_brand_without_restarting_it(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        panel.update_in(&mut cx, |panel, window, cx| {
            let first = panel
                .insert_test_agent_terminal(
                    Agent::NativeRuntime(NativeProvider::Claude),
                    "Claude Code",
                    true,
                    window,
                    cx,
                )
                .expect("first terminal");
            panel
                .insert_test_agent_terminal(
                    Agent::NativeRuntime(NativeProvider::OpenCode),
                    "OpenCode",
                    true,
                    window,
                    cx,
                )
                .expect("second terminal");
            panel.activate_terminal(first, true, window, cx);
            assert_eq!(
                panel.selected_agent(cx),
                Agent::NativeRuntime(NativeProvider::Claude)
            );
            assert!(panel.terminal_preferences.contains(&NativeProvider::Claude));
            assert!(
                panel
                    .terminals
                    .get(&first)
                    .expect("first terminal")
                    .pairing
                    .is_none()
            );
            assert_eq!(panel.terminals(cx).len(), 2);
            assert!(panel.pending_terminal_spawn.is_none());
        });
    }

    #[gpui::test]
    async fn terminal_menu_offers_new_sessions_and_separates_the_advanced_id(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        cx.update(|_, cx| install_custom_agent(agent_servers::CODEX_ID, cx));
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx);
        });
        cx.run_until_parked();
        let id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_agent_terminal(Agent::default(), "Codex", true, window, cx)
            })
            .expect("active terminal");
        cx.run_until_parked();
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.toggle_new_thread_menu(&ToggleNewThreadMenu, window, cx);
        });
        cx.run_until_parked();
        panel.read_with(&cx, |panel, _| {
            assert_eq!(panel.active_terminal_id(), Some(id))
        });
        let trigger = cx.debug_bounds("MENU_ITEM-Codex").expect("Codex menu");
        assert!(cx.debug_bounds("MENU_ITEM-codex-acp").is_none());
        cx.simulate_click(trigger.center(), Modifiers::default());
        for _ in 0..2 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
        }
        for label in if ui::is_chinese() {
            [
                "MENU_ITEM-新建对话",
                "MENU_ITEM-新建终端会话",
                "MENU_ITEM-ACP · codex-acp",
            ]
        } else {
            [
                "MENU_ITEM-New chat session",
                "MENU_ITEM-New terminal session",
                "MENU_ITEM-ACP · codex-acp",
            ]
        } {
            assert!(cx.debug_bounds(label).is_some(), "{label}");
        }
        panel.read_with(&cx, |panel, cx| {
            let store = panel.connection_store.read(cx);
            assert!(store.entry(&Agent::default()).is_none());
            assert!(
                store
                    .entry(&Agent::Custom {
                        id: agent_servers::CODEX_ID.into()
                    })
                    .is_none()
            );
            assert_eq!(panel.active_terminal_id(), Some(id));
            assert_eq!(panel.terminals(cx).len(), 1);
        });
    }

    #[gpui::test]
    async fn same_id_reinstalled_while_the_menu_is_open_requires_another_choice(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        cx.update(|_, cx| install_custom_agent("company", cx));
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx)
        });
        cx.run_until_parked();
        let previous = panel.update_in(&mut cx, |panel, window, cx| {
            panel.toggle_new_thread_menu(&ToggleNewThreadMenu, window, cx);
            panel.selected_agent(cx)
        });
        cx.run_until_parked();
        let entry = cx
            .debug_bounds("MENU_ITEM-company")
            .expect("original agent");
        cx.update(|_, cx| uninstall_custom_agent("company", cx));
        cx.run_until_parked();
        cx.update(|_, cx| install_custom_agent("company", cx));
        cx.run_until_parked();
        cx.simulate_click(entry.center(), Modifiers::none());
        cx.run_until_parked();
        panel.read_with(&cx, |panel, cx| {
            assert_eq!(panel.selected_agent(cx), previous);
            assert!(
                panel
                    .connection_store
                    .read(cx)
                    .entry(&Agent::Custom {
                        id: "company".into()
                    })
                    .is_none()
            );
        });
    }

    #[gpui::test]
    async fn fork_rejects_an_unrelated_worktree(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_, cx| install_custom_agent("stub", cx));
        let connection = StubAgentConnection::new().with_supports_load_session(true);
        let (_, thread_id) =
            open_idle_thread_with_non_loadable_connection(&panel, &connection, &mut cx);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel
                .active_agent_thread(cx)
                .expect("source")
                .update(cx, |thread, cx| {
                    thread.set_work_dirs(PathList::new(&["/other-worktree"]), cx);
                });
            panel.fork_thread(thread_id, window, cx);
        });
        cx.run_until_parked();
        assert!(connection.fork_session_calls().is_empty());
        assert_eq!(active_thread_id(&panel, &cx), thread_id);
    }

    #[gpui::test]
    async fn test_native_runtime_menu_and_legacy_name_collision(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        let id = NativeProvider::Codex.id();
        let enterprise = AgentId::new("company-codex");
        cx.update(|_, cx| {
            install_custom_agent(id.as_ref(), cx);
            install_custom_agent(enterprise.as_ref(), cx);
            install_custom_agent("codex", cx);
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx)
        });
        cx.run_until_parked();
        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(!panel.should_restore_agent(&Agent::Custom { id: id.clone() }, cx));
            panel.toggle_new_thread_menu(&ToggleNewThreadMenu, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(&cx, |workspace, cx| {
            assert!(!NewThreadChoice::External(id.clone()).available_in(workspace, cx));
            assert!(NewThreadChoice::External(enterprise.clone()).available_in(workspace, cx));
            assert!(NewThreadChoice::External("codex".into()).available_in(workspace, cx));
            assert!(!NewThreadChoice::Native.available_in(workspace, cx));
        });
        for label in [
            "MENU_ITEM-Codex",
            "MENU_ITEM-Claude Code",
            "MENU_ITEM-OpenCode",
            "MENU_ITEM-company-codex",
        ] {
            assert!(cx.debug_bounds(label).is_some(), "{label}");
        }
        for label in [
            "MENU_ITEM-Codex · App Server",
            "MENU_ITEM-Claude Code · SDK",
            "MENU_ITEM-OpenCode · Server",
            "MENU_ITEM-Luma Agent",
        ] {
            assert!(cx.debug_bounds(label).is_none());
        }
        panel.read_with(&cx, |panel, cx| {
            let store = panel.connection_store.read(cx);
            for provider in NativeProvider::ALL {
                assert!(store.entry(&Agent::NativeRuntime(provider)).is_none());
            }
            assert!(store.entry(&Agent::NativeAgent).is_none());
            assert!(store.entry(&Agent::Custom { id: enterprise }).is_none());
            assert!(store.entry(&Agent::Custom { id: "codex".into() }).is_none());
        });
    }

    #[gpui::test]
    async fn legacy_history_never_unarchives_connects_or_retargets(cx: &mut TestAppContext) {
        let (_workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        let thread_id = ThreadId::new();
        let session = acp_v2::SessionId::new("missing-legacy-record");
        let metadata = crate::thread_metadata_store::ThreadMetadata {
            thread_id,
            session_id: Some(session.clone()),
            agent_id: Agent::NativeAgent.id(),
            title: Some("Read only".into()),
            title_override: None,
            updated_at: Utc::now(),
            created_at: Some(Utc::now()),
            interacted_at: None,
            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
                "/project",
            )])),
            remote_connection: None,
            archived: true,
        };
        panel.update_in(&mut cx, |panel, window, cx| {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.save(metadata.clone(), cx);
            });
            panel.selected_agent = Agent::Stub;
            panel.load_agent_thread(
                Agent::NativeAgent,
                thread_id,
                None,
                None,
                true,
                AgentThreadSource::Sidebar,
                window,
                cx,
            );
            panel.open_thread(session, None, None, window, cx);
        });
        cx.run_until_parked();
        panel.read_with(&cx, |panel, cx| {
            assert_eq!(
                ThreadMetadataStore::global(cx).read(cx).entry(thread_id),
                Some(&metadata)
            );
            assert_eq!(panel.selected_agent(cx), Agent::Stub);
            assert!(
                panel
                    .connection_store
                    .read(cx)
                    .entry(&Agent::NativeAgent)
                    .is_none()
            );
        });
    }

    #[gpui::test]
    async fn git_actions_open_local_drafts_without_starting_a_connection(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) =
            setup_workspace_with_files(cx, json!({".git": {}, "file.txt": "one"})).await;
        trust_fixture(&mut cx);
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.focus_panel::<AgentPanel>(window, cx);
        });
        cx.run_until_parked();
        panel.update(&mut cx, |panel, cx| {
            let repository = panel
                .project
                .read(cx)
                .repositories(cx)
                .values()
                .next()
                .expect("Git fixture")
                .clone();
            repository.update(cx, |repo, cx| repo.set_as_active_repository(cx));
        });
        let actions = [
            ReviewBranchDiff {
                base_ref: "main".into(),
                diff_text: "diff --git a/file.txt b/file.txt\n+one".into(),
            }
            .boxed_clone(),
            ResolveConflictsWithAgent {
                conflicts: vec![ConflictContent {
                    file_path: "/project/file.txt".into(),
                    conflict_text: "<<<<<<< A\none\n=======\ntwo\n>>>>>>> B".into(),
                    ours_branch_name: "A".into(),
                    theirs_branch_name: "B".into(),
                }],
            }
            .boxed_clone(),
            ResolveConflictedFilesWithAgent {
                conflicted_file_paths: vec!["/project/file.txt".into()],
            }
            .boxed_clone(),
        ];
        let mut drafts = HashSet::default();
        for (index, action) in actions.into_iter().enumerate() {
            workspace.update_in(&mut cx, |_, window, cx| window.dispatch_action(action, cx));
            cx.run_until_parked();
            panel.read_with(&cx, |panel, cx| {
                let conversation = panel
                    .active_conversation_view()
                    .expect("Git draft")
                    .read(cx);
                assert_eq!(conversation.agent_key(), &Agent::default());
                assert!(conversation.root_thread(cx).is_none());
                let editor = conversation.local_draft_editor().expect("editable draft");
                assert!(!editor.read(cx).editor().read(cx).read_only(cx));
                assert!(!editor.read(cx).is_empty(cx));
                if index == 0 {
                    let blocks = editor.read(cx).draft_content_blocks_snapshot(cx);
                    assert!(blocks.iter().any(|block| matches!(block,
                        acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource { resource: acp_v2::EmbeddedResourceResource::TextResourceContents(content), .. }) if content.text.contains("+one")
                    )), "the Git diff must stay attached before connecting");
                }
                assert!(drafts.insert(conversation.thread_id));
                for key in [Agent::NativeAgent, Agent::default()] {
                    assert!(panel.connection_store.read(cx).entry(&key).is_none());
                }
            });
        }
    }

    #[gpui::test]
    async fn offline_draft_preserves_recipient_text_and_terminal_preference_on_reload(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        let workspace_id = workspace.update(&mut cx, |workspace, _| {
            workspace.set_random_database_id();
            workspace.database_id()
        });
        let agent = Agent::Custom {
            id: "missing-enterprise-connection".into(),
        };
        let (thread_id, editor) = panel.update_in(&mut cx, |panel, window, cx| {
            panel.workspace_id = workspace_id;
            panel.terminal_preferences.insert(NativeProvider::Claude);
            panel.selected_agent = agent.clone();
            panel.activate_draft(true, AgentThreadSource::AgentWorkspace, window, cx);
            let view = panel
                .active_conversation_view()
                .expect("local draft")
                .read(cx);
            (
                view.thread_id,
                view.local_draft_editor().cloned().expect("local editor"),
            )
        });
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("工作树中的草稿", window, cx)
        });
        cx.run_until_parked();
        let context = cx.update(|window, cx| window.to_async(cx));
        let restored = AgentPanel::load(workspace.downgrade(), context)
            .await
            .expect("reload");
        cx.run_until_parked();
        restored.read_with(&cx, |panel, cx| {
            assert_eq!(panel.selected_agent(cx), agent);
            assert_eq!(panel.active_thread_id(cx), Some(thread_id));
            assert_eq!(
                panel.editor_text(thread_id, cx).as_deref(),
                Some("工作树中的草稿")
            );
            assert_eq!(panel.terminal_preferences.len(), 1);
            assert!(panel.terminal_preferences.contains(&NativeProvider::Claude));
            assert!(panel.connection_store.read(cx).entry(&agent).is_none());
            assert!(
                panel
                    .connection_store
                    .read(cx)
                    .entry(&Agent::NativeAgent)
                    .is_none()
            );
            assert!(panel.terminals(cx).is_empty());
        });
    }

    #[gpui::test]
    async fn handoff_to_same_name_acp_is_editable_and_never_reaches_a_terminal(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        cx.update(|_, cx| {
            install_custom_agent("Test", cx);
            install_custom_agent("codex", cx);
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx)
        });
        cx.run_until_parked();
        let terminal = panel.update_in(&mut cx, |panel, window, cx| {
            let id = panel
                .insert_test_agent_terminal(Agent::default(), "Codex", true, window, cx)
                .expect("terminal");
            panel
                .terminals
                .get(&id)
                .expect("terminal")
                .view
                .read(cx)
                .terminal()
                .clone()
        });
        let connection = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection.clone(), &mut cx);
        connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("visible reply".into()),
        )]);
        send_message(&panel, &mut cx);
        let source = panel.read_with(&cx, |panel, _| {
            panel.active_conversation_view().expect("source").clone()
        });
        let target = Agent::Custom { id: "codex".into() };
        cx.update(|window, cx| {
            for choice in [
                NewThreadChoice::Terminal,
                NewThreadChoice::AgentTerminal(NativeProvider::Codex),
                NewThreadChoice::PairedCodexTerminal,
                NewThreadChoice::External(NativeProvider::Codex.id()),
            ] {
                assert!(AgentPanel::test_handoff(&source, &workspace, choice, window, cx).is_err());
            }
            AgentPanel::test_handoff(
                &source,
                &workspace,
                NewThreadChoice::External(target.id()),
                window,
                cx,
            )
            .expect("same-name ACP draft");
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("handoff-recipient").is_some());
        assert!(cx.debug_bounds("agent-worktree").is_some());
        let editor = panel.read_with(&cx, |panel, cx| {
            let draft = panel.active_conversation_view().expect("draft").read(cx);
            assert_eq!(draft.agent_key(), &target);
            let editor = draft.local_draft_editor().expect("draft editor").clone();
            assert!(editor.read(cx).text(cx).contains("visible reply"));
            editor
        });
        for text in ["只给选定的接收方", ""] {
            editor.update_in(&mut cx, |editor, window, cx| {
                editor.set_text(text, window, cx)
            });
            cx.run_until_parked();
            panel.read_with(&cx, |panel, cx| {
                assert_eq!(editor.read(cx).text(cx), text);
                assert_eq!(panel.selected_agent(cx), target);
                let store = panel.connection_store.read(cx);
                assert!(store.entry(&target).is_none() && store.entry(&Agent::default()).is_none());
                assert!(panel.active_agent_thread(cx).is_none());
                assert_eq!(panel.terminals(cx).len(), 1);
            });
        }
        terminal.update(&mut cx, |terminal, _| {
            assert!(terminal.take_input_log().is_empty())
        });
    }

    #[gpui::test]
    async fn test_handoff_keeps_only_visible_text_and_waits_for_user(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        cx.update(|_, cx| install_custom_agent("Test", cx));
        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let (source, thread) = panel.read_with(&cx, |panel, cx| {
            let source = panel.active_conversation_view().expect("source");
            (
                source.downgrade(),
                source.read(cx).root_thread(cx).expect("thread"),
            )
        });
        thread.update(&mut cx, |thread, cx| {
            thread
                .upsert_user_message(
                    acp_v2::UserMessage::new("flattened")
                        .content(vec!["original task and private context".into()])
                        .meta(acp_v2::Meta::from_iter([(
                            "luma.dev/replayed-input".into(),
                            json!(true),
                        )])),
                    cx,
                )
                .expect("replayed user content");
            assert!(handoff_content(thread).is_none());
            thread
                .upsert_user_message(
                    acp_v2::UserMessage::new("old").content(vec!["old task".into()]),
                    cx,
                )
                .expect("previous task");
            thread
                .upsert_user_message(
                    acp_v2::UserMessage::new("request").content(vec![
                        "new task".into(),
                        acp_v2::ContentBlock::Text(
                            acp_v2::TextContent::new("/project/hidden.rs\nunsaved editor snapshot")
                                .meta(acp_v2::Meta::from_iter([(
                                    "luma.dev/editor-context".into(),
                                    json!({"path": "hidden.rs"}),
                                )])),
                        ),
                    ]),
                    cx,
                )
                .expect("task");
            thread
                .upsert_thought(
                    acp_v2::AgentThought::new("thought").content(vec!["private".into()]),
                    cx,
                )
                .expect("thought");
            thread
                .upsert_assistant_message(
                    acp_v2::AgentMessage::new("reply").content(vec!["use this".into()]),
                    cx,
                )
                .expect("reply");
            thread
                .upsert_assistant_message(
                    acp_v2::AgentMessage::new("hidden").content(vec![acp_v2::ContentBlock::Text(
                        acp_v2::TextContent::new("private to model").annotations(
                            acp_v2::Annotations::new().audience(vec![acp_v2::Role::Assistant]),
                        ),
                    )]),
                    cx,
                )
                .expect("hidden reply");
            thread
                .upsert_assistant_message(
                    acp_v2::AgentMessage::new("final").content(vec!["and this".into()]),
                    cx,
                )
                .expect("last paragraph");
            let Some(AgentInitialContent::ContentBlock {
                blocks,
                auto_submit: false,
            }) = handoff_content(thread)
            else {
                panic!("expected editable text");
            };
            let [acp_v2::ContentBlock::Text(text)] = blocks.as_slice() else {
                panic!("plain text only")
            };
            assert!(text.text.contains("new task"));
            assert!(text.text.contains("use this"));
            assert_eq!(text.text.matches(ui::t("Previous response")).count(), 1);
            assert!(text.text.contains("use this\nand this"));
            assert!(!text.text.contains("old task"));
            assert!(!text.text.contains("private"));
            assert!(!text.text.contains("hidden.rs"));
            assert!(!text.text.contains("unsaved editor snapshot"));
        });
        cx.run_until_parked();
        let provider = NativeProvider::OpenCode;
        cx.update(|window, cx| {
            let dirs = workspace.read(cx).project().read(cx).default_path_list(cx);
            assert!(
                AgentPanel::handoff(
                    &source,
                    &workspace,
                    NewThreadChoice::NativeRuntime(provider),
                    PathList::new(&["/missing"]),
                    window,
                    cx
                )
                .is_err()
            );
            AgentPanel::handoff(
                &source,
                &workspace,
                NewThreadChoice::NativeRuntime(provider),
                dirs,
                window,
                cx,
            )
            .expect("create draft");
        });
        cx.run_until_parked();
        panel.read_with(&cx, |panel, cx| {
            let agent = Agent::NativeRuntime(provider);
            let target = panel.active_conversation_view().expect("target").read(cx);
            assert_eq!(target.agent_key(), &agent);
            assert!(target.has_local_draft(cx));
            assert!(panel.connection_store.read(cx).entry(&agent).is_none());
            assert_eq!(
                AgentPanelSiblingHost::target(panel, None, cx).expect("selected runtime"),
                agent
            );
        });
    }

    #[gpui::test]
    async fn thread_menu_handoff_requires_the_original_retained_view(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        cx.update(|_, cx| install_custom_agent("Test", cx));
        let connection = StubAgentConnection::new().with_supports_load_session(true);
        open_thread_with_connection(&panel, connection.clone(), &mut cx);
        connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("Source reply".into()),
        )]);
        send_message(&panel, &mut cx);
        let source = panel.read_with(&cx, |panel, _| {
            panel.active_conversation_view().expect("source").clone()
        });
        let source_id = active_thread_id(&panel, &cx);
        open_thread_with_connection(&panel, connection, &mut cx);
        assert_ne!(active_thread_id(&panel, &cx), source_id);
        let handoff = |window: &mut Window, cx: &mut App| {
            AgentPanel::handoff(
                &source.downgrade(),
                &workspace,
                NewThreadChoice::NativeRuntime(NativeProvider::Codex),
                workspace.read(cx).project().read(cx).default_path_list(cx),
                window,
                cx,
            )
        };
        cx.update(handoff)
            .expect("handoff from a background conversation");
        cx.run_until_parked();
        let draft = active_thread_id(&panel, &cx);
        panel.update(&mut cx, |panel, cx| {
            let target = panel.active_conversation_view().expect("draft").read(cx);
            assert!(target.has_local_draft(cx));
            assert!(target.root_thread(cx).is_none());
            assert!(panel.test_unload_retained_thread(source_id));
        });
        assert!(cx.update(handoff).is_err());
        assert_eq!(active_thread_id(&panel, &cx), draft);
    }

    #[gpui::test]
    async fn test_runtime_handoff_targets_the_selected_worktree(cx: &mut TestAppContext) {
        let (_workspace, source, mut visual) = setup_workspace_panel(cx).await;
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/worktree", json!({"file.txt": ""})).await;
        let project = Project::test(fs, [Path::new("/worktree")], cx).await;
        let (target, panel) = visual.update(|window, cx| {
            let multi = window
                .root::<MultiWorkspace>()
                .flatten()
                .expect("workspace window");
            let target = cx.new(|cx| Workspace::test_new(project.clone(), window, cx));
            let panel = target.update(cx, |workspace, cx| {
                let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
                workspace.add_panel(panel.clone(), window, cx);
                panel
            });
            multi.update(cx, |multi, cx| multi.add(target.clone(), window, cx));
            (target, panel)
        });
        let original = source.update_in(&mut visual, |panel, window, cx| {
            let thread = panel.create_agent_thread_with_server(
                Agent::NativeRuntime(NativeProvider::Codex),
                Some(Rc::new(StubAgentServer::default_response())),
                None,
                None,
                None,
                None,
                None,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
            let original = thread.conversation_view.downgrade();
            panel.set_base_view(thread.into(), true, window, cx);
            original
        });
        visual.run_until_parked();
        send_message(&source, &mut visual);
        visual.update(|window, cx| {
            AgentPanel::handoff(
                &original,
                &target,
                NewThreadChoice::NativeRuntime(NativeProvider::Claude),
                project.read(cx).default_path_list(cx),
                window,
                cx,
            )
            .expect("handoff to worktree");
        });
        visual.run_until_parked();
        panel.read_with(&visual, |panel, cx| {
            let draft = panel
                .active_conversation_view()
                .expect("target draft")
                .read(cx);
            assert_eq!(
                draft.agent_key(),
                &Agent::NativeRuntime(NativeProvider::Claude)
            );
            assert!(draft.has_local_draft(cx));
            assert!(draft.root_thread(cx).is_none());
        });
    }

    #[gpui::test]
    async fn test_agent_workspace_thread_choice_checks_current_agent_availability(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        let id = AgentId::new("test-external");
        let external = Agent::Custom { id: id.clone() };
        cx.update(|_, cx| install_custom_agent("test-external", cx));
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx);
        });
        cx.run_until_parked();
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.toggle_new_thread_menu(&ToggleNewThreadMenu, window, cx);
        });
        cx.run_until_parked();
        let choice = cx
            .debug_bounds("MENU_ITEM-test-external")
            .expect("installed custom agent");
        panel.read_with(&cx, |panel, cx| {
            assert!(panel.connection_store.read(cx).entry(&external).is_none());
        });
        cx.simulate_click(choice.center(), Modifiers::none());
        cx.run_until_parked();
        panel.read_with(&cx, |panel, cx| {
            assert_eq!(panel.selected_agent(cx), external);
            assert!(panel.connection_store.read(cx).entry(&external).is_none());
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            NewThreadChoice::Native.open(workspace, AgentThreadSource::Sidebar, window, cx);
        });
        cx.update(|_, cx| uninstall_custom_agent("test-external", cx));
        cx.run_until_parked();
        workspace.update_in(&mut cx, |workspace, window, cx| {
            NewThreadChoice::External(id).open(workspace, AgentThreadSource::Sidebar, window, cx);
        });
        panel.read_with(&cx, |panel, cx| {
            assert_eq!(panel.selected_agent(cx), external);
            assert!(
                panel
                    .connection_store
                    .read(cx)
                    .entry(&Agent::NativeAgent)
                    .is_none()
            );
            assert!(panel.connection_store.read(cx).entry(&external).is_none());
        });
    }

    #[gpui::test]
    async fn test_agent_workspace_external_connection_requires_explicit_click(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.simulate_resize(size(px(1440.), px(900.)));
        let workspace = panel.read_with(&cx, |panel, _| {
            panel.workspace.upgrade().expect("workspace")
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            panel.update(cx, |panel, _| {
                panel.selected_agent = Agent::Stub;
                panel.last_created_entry_kind = AgentPanelEntryKind::Terminal;
            });
            workspace.set_agent_mode(true, window, cx);
        });
        cx.run_until_parked();
        let shortcut = cx.debug_bounds("add-tests").expect("draft shortcut");
        cx.simulate_click(shortcut.center(), Modifiers::default());
        cx.run_until_parked();
        for active in [false, true] {
            workspace.update_in(&mut cx, |workspace, window, cx| {
                workspace.set_agent_mode(active, window, cx)
            });
            cx.run_until_parked();
            panel.read_with(&cx, |panel, cx| {
                assert!(
                    panel
                        .connection_store
                        .read(cx)
                        .entry(&Agent::Stub)
                        .is_none()
                );
                assert!(panel.terminals(cx).is_empty());
                assert!(
                    panel
                        .active_conversation_view()
                        .expect("local draft")
                        .read(cx)
                        .has_local_draft(cx)
                );
            });
        }
        let connect = cx
            .debug_bounds("connect-local-agent")
            .expect("explicit connect");
        cx.simulate_click(connect.center(), Modifiers::default());
        cx.run_until_parked();
        panel.read_with(&cx, |panel, cx| {
            let thread = panel.active_thread_view(cx).expect("connected thread");
            let thread = thread.read(cx);
            assert_eq!(
                thread.message_editor.read(cx).text(cx),
                ui::t("Add tests for the current changes, including edge cases.")
            );
            assert!(thread.thread.read(cx).entries().is_empty());
        });
    }

    #[gpui::test]
    async fn test_agent_workspace_keeps_unconnected_draft_when_changing_agents(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        panel.update(&mut cx, |panel, _| panel.selected_agent = Agent::Stub);
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx);
        });
        cx.run_until_parked();
        let shortcut = cx.debug_bounds("add-tests").expect("prompt shortcut");
        cx.simulate_click(shortcut.center(), Modifiers::default());
        cx.run_until_parked();
        let original = panel.read_with(&cx, |panel, cx| {
            let draft = panel.active_conversation_view().expect("local draft");
            assert!(draft.read(cx).has_local_draft(cx));
            draft.read(cx).thread_id
        });
        for agent in [Agent::NativeAgent, Agent::Stub] {
            panel.update_in(&mut cx, |panel, window, cx| {
                panel.selected_agent = agent;
                panel.activate_new_thread(true, AgentThreadSource::AgentPanel, window, cx);
            });
            cx.run_until_parked();
        }
        panel.read_with(&cx, |panel, cx| {
            assert_eq!(panel.active_thread_id(cx), Some(original));
            assert!(
                panel
                    .active_conversation_view()
                    .expect("original draft")
                    .read(cx)
                    .has_local_draft(cx)
            );
            assert!(
                panel
                    .connection_store
                    .read(cx)
                    .entry(&Agent::Stub)
                    .is_none()
            );
        });
    }

    #[gpui::test]
    async fn test_agent_workspace_file_reference_requires_user_action(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        let project = panel.read_with(&cx, |panel, _| panel.project.clone());
        let buffer = project
            .update(&mut cx, |project, cx| {
                let path = project
                    .find_project_path("file.txt", cx)
                    .expect("project file");
                project.open_buffer(path, cx)
            })
            .await
            .expect("open buffer");
        open_legacy_fixture(&panel, &mut cx);
        trust_fixture(&mut cx);
        cx.simulate_resize(size(px(1440.), px(900.)));
        workspace.update_in(&mut cx, |workspace, window, cx| {
            let editor = cx.new(|cx| Editor::for_buffer(buffer, Some(project.clone()), window, cx));
            workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
            workspace.set_agent_mode(true, window, cx);
        });
        cx.run_until_parked();
        let thread = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("draft")
        });
        thread.read_with(&cx, |view, cx| {
            assert!(view.message_editor.read(cx).is_empty(cx))
        });
        let editor_toggle = cx
            .debug_bounds("agent-workspace-editor-toggle")
            .expect("editor toggle with a file open");
        assert!(editor_toggle.size.width <= px(32.));
        let explain = cx
            .debug_bounds("explain-current-file")
            .expect("file shortcut");
        cx.simulate_click(explain.center(), Modifiers::default());
        cx.run_until_parked();
        thread.read_with(&cx, |view, cx| {
            let text = view.message_editor.read(cx).text(cx);
            assert!(text.contains("file.txt"));
            assert!(text.ends_with(ui::t("Explain the purpose and main logic of this file.")));
            assert!(view.thread.read(cx).entries().is_empty());
        });
    }

    #[gpui::test]
    async fn classic_composer_has_compact_horizontal_inset(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel_with_sidebar(cx, false).await;
        open_legacy_fixture(&panel, &mut cx);
        let expected = px(12.);
        let frame = cx.debug_bounds("agent-composer").expect("composer");
        let field = cx
            .debug_bounds("agent-composer-field")
            .expect("message field");
        assert!((field.left() - frame.left() - expected).abs() <= px(1.));
        assert!((frame.right() - field.right() - expected).abs() <= px(1.));
    }

    #[gpui::test]
    async fn test_agent_workspace_session_inspector_tracks_conversation_width(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        open_legacy_fixture(&panel, &mut cx);
        cx.simulate_resize(size(px(1440.), px(900.)));
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx);
        });
        cx.run_until_parked();
        let thread = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("draft")
        });
        let editor = thread.read_with(&cx, |view, _| view.message_editor.clone());
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("Keep this draft", window, cx)
        });
        cx.run_until_parked();
        let toggle = cx
            .debug_bounds("session-details-toggle")
            .expect("toolbar toggle");
        let editor_toggle = cx
            .debug_bounds("agent-workspace-editor-toggle")
            .expect("editor toggle");
        assert!(toggle.right() <= editor_toggle.left());
        assert!((toggle.center().y - editor_toggle.center().y).abs() <= px(1.));
        assert!(cx.debug_bounds("session-composer-toggle").is_none());
        cx.simulate_click(toggle.center(), Modifiers::default());
        cx.run_until_parked();
        let inspector = cx
            .debug_bounds("session-details-side")
            .expect("wide inspector");
        let field = cx.debug_bounds("agent-composer-field").expect("input");
        assert!(inspector.left() > field.right());
        let surface = cx
            .debug_bounds("agent-conversation-surface")
            .expect("workspace");
        assert!((surface.right() - inspector.right()).abs() <= px(2.));
        assert!((surface.bottom() - inspector.bottom()).abs() <= px(2.));
        let tabs = cx.debug_bounds("session-tabs").expect("session tabs");
        assert!((surface.top() - tabs.top()).abs() <= px(2.));
        assert!((tabs.left() - inspector.left()).abs() <= px(1.));
        let checks = cx.debug_bounds("session-checks").expect("checks");
        cx.simulate_click(checks.center(), Modifiers::none());
        cx.run_until_parked();
        let review = cx.debug_bounds("session-action-review").expect("review");
        let tasks = cx.debug_bounds("session-action-test").expect("tasks");
        assert!(review.bottom() <= tasks.top());
        assert_eq!(review.left(), tasks.left());
        assert!(review.size.width >= inspector.size.width - px(50.));
        for section in ["session-context", "session-usage", "session-overview"] {
            let tab = cx.debug_bounds(section).expect(section);
            cx.simulate_click(tab.center(), Modifiers::default());
            cx.run_until_parked();
            assert_eq!(cx.debug_bounds("agent-composer-field"), Some(field));
        }
        thread.update_in(&mut cx, |view, window, cx| {
            let rem = window.rem_size();
            let available = rem * 53.;
            let initial = view.session_width(available, window).expect("docked");
            view.resize_details(available, available, rem, cx);
            let max = view.session_width(available, window).expect("wider");
            assert!(max >= initial + rem * 3.);
            assert!(max <= available * 0.5);
            view.resize_details(available, px(0.), rem, cx);
            let min = view.session_width(available, window).expect("narrower");
            assert!(min <= initial - rem * 3.);
            assert!(view.session_width(available - px(1.), window).is_none());
        });
        cx.run_until_parked();
        let reset = cx
            .debug_bounds("session-details-splitter")
            .expect("divider")
            .center();
        cx.simulate_event(gpui::MouseUpEvent {
            position: reset,
            button: gpui::MouseButton::Left,
            modifiers: Modifiers::none(),
            click_count: 2,
        });
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("session-details-side"), Some(inspector));
        let start = cx
            .debug_bounds("session-details-splitter")
            .expect("divider")
            .center();
        let end = start - gpui::point(px(95.), px(0.));
        cx.simulate_mouse_down(start, gpui::MouseButton::Left, Modifiers::none());
        for position in [start - gpui::point(px(10.), px(0.)), end] {
            cx.simulate_mouse_move(position, gpui::MouseButton::Left, Modifiers::none());
            cx.run_until_parked();
        }
        cx.simulate_mouse_up(end, gpui::MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        let resized = cx.debug_bounds("session-details-side").expect("resized");
        assert!((resized.size.width - inspector.size.width - px(95.)).abs() < px(2.));
        assert!(
            (cx.debug_bounds("session-tabs").expect("header").left() - resized.left()).abs()
                <= px(1.)
        );
        assert_eq!(cx.debug_bounds("session-details-toggle"), Some(toggle));
        for open in [false, true] {
            cx.simulate_click(toggle.center(), Modifiers::none());
            cx.run_until_parked();
            assert_eq!(
                cx.debug_bounds("session-details-side"),
                open.then_some(resized)
            );
        }
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.show_agent_editor(window, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("session-details-side").is_none());
        let drawer = cx.debug_bounds("session-details").expect("details drawer");
        let field = cx.debug_bounds("agent-composer-field").expect("input");
        let surface = cx
            .debug_bounds("agent-conversation-surface")
            .expect("surface");
        assert!((drawer.bottom() - surface.bottom()).abs() <= px(2.));
        assert!((drawer.right() - surface.right()).abs() <= px(2.));
        assert!(drawer.left() >= surface.left() && drawer.top() >= surface.top());
        let close = cx.debug_bounds("session-close").expect("close drawer");
        cx.simulate_click(close.center(), Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("session-details").is_none());
        assert_eq!(cx.debug_bounds("agent-composer-field"), Some(field));
        editor.update_in(&mut cx, |editor, window, cx| {
            assert!(editor.focus_handle(cx).is_focused(window));
        });
        assert_eq!(
            editor.read_with(&cx, |editor, cx| editor.text(cx)),
            "Keep this draft"
        );
    }

    #[gpui::test]
    async fn session_inspector_filter_and_usage_do_not_change_the_draft(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        open_legacy_fixture(&panel, &mut cx);
        cx.simulate_resize(size(px(1440.), px(900.)));
        workspace.update_in(&mut cx, |ws, window, cx| {
            ws.set_agent_mode(true, window, cx)
        });
        cx.run_until_parked();
        let view = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("draft")
        });
        let editor = view.read_with(&cx, |view, _| view.message_editor.clone());
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("untouched", window, cx)
        });
        let thread = view.read_with(&cx, |view, _| view.thread.clone());
        thread.update(&mut cx, |thread, cx| {
            thread.update_token_usage(
                Some(acp_thread::TokenUsage {
                    max_tokens: Some(828000),
                    used_tokens: Some(502000),
                    input_tokens: 480000,
                    output_tokens: 22000,
                    max_output_tokens: None,
                }),
                cx,
            )
        });
        cx.run_until_parked();
        let toggle = cx.debug_bounds("session-details-toggle").expect("header");
        cx.simulate_click(toggle.center(), Modifiers::none());
        cx.run_until_parked();
        let click = |name: &'static str, cx: &mut VisualTestContext| {
            let bounds = cx.debug_bounds(name).expect(name);
            cx.simulate_click(bounds.center(), Modifiers::none());
            cx.run_until_parked();
        };
        view.update(&mut cx, |view, cx| {
            view.session_capabilities.write().set_available_skills(vec![
                crate::completion_provider::AvailableSkill {
                    name: "code-review".into(),
                    description: "Review".into(),
                    source: "test".into(),
                    skill_file_path: "/test/code-review/SKILL.md".into(),
                    warning: None,
                },
            ]);
            cx.notify();
        });
        click("session-context", &mut cx);
        let check_alignment = |cx: &mut VisualTestContext| {
            let header = cx.debug_bounds("session-skill-list").expect("skills");
            let title = cx.debug_bounds("session-skill-list-label").expect("title");
            let arrow = cx
                .debug_bounds("session-skill-list-chevron")
                .expect("arrow");
            let inset = cx.update(|_, cx| ui::DynamicSpacing::Base04.px(cx));
            assert!((header.right() - arrow.right() - inset).abs() <= px(1.));
            assert!((title.left() - header.left() - inset).abs() <= px(1.));
            assert!(title.right() < arrow.left());
        };
        check_alignment(&mut cx);
        click("session-skill-list", &mut cx);
        check_alignment(&mut cx);
        click("resource-search-toggle", &mut cx);
        cx.simulate_keystrokes("c o d e");
        cx.run_until_parked();
        assert!(cx.debug_bounds("session-skill-list-label").is_some());
        assert!(cx.debug_bounds("session-skill-list-chevron").is_none());
        click("resource-search-clear", &mut cx);
        check_alignment(&mut cx);
        cx.simulate_keystrokes("z z z z z z z z");
        cx.run_until_parked();
        assert!(cx.debug_bounds("session-no-matches").is_some());
        click("resource-search-clear", &mut cx);
        assert!(cx.debug_bounds("session-no-matches").is_none());
        click("session-usage", &mut cx);
        assert!(cx.debug_bounds("context-window-map").is_some());
        click("usage-breakdown", &mut cx);
        assert!(cx.debug_bounds("usage-input").is_some());
        click("session-close", &mut cx);
        assert!(cx.debug_bounds("session-details-side").is_none());
        assert_eq!(
            editor.read_with(&cx, |editor, cx| editor.text(cx)),
            "untouched"
        );
    }

    #[gpui::test]
    async fn test_agent_workspace_transcript_reaches_window_edge_and_details_divider(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        open_legacy_fixture(&panel, &mut cx);
        cx.simulate_resize(size(px(1960.), px(880.)));
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx)
        });
        cx.run_until_parked();
        let view = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("draft")
        });
        let thread = view.read_with(&cx, |view, _| view.thread.clone());
        thread.update(&mut cx, |thread, cx| {
            thread
                .upsert_local_user_message(
                    acp_thread::ClientUserMessageId::new(),
                    vec!["Message".into()],
                    cx,
                )
                .expect("message");
        });
        cx.run_until_parked();
        for (width, details) in [(1960., false), (1960., true), (1200., true), (1200., false)] {
            cx.simulate_resize(size(px(width), px(880.)));
            cx.run_until_parked();
            if cx.debug_bounds("session-details-side").is_some() != details {
                let toggle = cx
                    .debug_bounds("session-details-toggle")
                    .expect("details toggle");
                cx.simulate_click(toggle.center(), Modifiers::default());
                cx.run_until_parked();
            }
            let surface = cx
                .debug_bounds("agent-conversation-surface")
                .expect("workspace");
            let edge = if details {
                cx.debug_bounds("session-details-side")
                    .expect("details")
                    .left()
            } else {
                surface.right()
            };
            let viewport = view.read_with(&cx, |view, _| view.list_state.viewport_bounds());
            let composer = cx.debug_bounds("agent-composer").expect("composer");
            let message = cx.debug_bounds("user-message-row-0").expect("message");
            assert!(
                (viewport.right() - edge).abs() <= px(8.),
                "viewport {viewport:?}, expected right edge {edge:?}"
            );
            assert!(composer.size.width <= px(788.) && message.size.width <= px(788.));
            assert!((composer.center().x - message.center().x).abs() <= px(1.));
            assert!((composer.center().x - viewport.center().x).abs() <= px(1.));
            assert!(viewport.bottom() <= composer.top() + px(1.));
        }
    }

    #[gpui::test]
    async fn test_agent_workspace_centered_composer_and_editor_round_trip(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        open_legacy_fixture(&panel, &mut cx);
        cx.simulate_resize(size(px(1440.), px(900.)));
        let workspace = panel.read_with(&cx, |panel, _| {
            panel.workspace.upgrade().expect("workspace")
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            panel.update(cx, |panel, _| {
                panel.last_created_entry_kind = AgentPanelEntryKind::Terminal
            });
            workspace.set_agent_mode(true, window, cx);
        });
        cx.run_until_parked();
        let thread = panel.read_with(&cx, |panel, cx| {
            assert!(AgentPanel::is_visible(&workspace, cx));
            assert!(panel.terminals(cx).is_empty());
            panel.active_thread_view(cx).expect("native draft")
        });
        let heading = cx.debug_bounds("agent-workspace-heading").expect("heading");
        let composer = cx.debug_bounds("agent-composer").expect("composer");
        let field = cx.debug_bounds("agent-composer-field").expect("input");
        let tray = cx
            .debug_bounds("agent-composer-tray")
            .expect("session controls");
        assert!(tray.top() >= field.bottom());
        assert_eq!(tray.center().x, field.center().x);
        let shortcut = cx.debug_bounds("review-workspace").expect("review draft");
        assert!(heading.bottom() <= composer.top());
        assert!(composer.size.width <= px(796.));
        assert_eq!(field.center().x, composer.center().x);
        assert!(composer.bottom() <= shortcut.top() && shortcut.bottom() < px(800.));
        let editor = thread.read_with(&cx, |view, _| view.message_editor.clone());
        editor.update_in(&mut cx, |editor, window, cx| {
            assert!(editor.focus_handle(cx).is_focused(window));
            editor.set_text("Existing draft", window, cx);
            editor.set_cursor_offset(0, window, cx);
        });
        cx.simulate_click(shortcut.center(), Modifiers::default());
        cx.run_until_parked();
        for expanded in [true, false] {
            thread.update(&mut cx, |thread, cx| {
                thread.set_editor_is_expanded(expanded, cx)
            });
            cx.run_until_parked();
            let resized = cx.debug_bounds("agent-composer-field").expect("input");
            assert_eq!(resized.size.width, field.size.width);
            assert_eq!(resized.size.height > field.size.height, expanded);
            assert_eq!(
                cx.debug_bounds("agent-workspace-heading").is_none(),
                expanded
            );
        }
        for open in [true, false] {
            let toggle = cx
                .debug_bounds("agent-workspace-editor-toggle")
                .expect("editor toggle");
            cx.simulate_click(toggle.center(), Modifiers::default());
            cx.run_until_parked();
            assert_eq!(
                workspace.read_with(&cx, |workspace, _| workspace.agent_editor_open()),
                open
            );
        }
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_agent_mode(false, window, cx)
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("agent-workspace-heading").is_none());
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx)
        });
        cx.run_until_parked();
        let acp_thread = thread.read_with(&cx, |view, cx| {
            assert_eq!(view.message_editor, editor);
            let prompt = ui::t(
                "Review the uncommitted changes in this workspace for bugs and missing tests.",
            );
            assert_eq!(
                editor.read(cx).text(cx),
                format!("Existing draft\n{prompt}")
            );
            assert!(view.thread.read(cx).entries().is_empty());
            view.thread.clone()
        });
        acp_thread.update(&mut cx, |thread, cx| {
            thread
                .upsert_local_user_message(
                    acp_thread::ClientUserMessageId::new(),
                    vec!["visible prompt".into()],
                    cx,
                )
                .expect("visible prompt");
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("agent-workspace-heading").is_none());
        assert!(cx.debug_bounds("agent-workspace-shortcuts").is_none());
        let follow_up = cx
            .debug_bounds("agent-composer")
            .expect("follow-up composer");
        assert!(follow_up.top() > composer.bottom());
        assert_eq!(follow_up.size.width, composer.size.width);
    }

    #[gpui::test]
    async fn test_pending_terminal_restore_prevents_initial_terminal_creation(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.last_created_entry_kind = AgentPanelEntryKind::Terminal;
            panel.pending_terminal_spawn = Some(TerminalId::new());
            panel.set_active(true, window, cx);
        });
        for _ in 0..4 {
            cx.run_until_parked();
        }

        panel.read_with(&cx, |panel, cx| {
            assert!(
                panel.terminals(cx).is_empty(),
                "activation while a terminal restore is pending should not create a second terminal"
            );
            assert!(
                panel.active_conversation_view().is_none(),
                "activation while a terminal restore is pending should not fall back to a draft"
            );
        });
    }

    #[gpui::test]
    async fn test_repeated_activation_only_creates_one_initial_terminal(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.last_created_entry_kind = AgentPanelEntryKind::Terminal;
            panel.set_active(true, window, cx);
            panel.set_active(true, window, cx);
        });
        for _ in 0..8 {
            cx.run_until_parked();
        }

        panel.read_with(&cx, |panel, cx| {
            assert_eq!(
                panel.terminals(cx).len(),
                1,
                "repeated activation should only enqueue one initial terminal"
            );
            assert!(
                panel.active_terminal_id().is_some(),
                "the single initial terminal should become active"
            );
        });
    }

    #[gpui::test]
    async fn test_new_terminal_prevents_initial_terminal_creation(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let (terminal_landed, spawn_gate) = futures::channel::oneshot::channel::<()>();

        // `create_new_terminal` in the sidebar calls `new_terminal` and then
        // focuses the panel, which activates it while the spawn is still in
        // flight. The gate keeps the spawn in flight for as long as the test
        // wants, instead of racing a real shell.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.test_terminal_spawn_gate = Some(spawn_gate);
            panel.new_terminal(None, AgentThreadSource::AgentPanel, window, cx);
            assert!(
                panel.pending_terminal_spawn.is_some(),
                "a new terminal spawn should be marked pending until it lands"
            );
            panel.set_active(true, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            assert!(
                panel.terminals(cx).is_empty(),
                "no terminal should land while the spawn is held"
            );
            assert!(
                panel.pending_terminal_spawn.is_some(),
                "the in-flight spawn should still be pending after activation"
            );
        });

        terminal_landed
            .send(())
            .expect("the panel should still be waiting on the terminal spawn");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(
                terminals.len(),
                1,
                "activation while a new terminal is spawning should not create a second terminal"
            );
            assert_eq!(
                panel.active_terminal_id(),
                terminals.first().map(|terminal| terminal.id),
                "the terminal that was spawned should be the active one"
            );
            assert!(
                panel.pending_terminal_spawn.is_none(),
                "the pending marker should be cleared once the terminal lands"
            );
        });
    }

    #[gpui::test]
    async fn test_restored_terminal_runs_init_command_once(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_, cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.terminal_init_command = Some(" claude --resume ".to_string());
            AgentSettings::override_global(settings, cx);
        });

        let metadata = TerminalThreadMetadata {
            terminal_id: TerminalId::new(),
            title: "Restored Terminal".into(),
            custom_title: None,
            created_at: Utc::now(),
            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
                "/project",
            )])),
            remote_connection: None,
            working_directory: None,
        };
        let terminal_id = metadata.terminal_id;
        panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.restore_test_terminal(
                    metadata.clone(),
                    true,
                    AgentThreadSource::AgentPanel,
                    None,
                    window,
                    cx,
                )
            })
            .expect("test terminal should be restored");
        cx.run_until_parked();

        let terminal = panel.read_with(&cx, |panel, cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should exist")
                .view
                .read(cx)
                .terminal()
                .clone()
        });
        let input_log = terminal.update(&mut cx, |terminal, _| terminal.take_input_log());
        assert_eq!(input_log, vec![b" claude --resume \r".to_vec()]);
        assert!(
            !terminal.read_with(&cx, |terminal, _| terminal.keyboard_input_sent()),
            "writing the init command must not mark the terminal as having received \
             user keyboard input, otherwise a shell that fails to spawn would be \
             auto-closed before the user can see the error"
        );

        panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.restore_test_terminal(
                    metadata,
                    true,
                    AgentThreadSource::AgentPanel,
                    None,
                    window,
                    cx,
                )
            })
            .expect("restoring an existing test terminal should succeed");
        cx.run_until_parked();

        let input_log = terminal.update(&mut cx, |terminal, _| terminal.take_input_log());
        assert!(
            input_log.is_empty(),
            "activating an already-restored terminal should not re-run the init command, got {input_log:?}"
        );
    }

    /// Exercises the real `spawn_terminal` path with a genuine shell PTY (not the
    /// display-only test terminal, where `write_to_pty` is a no-op) to verify the
    /// init command is actually delivered to the shell and executed.
    #[cfg(unix)]
    #[gpui::test]
    async fn test_spawn_terminal_runs_init_command_in_real_shell(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.executor().allow_parking();
        cx.update(|_, cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            // `init_ran_42` is the command's output, not its echoed text, so finding
            // it proves the shell executed the command rather than just echoing it.
            settings.terminal_init_command = Some("printf 'init_ran_%s\\n' 42".to_string());
            AgentSettings::override_global(settings, cx);

            // Force a known POSIX shell so the test doesn't depend on the developer's login shell.
            let mut terminal_settings = TerminalSettings::get_global(cx).clone();
            terminal_settings.shell = task::Shell::Program("/bin/sh".to_string());
            TerminalSettings::override_global(terminal_settings, cx);
        });

        let terminal_id = TerminalId::new();
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.spawn_terminal(
                terminal_id,
                // No working directory: the FakeFs project path doesn't exist on
                // the real filesystem the shell process runs against.
                None,
                None,
                None,
                None,
                true,
                true,
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });

        // The shell spawns on a background thread and produces output
        // asynchronously, so poll (with a deadline) rather than using a fixed
        // sleep, matching the real-PTY test in `acp_thread`.
        let deadline = Instant::now() + Duration::from_secs(10);
        let terminal = loop {
            cx.run_until_parked();
            let terminal = panel.read_with(&cx, |panel, cx| {
                panel
                    .terminals
                    .get(&terminal_id)
                    .map(|terminal| terminal.view.read(cx).terminal().clone())
            });
            if let Some(terminal) = &terminal
                && terminal
                    .read_with(&cx, |terminal, _| terminal.get_content())
                    .contains("init_ran_42")
            {
                break terminal.clone();
            }
            if Instant::now() >= deadline {
                let terminal_created = terminal.is_some();
                let (content, input_log) = if let Some(terminal) = terminal {
                    let content = terminal.read_with(&cx, |terminal, _| terminal.get_content());
                    let input_log =
                        terminal.update(&mut cx, |terminal, _| terminal.take_input_log());
                    (content, input_log)
                } else {
                    (String::new(), Vec::new())
                };
                panic!(
                    "init command output never appeared in the terminal; terminal_created={terminal_created}, content={content:?}, input_log={input_log:?}"
                );
            }
            cx.executor().timer(Duration::from_millis(50)).await;
        };

        let input_log = terminal.update(&mut cx, |terminal, _| terminal.take_input_log());
        assert_eq!(
            input_log,
            vec![b"printf 'init_ran_%s\\n' 42\r".to_vec()],
            "init command should be written only after terminal startup has settled"
        );
        assert!(
            !terminal.read_with(&cx, |terminal, _| terminal.keyboard_input_sent()),
            "writing the init command must not mark the terminal as having received \
             user keyboard input"
        );
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn agent_cli_uses_one_real_pty_with_literal_arguments_and_exit_status(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;
        let (panel, mut cx) = setup_panel(cx).await;
        cx.executor().allow_parking();
        let root = tempfile::tempdir().expect("isolated directory");
        let root = root.path().canonicalize().expect("fixture root");
        let cwd = root.join("工作树 & tests");
        std::fs::create_dir(&cwd).expect("worktree");
        let program = root.join("agent cli");
        std::fs::write(
            &program,
            r#"#!/bin/sh
test -t 0 && test -t 1 || exit 3
printf '%s\n' "$PWD" "$#" "$1" >> received
exit 37
"#,
        )
        .expect("write CLI");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
            .expect("executable");
        let argument = "中文 ; $(echo must-not-evaluate)";
        let mut command = std::process::Command::new(&program);
        command.current_dir(&cwd).arg(argument);
        let (builder, exit) = panel
            .read_with(&cx, |panel, cx| {
                super::terminal_entry::launch_pty(command, "Agent", &panel.project, cx)
            })
            .expect("prepare PTY");
        let builder = builder.await.expect("real PTY");
        let terminal = cx.update(|_, cx| cx.new(|cx| builder.subscribe(cx)));
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            cx.run_until_parked();
            if let Ok(exit) = exit.try_recv() {
                break exit;
            }
            assert!(Instant::now() < deadline, "CLI did not exit");
            cx.executor().timer(Duration::from_millis(25)).await;
        };
        assert_eq!(status.and_then(|exit| exit.code()), Some(37));
        assert_eq!(
            std::fs::read_to_string(cwd.join("received")).expect("record"),
            format!("{}\n1\n{argument}\n", cwd.display())
        );
        assert!(terminal.read_with(&cx, |terminal, _| terminal.is_pty()));
        assert!(
            terminal
                .update(&mut cx, |terminal, _| terminal.take_input_log())
                .is_empty()
        );
    }

    #[gpui::test]
    async fn agent_terminal_never_becomes_a_shell_restore_target(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_, cx| TerminalThreadMetadataStore::init_global(cx));
        let provider = NativeProvider::Claude;
        let id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_agent_terminal(
                    Agent::NativeRuntime(provider),
                    "Claude Code",
                    true,
                    window,
                    cx,
                )
            })
            .expect("CLI terminal");
        cx.run_until_parked();
        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(
                terminals
                    .first()
                    .and_then(|terminal| terminal.agent.clone()),
                Some(Agent::NativeRuntime(provider))
            );
            assert!(panel.terminal_metadata(id, cx).is_none());
            assert!(
                TerminalThreadMetadataStore::global(cx)
                    .read(cx)
                    .entry(id)
                    .is_none()
            );
            assert!(!panel.should_create_terminal_for_new_entry(cx));
        });
    }

    #[gpui::test]
    async fn test_restored_terminal_does_not_update_global_entry_kind(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_, cx| {
            TerminalThreadMetadataStore::init_global(cx);
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.activate_new_thread(false, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert_eq!(
                read_global_last_created_entry_kind(&KeyValueStore::global(cx)),
                Some(AgentPanelEntryKind::Thread)
            );
        });

        let metadata = TerminalThreadMetadata {
            terminal_id: TerminalId::new(),
            title: "Restored Terminal".into(),
            custom_title: None,
            created_at: Utc::now(),
            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
                "/project",
            )])),
            remote_connection: None,
            working_directory: None,
        };
        panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.restore_test_terminal(
                    metadata,
                    true,
                    AgentThreadSource::AgentPanel,
                    None,
                    window,
                    cx,
                )
            })
            .expect("test terminal should be restored");
        cx.run_until_parked();

        cx.update(|_, cx| {
            assert_eq!(
                read_global_last_created_entry_kind(&KeyValueStore::global(cx)),
                Some(AgentPanelEntryKind::Thread),
                "restoring a terminal should not change the global new-entry default"
            );
        });
    }

    #[gpui::test]
    async fn test_new_workspace_load_uses_global_terminal_entry_kind(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            TerminalThreadMetadataStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project-a", json!({ "file.txt": "" }))
            .await;
        fs.insert_tree("/project-b", json!({ "file.txt": "" }))
            .await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

        let project_a = Project::test(fs.clone(), [Path::new("/project-a")], cx).await;
        let project_b = Project::test(fs.clone(), [Path::new("/project-b")], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
        let multi_workspace_entity = multi_workspace.root(cx).unwrap();
        let workspace_a = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        workspace_a.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });
        panel_a
            .update_in(cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        cx.update(|_window, cx| {
            assert_eq!(
                read_global_last_created_entry_kind(&KeyValueStore::global(cx)),
                Some(AgentPanelEntryKind::Terminal)
            );
        });

        let workspace_b = multi_workspace_entity.update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(project_b.clone(), window, cx)
        });
        workspace_b.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded = AgentPanel::load(workspace_b.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        workspace_b.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(loaded.clone(), window, cx);
        });
        loaded.update_in(cx, |panel, window, cx| {
            panel.set_active(true, window, cx);
        });
        for _ in 0..8 {
            cx.run_until_parked();
        }

        loaded.read_with(cx, |panel, cx| {
            assert!(
                panel.active_terminal_id().is_some(),
                "new workspace should initialize to a terminal when terminal was the globally last used entry kind"
            );
            assert!(
                panel.active_conversation_view().is_none(),
                "new workspace should not initialize to a draft when terminal is the global entry kind"
            );
            assert!(panel.should_create_terminal_for_new_entry(cx));
        });
    }

    #[gpui::test]
    async fn test_non_native_thread_without_metadata_is_not_restored(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::default_response()),
                window,
                cx,
            );
        });

        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            assert!(
                panel.active_agent_thread(cx).is_some(),
                "should have an active thread after connection"
            );
        });

        // Serialize without ever sending a message, so no thread metadata exists.
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        loaded.read_with(cx, |panel, _cx| {
            assert!(
                panel.active_conversation_view().is_none(),
                "thread without metadata should not be restored; the panel should have no active thread"
            );
        });
    }

    #[gpui::test]
    async fn test_serialize_preserves_session_id_in_load_error(cx: &mut TestAppContext) {
        use crate::conversation_view::tests::FlakyAgentServer;
        use crate::thread_metadata_store::{ThreadId, ThreadMetadata};
        use chrono::Utc;
        use project::{AgentId as ProjectAgentId, WorktreePaths};

        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();
        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        let workspace_id = workspace
            .read_with(cx, |workspace, _cx| workspace.database_id())
            .expect("workspace should have a database id");

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        // Simulate a previous run that persisted metadata for this session.
        let resume_session_id = acp_v2::SessionId::new("persistent-session");
        cx.update(|_window, cx| {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.save(
                    ThreadMetadata {
                        thread_id: ThreadId::new(),
                        session_id: Some(resume_session_id.clone()),
                        agent_id: ProjectAgentId::new("Flaky"),
                        title: Some("Persistent chat".into()),
                        title_override: None,
                        updated_at: Utc::now(),
                        created_at: Some(Utc::now()),
                        interacted_at: None,
                        worktree_paths: WorktreePaths::from_folder_paths(&PathList::default()),
                        remote_connection: None,
                        archived: false,
                    },
                    cx,
                );
            });
        });

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        // Open a restored thread using a flaky server so the initial connect
        // fails and the view lands in LoadError — mirroring the cold-start
        // race against a custom agent over SSH.
        let (server, _fail) =
            FlakyAgentServer::new(StubAgentConnection::new().with_supports_load_session(true));
        panel.update_in(cx, |panel, window, cx| {
            panel.open_restored_thread_with_server(
                Rc::new(server),
                resume_session_id.clone(),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        // Sanity: the view couldn't connect, so no live AcpThread exists.
        panel.read_with(cx, |panel, cx| {
            assert!(
                panel.active_agent_thread(cx).is_none(),
                "active_agent_thread should be None while the flaky server is failing"
            );
            let conversation_view = panel
                .active_conversation_view()
                .expect("panel should still have an active ConversationView");
            assert_eq!(
                conversation_view.read(cx).root_session_id.as_ref(),
                Some(&resume_session_id),
                "ConversationView should still hold the restored session id"
            );
        });

        // Serialize while in LoadError. Before the fix this wrote
        // `session_id=None` to the KVP and permanently lost the session.
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        let kvp = cx.update(|_window, cx| KeyValueStore::global(cx));
        let serialized: Option<SerializedAgentPanel> = cx
            .background_spawn(async move { read_serialized_panel(workspace_id, &kvp) })
            .await;
        let serialized_session_id = serialized
            .as_ref()
            .and_then(|p| p.last_active_thread.as_ref())
            .and_then(|t| t.session_id.clone());
        assert_eq!(
            serialized_session_id,
            Some(resume_session_id.0.to_string()),
            "serialize() must preserve the restored session id even while the \
             ConversationView is in LoadError; otherwise the bug survives a \
             restart because the KVP has been wiped"
        );
    }

    /// Extracts the text from a Text content block, panicking if it's not Text.
    fn expect_text_block(block: &acp_v2::ContentBlock) -> &str {
        match block {
            acp_v2::ContentBlock::Text(t) => t.text.as_str(),
            other => panic!("expected Text block, got {:?}", other),
        }
    }

    /// Extracts the (text_content, uri) from a Resource content block, panicking
    /// if it's not a TextResourceContents resource.
    fn expect_resource_block(block: &acp_v2::ContentBlock) -> (&str, &str) {
        match block {
            acp_v2::ContentBlock::Resource(r) => match &r.resource {
                acp_v2::EmbeddedResourceResource::TextResourceContents(t) => {
                    (t.text.as_str(), t.uri.as_str())
                }
                other => panic!("expected TextResourceContents, got {:?}", other),
            },
            other => panic!("expected Resource block, got {:?}", other),
        }
    }

    #[gpui::test]
    async fn test_draft_prompt_blocks_use_current_editor_snapshot(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        let _stub_connection =
            crate::test_support::set_stub_agent_connection(StubAgentConnection::new());
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        let thread_id = active_thread_id(&panel, cx);
        let thread = panel.read_with(cx, |panel, cx| {
            panel
                .active_agent_thread(cx)
                .expect("draft thread should be active")
        });
        let message_editor = panel.read_with(cx, |panel, cx| {
            panel
                .active_thread_view(cx)
                .expect("draft thread view should be active")
                .read(cx)
                .message_editor
                .clone()
        });

        thread.update(cx, |thread, cx| {
            thread.set_draft_prompt(
                Some(vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "stale prompt",
                ))]),
                cx,
            );
        });
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("fresh prompt", window, cx);
        });
        let blocks = panel.read_with(cx, |panel, cx| {
            panel
                .draft_prompt_blocks_if_in_memory(thread_id, cx)
                .expect("draft should be in memory")
        });
        assert_eq!(blocks.len(), 1);
        assert_eq!(expect_text_block(&blocks[0]), "fresh prompt");

        thread.update(cx, |thread, cx| {
            thread.set_draft_prompt(
                Some(vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "stale prompt after clear",
                ))]),
                cx,
            );
        });
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("", window, cx);
        });
        let blocks = panel.read_with(cx, |panel, cx| {
            panel
                .draft_prompt_blocks_if_in_memory(thread_id, cx)
                .expect("draft should be in memory")
        });
        assert!(
            blocks.is_empty(),
            "cleared editor snapshot should override stale saved draft prompt"
        );
    }

    #[gpui::test]
    async fn test_draft_has_user_content_checks_all_live_copies(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project_a", json!({ "file.txt": "" }))
            .await;
        fs.insert_tree("/project_b", json!({ "file.txt": "" }))
            .await;
        let project_a = Project::test(fs.clone(), [Path::new("/project_a")], cx).await;
        let project_b = Project::test(fs.clone(), [Path::new("/project_b")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
        let workspace_a = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let workspace_b = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project_b.clone(), window, cx)
            })
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        let _stub_connection =
            crate::test_support::set_stub_agent_connection(StubAgentConnection::new());
        panel_a.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();
        let thread_id = active_thread_id(&panel_a, cx);

        panel_b.update_in(cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::Stub,
                thread_id,
                Some(PathList::new(&[PathBuf::from("/project_b")])),
                None,
                false,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        crate::test_support::type_draft_prompt(&panel_b, "content in second panel", cx);
        let panel_a_blocks = panel_a.read_with(cx, |panel, cx| {
            panel
                .draft_prompt_blocks_if_in_memory(thread_id, cx)
                .expect("draft should be live in first panel")
        });
        assert!(
            panel_a_blocks.is_empty(),
            "first live draft copy should be empty"
        );

        let has_user_content = cx.update(|_, cx| {
            crate::draft_prompt_store::draft_has_user_content(
                thread_id,
                [&workspace_a, &workspace_b],
                cx,
            )
        });
        assert!(
            has_user_content,
            "a later live draft copy with content should keep the draft"
        );
    }

    #[test]
    fn test_build_conflict_resolution_prompt_single_conflict() {
        let conflicts = vec![ConflictContent {
            file_path: "src/main.rs".to_string(),
            conflict_text: "<<<<<<< HEAD\nlet x = 1;\n=======\nlet x = 2;\n>>>>>>> feature"
                .to_string(),
            ours_branch_name: "HEAD".to_string(),
            theirs_branch_name: "feature".to_string(),
        }];

        let blocks = build_conflict_resolution_prompt(&conflicts);
        // 2 Text blocks + 1 ResourceLink + 1 Resource for the conflict
        assert_eq!(
            blocks.len(),
            4,
            "expected 2 text + 1 resource link + 1 resource block"
        );

        let intro_text = expect_text_block(&blocks[0]);
        assert!(
            intro_text.contains("Please resolve the following merge conflict in"),
            "prompt should include single-conflict intro text"
        );

        match &blocks[1] {
            acp_v2::ContentBlock::ResourceLink(link) => {
                assert!(
                    link.uri.contains("file://"),
                    "resource link URI should use file scheme"
                );
                assert!(
                    link.uri.contains("main.rs"),
                    "resource link URI should reference file path"
                );
            }
            other => panic!("expected ResourceLink block, got {:?}", other),
        }

        let body_text = expect_text_block(&blocks[2]);
        assert!(
            body_text.contains("`HEAD` (ours)"),
            "prompt should mention ours branch"
        );
        assert!(
            body_text.contains("`feature` (theirs)"),
            "prompt should mention theirs branch"
        );
        assert!(
            body_text.contains("editing the file directly"),
            "prompt should instruct the agent to edit the file"
        );

        let (resource_text, resource_uri) = expect_resource_block(&blocks[3]);
        assert!(
            resource_text.contains("<<<<<<< HEAD"),
            "resource should contain the conflict text"
        );
        assert!(
            resource_uri.contains("merge-conflict"),
            "resource URI should use the merge-conflict scheme"
        );
        assert!(
            resource_uri.contains("main.rs"),
            "resource URI should reference the file path"
        );
    }

    #[test]
    fn test_build_conflict_resolution_prompt_multiple_conflicts_same_file() {
        let conflicts = vec![
            ConflictContent {
                file_path: "src/lib.rs".to_string(),
                conflict_text: "<<<<<<< main\nfn a() {}\n=======\nfn a_v2() {}\n>>>>>>> dev"
                    .to_string(),
                ours_branch_name: "main".to_string(),
                theirs_branch_name: "dev".to_string(),
            },
            ConflictContent {
                file_path: "src/lib.rs".to_string(),
                conflict_text: "<<<<<<< main\nfn b() {}\n=======\nfn b_v2() {}\n>>>>>>> dev"
                    .to_string(),
                ours_branch_name: "main".to_string(),
                theirs_branch_name: "dev".to_string(),
            },
        ];

        let blocks = build_conflict_resolution_prompt(&conflicts);
        // 1 Text instruction + 2 Resource blocks
        assert_eq!(blocks.len(), 3, "expected 1 text + 2 resource blocks");

        let text = expect_text_block(&blocks[0]);
        assert!(
            text.contains("all 2 merge conflicts"),
            "prompt should mention the total count"
        );
        assert!(
            text.contains("`main` (ours)"),
            "prompt should mention ours branch"
        );
        assert!(
            text.contains("`dev` (theirs)"),
            "prompt should mention theirs branch"
        );
        // Single file, so "file" not "files"
        assert!(
            text.contains("file directly"),
            "single file should use singular 'file'"
        );

        let (resource_a, _) = expect_resource_block(&blocks[1]);
        let (resource_b, _) = expect_resource_block(&blocks[2]);
        assert!(
            resource_a.contains("fn a()"),
            "first resource should contain first conflict"
        );
        assert!(
            resource_b.contains("fn b()"),
            "second resource should contain second conflict"
        );
    }

    #[test]
    fn test_build_conflict_resolution_prompt_multiple_conflicts_different_files() {
        let conflicts = vec![
            ConflictContent {
                file_path: "src/a.rs".to_string(),
                conflict_text: "<<<<<<< main\nA\n=======\nB\n>>>>>>> dev".to_string(),
                ours_branch_name: "main".to_string(),
                theirs_branch_name: "dev".to_string(),
            },
            ConflictContent {
                file_path: "src/b.rs".to_string(),
                conflict_text: "<<<<<<< main\nC\n=======\nD\n>>>>>>> dev".to_string(),
                ours_branch_name: "main".to_string(),
                theirs_branch_name: "dev".to_string(),
            },
        ];

        let blocks = build_conflict_resolution_prompt(&conflicts);
        // 1 Text instruction + 2 Resource blocks
        assert_eq!(blocks.len(), 3, "expected 1 text + 2 resource blocks");

        let text = expect_text_block(&blocks[0]);
        assert!(
            text.contains("files directly"),
            "multiple files should use plural 'files'"
        );

        let (_, uri_a) = expect_resource_block(&blocks[1]);
        let (_, uri_b) = expect_resource_block(&blocks[2]);
        assert!(
            uri_a.contains("a.rs"),
            "first resource URI should reference a.rs"
        );
        assert!(
            uri_b.contains("b.rs"),
            "second resource URI should reference b.rs"
        );
    }

    #[test]
    fn test_build_conflicted_files_resolution_prompt_file_paths_only() {
        let file_paths = vec![
            "src/main.rs".to_string(),
            "src/lib.rs".to_string(),
            "tests/integration.rs".to_string(),
        ];

        let blocks = build_conflicted_files_resolution_prompt(&file_paths);
        // 1 instruction Text block + (ResourceLink + newline Text) per file
        assert_eq!(
            blocks.len(),
            1 + (file_paths.len() * 2),
            "expected instruction text plus resource links and separators"
        );

        let text = expect_text_block(&blocks[0]);
        assert!(
            text.contains("unresolved merge conflicts"),
            "prompt should describe the task"
        );
        assert!(
            text.contains("conflict markers"),
            "prompt should mention conflict markers"
        );

        for (index, path) in file_paths.iter().enumerate() {
            let link_index = 1 + (index * 2);
            let newline_index = link_index + 1;

            match &blocks[link_index] {
                acp_v2::ContentBlock::ResourceLink(link) => {
                    assert!(
                        link.uri.contains("file://"),
                        "resource link URI should use file scheme"
                    );
                    assert!(
                        link.uri.contains(path),
                        "resource link URI should reference file path: {path}"
                    );
                }
                other => panic!(
                    "expected ResourceLink block at index {}, got {:?}",
                    link_index, other
                ),
            }

            let separator = expect_text_block(&blocks[newline_index]);
            assert_eq!(
                separator, "\n",
                "expected newline separator after each file"
            );
        }
    }

    #[test]
    fn test_build_conflict_resolution_prompt_empty_conflicts() {
        let blocks = build_conflict_resolution_prompt(&[]);
        assert!(
            blocks.is_empty(),
            "empty conflicts should produce no blocks, got {} blocks",
            blocks.len()
        );
    }

    #[test]
    fn test_build_conflicted_files_resolution_prompt_empty_paths() {
        let blocks = build_conflicted_files_resolution_prompt(&[]);
        assert!(
            blocks.is_empty(),
            "empty paths should produce no blocks, got {} blocks",
            blocks.len()
        );
    }

    #[test]
    fn test_conflict_resource_block_structure() {
        let conflict = ConflictContent {
            file_path: "src/utils.rs".to_string(),
            conflict_text: "<<<<<<< HEAD\nold code\n=======\nnew code\n>>>>>>> branch".to_string(),
            ours_branch_name: "HEAD".to_string(),
            theirs_branch_name: "branch".to_string(),
        };

        let block = conflict_resource_block(&conflict);
        let (text, uri) = expect_resource_block(&block);

        assert_eq!(
            text, conflict.conflict_text,
            "resource text should be the raw conflict"
        );
        assert!(
            uri.starts_with("zed:///agent/merge-conflict"),
            "URI should use the zed merge-conflict scheme, got: {uri}"
        );
        assert!(uri.contains("utils.rs"), "URI should encode the file path");
    }

    fn open_generating_thread_with_loadable_connection(
        panel: &Entity<AgentPanel>,
        connection: &StubAgentConnection,
        cx: &mut VisualTestContext,
    ) -> (acp_v2::SessionId, ThreadId) {
        open_thread_with_custom_connection(panel, connection.clone(), cx);
        let session_id = active_session_id(panel, cx);
        let thread_id = active_thread_id(panel, cx);
        send_message(panel, cx);
        cx.update(|_, cx| {
            connection.send_update(
                session_id.clone(),
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new("done".into())),
                cx,
            );
        });
        cx.run_until_parked();
        (session_id, thread_id)
    }

    fn open_idle_thread_with_non_loadable_connection(
        panel: &Entity<AgentPanel>,
        connection: &StubAgentConnection,
        cx: &mut VisualTestContext,
    ) -> (acp_v2::SessionId, ThreadId) {
        open_thread_with_custom_connection(panel, connection.clone(), cx);
        let session_id = active_session_id(panel, cx);
        let thread_id = active_thread_id(panel, cx);

        connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("done".into()),
        )]);
        send_message(panel, cx);

        (session_id, thread_id)
    }

    #[gpui::test]
    async fn thread_menu_forks_the_retained_source_without_retargeting(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_, cx| install_custom_agent("stub", cx));
        let connection = StubAgentConnection::new().with_supports_load_session(true);
        let (source, thread_id) =
            open_idle_thread_with_non_loadable_connection(&panel, &connection, &mut cx);
        open_thread_with_custom_connection(&panel, connection.clone(), &mut cx);
        assert_ne!(source, active_session_id(&panel, &cx));
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.fork_thread(thread_id, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(connection.fork_session_calls(), vec![(source, None)]);
    }

    #[gpui::test]
    async fn test_fork_thread_opens_a_fork_at_the_end_cursor(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_, cx| install_custom_agent("stub", cx));
        let connection = StubAgentConnection::new().with_supports_load_session(true);
        open_thread_with_custom_connection(&panel, connection.clone(), &mut cx);
        let source_session_id = active_session_id(&panel, &cx);
        connection.set_next_prompt_updates(vec![
            acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new("done".into()).message_id("reply"),
            ),
            acp::SessionUpdate::CursorUpdate(
                acp::CursorUpdate::new("end")
                    .capabilities(
                        acp::CursorCapabilities::new().fork(acp::CursorForkCapabilities::new()),
                    )
                    .anchor(acp::CursorAnchor::AgentMessage(
                        acp::CursorMessageAnchor::new("reply", acp::CursorAnchorPosition::After),
                    )),
            ),
        ]);
        send_message(&panel, &mut cx);

        let thread_id = active_thread_id(&panel, &cx);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.fork_thread(thread_id, window, cx)
        });
        cx.run_until_parked();

        assert_eq!(
            connection.fork_session_calls(),
            vec![(source_session_id.clone(), Some("end".into()))]
        );
        assert_eq!(
            active_session_id(&panel, &cx),
            format!("{source_session_id}-fork").into()
        );
    }

    #[gpui::test]
    async fn test_draft_promotion_creates_metadata_and_new_session_on_reload(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Register a shared stub connection and use Agent::Stub so the draft
        // (and any reloaded draft) uses it.
        let stub_connection =
            crate::test_support::set_stub_agent_connection(StubAgentConnection::new());
        stub_connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("Response".into()),
        )]);
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        // Verify the thread is considered a draft.
        panel.read_with(cx, |panel, cx| {
            assert!(
                panel.active_thread_is_draft(cx),
                "thread should be a draft before any message is sent"
            );
            assert!(
                panel.draft_thread.is_some(),
                "draft_thread field should be set"
            );
        });
        let draft_session_id = active_session_id(&panel, cx);
        let thread_id = active_thread_id(&panel, cx);

        // A draft thread is persisted with session_id: None.
        cx.update(|_window, cx| {
            let store = ThreadMetadataStore::global(cx).read(cx);
            let entry = store
                .entry(thread_id)
                .expect("draft thread should have a metadata row");
            assert!(
                entry.is_draft(),
                "draft thread metadata should have session_id=None, got {:?}",
                entry.session_id,
            );
        });

        // Type into the message editor; the editor observer pushes the text
        // into `AcpThread.draft_prompt`, which emits `PromptUpdated` and
        // persists the prompt to the kvp store.
        crate::test_support::type_draft_prompt(&panel, "Hello from draft", cx);
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let reloaded_panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load with draft should succeed");
        cx.run_until_parked();

        reloaded_panel.read_with(cx, |panel, cx| {
            assert!(
                panel.active_thread_is_draft(cx),
                "reloaded panel should still show the draft as active"
            );
            assert!(
                panel.active_view_is_new_draft(cx),
                "reloaded draft should still occupy the new-draft slot: \
                 what's in the new-draft slot stays there across restarts, \
                 regardless of whether it's also the active view"
            );
            let active_entity = panel.active_conversation_view().map(|v| v.entity_id());
            let draft_entity = panel.draft_thread.as_ref().map(|v| v.entity_id());
            assert!(
                active_entity.is_some() && active_entity == draft_entity,
                "active view and draft slot should share a single ConversationView entity \
                 (active={active_entity:?}, draft={draft_entity:?})"
            );
        });

        // Thread identity is stable across reload — the metadata row we wrote
        // pre-reload maps back to the same ConversationView.
        let reloaded_thread_id = active_thread_id(&reloaded_panel, cx);
        assert_eq!(
            reloaded_thread_id, thread_id,
            "reloaded draft should preserve its ThreadId"
        );

        // ACP session_id is NOT preserved: drafts don't persist a session id,
        // so the reloaded ConversationView opens a fresh ACP session.
        let reloaded_session_id = active_session_id(&reloaded_panel, cx);
        assert_ne!(
            reloaded_session_id, draft_session_id,
            "reloaded draft should have a fresh ACP session ID"
        );

        let restored_text =
            reloaded_panel.read_with(cx, |panel, cx| panel.editor_text(reloaded_thread_id, cx));
        assert_eq!(
            restored_text.as_deref(),
            Some("Hello from draft"),
            "draft prompt text should be restored from the draft-prompt kvp store"
        );

        // Send a message on the reloaded panel — this promotes the draft to a
        // real thread. `ThreadId` stays the same; `session_id` is populated.
        let panel = reloaded_panel;
        let promoted_session_id = reloaded_session_id;
        send_message(&panel, cx);

        panel.read_with(cx, |panel, cx| {
            assert!(
                !panel.active_thread_is_draft(cx),
                "thread should no longer be a draft after sending a message"
            );
            assert!(
                panel.draft_thread.is_none(),
                "draft_thread should be None after promotion"
            );
            assert_eq!(
                panel.active_thread_id(cx),
                Some(thread_id),
                "same ThreadId should remain active after promotion"
            );
        });

        cx.update(|_window, cx| {
            let store = ThreadMetadataStore::global(cx).read(cx);
            let metadata = store
                .entry(thread_id)
                .expect("promoted thread should have metadata");
            assert!(
                !metadata.is_draft(),
                "promoted thread metadata should no longer be a draft"
            );
            assert_eq!(
                metadata.session_id.as_ref(),
                Some(&promoted_session_id),
                "metadata session_id should match the thread's ACP session"
            );
        });

        // Serialize the panel, then reload it again.
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        // The second load should restore the promoted real thread, keyed by
        // its session_id.
        loaded_panel.read_with(cx, |panel, cx| {
            let active_id = panel.active_thread_id(cx);
            assert_eq!(
                active_id,
                Some(thread_id),
                "loaded panel should restore the promoted thread"
            );
            assert!(
                !panel.active_thread_is_draft(cx),
                "restored thread should not be a draft"
            );
        });
    }

    #[gpui::test]
    async fn test_new_draft_survives_reload_when_real_thread_is_active(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();
        workspace.update(cx, |workspace, _cx| workspace.set_random_database_id());

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Register a shared stub connection under `Agent::Stub` so every
        // ConversationView the panel creates in this test (including any
        // post-reload rehydrations) reaches Connected synchronously.
        let stub_connection =
            crate::test_support::set_stub_agent_connection(StubAgentConnection::new());
        stub_connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("ok".into()),
        )]);

        // 1. Create a real thread by sending a message.
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();
        crate::test_support::send_message(&panel, cx);
        let real_thread_id = crate::test_support::active_thread_id(&panel, cx);
        let real_session_id = crate::test_support::active_session_id(&panel, cx);
        cx.run_until_parked();

        // 2. Open a draft, type into it, then press Cmd-N again to
        //    park it into retained_threads as a *retained* draft.
        panel.update_in(cx, |panel, window, cx| {
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();
        let retained_draft_id = crate::test_support::active_thread_id(&panel, cx);
        crate::test_support::type_draft_prompt(&panel, "retained draft text", cx);

        panel.update_in(cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx);
        });
        cx.run_until_parked();

        // The pre-existing draft is now in retained_threads (parked),
        // and a fresh empty ephemeral new-draft is active.
        panel.read_with(cx, |panel, cx| {
            assert!(
                panel.retained_threads.contains_key(&retained_draft_id),
                "first draft with content should be parked into retained_threads"
            );
            assert_ne!(
                panel.active_thread_id(cx),
                Some(retained_draft_id),
                "active view should be a fresh ephemeral draft, not the retained one"
            );
        });

        // 3. Type into the new ephemeral draft.
        let draft_thread_id = crate::test_support::active_thread_id(&panel, cx);
        crate::test_support::type_draft_prompt(&panel, "in-flight draft text", cx);

        // Sanity-check: both drafts' text has been persisted to the kvp
        // store via the editor observer / PromptUpdated chain.
        let (ephemeral_kvp, retained_kvp) = cx.update(|_, cx| {
            (
                crate::draft_prompt_store::read(draft_thread_id, cx),
                crate::draft_prompt_store::read(retained_draft_id, cx),
            )
        });
        assert!(
            ephemeral_kvp.is_some(),
            "ephemeral draft's prompt should be in the kvp store"
        );
        assert!(
            retained_kvp.is_some(),
            "retained draft's prompt should be in the kvp store"
        );

        assert_ne!(real_thread_id, draft_thread_id);
        assert_ne!(retained_draft_id, draft_thread_id);
        panel.read_with(cx, |panel, cx| {
            assert!(
                panel.active_view_is_new_draft(cx),
                "draft should currently occupy the new-draft slot"
            );
        });

        // 4. Switch the active view back to the real thread. The ephemeral
        //    draft has content, so it gets parked into `retained_threads`
        //    immediately (the `draft_thread` slot is cleared).
        panel.update_in(cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::Stub,
                real_thread_id,
                None,
                None,
                false,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.active_thread_id(cx), Some(real_thread_id));
            assert!(!panel.active_view_is_new_draft(cx));
        });

        // 5. Serialize + reload.
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();
        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        // 6. The real thread is the active view on reload. The draft
        //    was parked when the user navigated away, so the draft_thread
        //    slot is empty.
        loaded_panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.active_thread_id(cx),
                Some(real_thread_id),
                "real thread should be the active view after reload"
            );
            assert!(
                !panel.active_thread_is_draft(cx),
                "real thread is not a draft"
            );
            assert!(
                panel.draft_thread.is_none(),
                "draft_thread slot should be empty since the draft was parked on navigate-away"
            );
        });

        // 7. All three threads' metadata rows survive the reload.
        cx.update(|_window, cx| {
            let store = ThreadMetadataStore::global(cx).read(cx);
            let ephemeral_row = store
                .entry(draft_thread_id)
                .expect("ephemeral draft metadata row should survive reload");
            assert!(
                ephemeral_row.is_draft(),
                "ephemeral draft row should still be a draft"
            );
            let retained_row = store
                .entry(retained_draft_id)
                .expect("retained draft metadata row should survive reload");
            assert!(
                retained_row.is_draft(),
                "retained draft row should still be a draft"
            );
            let real_row = store
                .entry(real_thread_id)
                .expect("real thread metadata row should survive reload");
            assert_eq!(real_row.session_id.as_ref(), Some(&real_session_id));
        });

        // 8. Opening the parked draft via load_agent_thread activates
        //    a fresh ConversationView and exposes its kvp-seeded prompt
        //    text in the editor.
        loaded_panel.update_in(cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::Stub,
                draft_thread_id,
                None,
                None,
                false,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let restored_ephemeral_text =
            loaded_panel.read_with(cx, |panel, cx| panel.editor_text(draft_thread_id, cx));
        assert_eq!(
            restored_ephemeral_text.as_deref(),
            Some("in-flight draft text"),
            "ephemeral draft prompt text should be restored from the kvp store"
        );

        // 9. Opening the retained draft via load_agent_thread builds a
        //    fresh ConversationView (since retained_threads was not
        //    carried across the reload) and seeds its editor from the
        //    kvp store.
        loaded_panel.update_in(cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::Stub,
                retained_draft_id,
                None,
                None,
                false,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let restored_retained_text =
            loaded_panel.read_with(cx, |panel, cx| panel.editor_text(retained_draft_id, cx));
        assert_eq!(
            restored_retained_text.as_deref(),
            Some("retained draft text"),
            "retained draft prompt text should be restored from the kvp store"
        );
    }

    #[gpui::test]
    async fn test_reloaded_ephemeral_draft_preserves_original_agent(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();
        workspace.update(cx, |workspace, _cx| workspace.set_random_database_id());

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        let _stub_connection =
            crate::test_support::set_stub_agent_connection(StubAgentConnection::new());
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        let draft_thread_id = crate::test_support::active_thread_id(&panel, cx);
        crate::test_support::type_draft_prompt(&panel, "pinned to stub", cx);

        // Diverge `selected_agent` from the draft's bound agent before
        // serialize.
        let other_agent = Agent::Custom {
            id: "other-agent".into(),
        };
        panel.update(cx, |panel, _cx| {
            panel.selected_agent = other_agent.clone();
        });
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        // Sanity-check: the draft's metadata row has agent_id="stub",
        // not "other-agent".
        cx.update(|_, cx| {
            let store = ThreadMetadataStore::global(cx).read(cx);
            let row = store
                .entry(draft_thread_id)
                .expect("draft metadata row should exist");
            assert_eq!(
                row.agent_id.as_ref(),
                "stub",
                "draft metadata should retain its original agent binding"
            );
        });

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let reloaded_panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        reloaded_panel.read_with(cx, |panel, cx| {
            let draft_view = panel
                .draft_thread
                .as_ref()
                .expect("draft slot should be repopulated");
            assert_eq!(
                draft_view.read(cx).thread_id,
                draft_thread_id,
                "restored draft should have the same ThreadId"
            );
            assert_eq!(
                draft_view.read(cx).agent_key(),
                &Agent::Stub,
                "restored draft should still be bound to its original Agent::Stub, \
                 not the panel's current `selected_agent`"
            );
        });
    }

    #[gpui::test]
    async fn test_empty_workspace_does_not_create_agent_entries(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel
                    .connection_store()
                    .read(cx)
                    .connection_status(&Agent::NativeAgent, cx),
                crate::agent_connection_store::AgentConnectionStatus::Disconnected,
                "empty workspaces should not start the native agent connection"
            );
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx);
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
            panel.new_external_agent_thread(
                &NewExternalAgentThread {
                    agent: AgentId::new("external-agent"),
                },
                window,
                cx,
            );
        });
        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            assert!(
                panel.active_conversation_view().is_none(),
                "empty workspaces should not create agent threads"
            );
            assert!(
                panel.draft_thread.is_none(),
                "empty workspaces should not create draft threads"
            );
            assert!(
                panel.terminals(cx).is_empty(),
                "empty workspaces should not create agent panel terminals"
            );
        });

        cx.update(|_, cx| {
            cx.update_flags(true, vec!["agent-panel-terminal".to_string()]);
        });
        panel.update_in(cx, |panel, window, cx| {
            panel.new_terminal(None, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            assert!(
                panel.terminals(cx).is_empty(),
                "empty workspaces should not create terminals after the terminal feature is enabled"
            );
            assert_eq!(
                panel
                    .connection_store()
                    .read(cx)
                    .connection_status(&Agent::NativeAgent, cx),
                crate::agent_connection_store::AgentConnectionStatus::Disconnected,
                "empty workspace actions should not start the native agent connection"
            );
        });
    }

    struct DelayedSelectionAgentServer {
        ready: async_channel::Receiver<()>,
    }

    impl AgentServer for DelayedSelectionAgentServer {
        fn logo(&self) -> IconName {
            IconName::LumaAgent
        }

        fn agent_id(&self) -> AgentId {
            AgentId::new("delayed-selection")
        }

        fn connect(
            &self,
            _delegate: agent_servers::AgentServerDelegate,
            _project: Entity<Project>,
            cx: &mut App,
        ) -> Task<Result<Rc<dyn AgentConnection>>> {
            let ready = self.ready.clone();
            cx.spawn(async move |_| {
                ready.recv().await?;
                Ok(Rc::new(StubAgentConnection::new()) as Rc<dyn AgentConnection>)
            })
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    #[gpui::test]
    async fn test_quality_context_appends_issue_snapshot_to_draft(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        trust_fixture(&mut cx);
        let (workspace, project) = panel.read_with(&cx, |panel, _| {
            (
                panel.workspace.upgrade().expect("workspace"),
                panel.project.clone(),
            )
        });
        let buffer = project
            .update(&mut cx, |project, cx| {
                let path = project
                    .find_project_path("file.txt", cx)
                    .expect("issue file");
                project.open_buffer(path, cx)
            })
            .await
            .expect("issue buffer");
        let (release, ready) = async_channel::bounded(1);
        let conversation = panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_draft_with_server(
                Rc::new(DelayedSelectionAgentServer { ready }),
                window,
                cx,
            );
            panel.active_conversation_view().cloned().expect("draft")
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            let other = project.update(cx, |project, cx| {
                project.create_local_buffer("unrelated editor", None, false, cx)
            });
            let editor = cx.new(|cx| Editor::for_buffer(other, Some(project.clone()), window, cx));
            workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
        });
        let add_issue = |summary: &str, cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                let source = buffer.read(cx);
                AgentPanel::add_quality_context(
                    workspace.clone(),
                    buffer.clone(),
                    source.anchor_before(6)..source.anchor_after(11),
                    summary.to_owned(),
                    window,
                    cx,
                )
            })
        };
        buffer.update(&mut cx, |buffer, cx| {
            buffer.set_text("first\nissue\n", cx);
        });
        add_issue("Explain rule S1", &mut cx).expect("queue issue");
        assert!(conversation.read_with(&cx, |view, _| view.has_pending_selections()));
        buffer.update(&mut cx, |buffer, cx| {
            buffer.set_text("first\nother\n", cx);
        });
        release.try_send(()).expect("release agent startup");
        cx.run_until_parked();
        let thread = conversation.read_with(&cx, |view, _| {
            view.active_thread().cloned().expect("thread")
        });
        let draft = thread.read_with(&cx, |thread, _| thread.message_editor.clone());
        draft.update_in(&mut cx, |editor, window, cx| {
            editor.set_cursor_offset(0, window, cx);
        });
        add_issue("Fix rule S2", &mut cx).expect("append issue");
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(draft.focus_handle(cx).is_focused(window));
            assert!(thread.read(cx).thread.read(cx).entries().is_empty());
            assert!(!thread.read(cx).has_queued_messages());
        });
        let (blocks, _) = draft
            .update(&mut cx, |editor, cx| editor.contents(true, cx))
            .await
            .expect("draft context");
        let mut chunks = Vec::new();
        for block in blocks {
            match block {
                acp_v2::ContentBlock::Resource(resource) => {
                    if let acp_v2::EmbeddedResourceResource::TextResourceContents(content) =
                        resource.resource
                    {
                        assert!(content.uri.ends_with("file.txt#L2:2"));
                        chunks.push(content.text);
                    }
                }
                acp_v2::ContentBlock::Text(text) => chunks.push(text.text.trim().to_owned()),
                _ => {}
            }
        }
        assert_eq!(chunks, ["issue", "Explain rule S1", "other", "Fix rule S2"]);

        draft.update(&mut cx, |editor, cx| editor.set_read_only(true, cx));
        assert!(add_issue("read-only", &mut cx).is_err());
        panel.update_in(&mut cx, |panel, window, cx| {
            panel
                .insert_test_terminal("Terminal", true, window, cx)
                .expect("display-only terminal");
        });
        let error = add_issue("terminal", &mut cx).expect_err("terminal must reject drafts");
        assert!(error.to_string().contains("Terminal"));
    }

    #[gpui::test]
    async fn test_add_selection_to_loading_thread(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        trust_fixture(&mut cx);
        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let (workspace, project, previous) = panel.read_with(&cx, |panel, _cx| {
            (
                panel.workspace.upgrade().expect("workspace must exist"),
                panel.project.clone(),
                panel
                    .active_conversation_view()
                    .cloned()
                    .expect("previous conversation must exist"),
            )
        });
        let previous_editor = previous.read_with(&cx, |view, cx| {
            view.active_thread()
                .expect("previous thread must be ready")
                .read(cx)
                .message_editor
                .clone()
        });
        previous_editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("Keep this draft", window, cx);
        });
        let editor = workspace.update_in(&mut cx, |workspace, window, cx| {
            let buffer = project.update(cx, |project, cx| {
                project.create_local_buffer("first selection\nsecond selection\n", None, false, cx)
            });
            let editor = cx.new(|cx| Editor::for_buffer(buffer, Some(project.clone()), window, cx));
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
            editor
        });
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([text::Point::new(0, 0)..text::Point::new(0, 15)]);
            });
        });

        let (release, ready) = async_channel::bounded(1);
        panel.update(&mut cx, |panel, cx| {
            let server = Rc::new(DelayedSelectionAgentServer { ready });
            let agent = Agent::Custom {
                id: server.agent_id(),
            };
            install_custom_agent(server.agent_id().0.as_ref(), cx);
            panel.connection_store.update(cx, |store, cx| {
                store.request_connection(agent.clone(), server, cx);
            });
            panel.set_selected_agent_and_persist(agent, cx);
            panel.set_last_created_entry_kind_from_user_action(AgentPanelEntryKind::Thread, cx);
        });
        trust_fixture(&mut cx);
        cx.update(|_, cx| {
            cx.bind_keys([gpui::KeyBinding::new(
                "ctrl-alt-q",
                settings::ActionSequence(vec![
                    ToggleFocus.boxed_clone(),
                    NewThread.boxed_clone(),
                    ToggleFocus.boxed_clone(),
                    AddSelectionToThread.boxed_clone(),
                ]),
                Some("Workspace"),
            )]);
        });
        cx.focus(&editor);
        cx.simulate_keystrokes("ctrl-alt-q");
        cx.run_until_parked();

        let conversation = panel.read_with(&cx, |panel, _| {
            panel
                .active_conversation_view()
                .cloned()
                .expect("new conversation must exist")
        });
        assert_ne!(conversation.entity_id(), previous.entity_id());
        assert!(conversation.read_with(&cx, |view, _| view.active_thread().is_none()));

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([text::Point::new(1, 0)..text::Point::new(1, 16)]);
            });
        });
        cx.focus(&editor);
        workspace.update_in(&mut cx, |_, window, cx| {
            window.dispatch_action(AddSelectionToThread.boxed_clone(), cx);
        });
        cx.run_until_parked();
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([text::Point::new(2, 0)..text::Point::new(2, 0)]);
            });
        });
        cx.focus(&editor);
        release.try_send(()).expect("startup gate must remain open");
        cx.run_until_parked();

        let message_editor = conversation.read_with(&cx, |view, cx| {
            let thread = view
                .active_thread()
                .expect("thread must finish loading")
                .read(cx);
            assert!(thread.thread.read(cx).entries().is_empty());
            thread.message_editor.clone()
        });
        let (contents, _) = message_editor
            .update(&mut cx, |editor, cx| editor.contents(true, cx))
            .await
            .expect("selections must resolve");
        let selections = contents
            .iter()
            .filter_map(|block| match block {
                acp_v2::ContentBlock::Resource(resource) => match &resource.resource {
                    acp_v2::EmbeddedResourceResource::TextResourceContents(content) => {
                        Some(content.text.as_str())
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(selections, ["first selection", "second selection"]);
        assert_eq!(
            previous_editor.read_with(&cx, |editor, cx| editor.text(cx)),
            "Keep this draft"
        );
        cx.update(|window, cx| {
            assert!(editor.focus_handle(cx).is_focused(window));
        });
    }

    #[gpui::test]
    async fn test_loading_selection_survives_draft_retention(cx: &mut TestAppContext) {
        assert_loading_selection_removal(cx, false).await;
    }

    #[gpui::test]
    async fn test_loading_selection_is_discarded_with_active_draft(cx: &mut TestAppContext) {
        assert_loading_selection_removal(cx, true).await;
    }

    async fn assert_loading_selection_removal(cx: &mut TestAppContext, remove_active: bool) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let (release, ready) = async_channel::bounded(1);
        let conversation = panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_draft_with_server(
                Rc::new(DelayedSelectionAgentServer { ready }),
                window,
                cx,
            );
            let conversation = panel
                .active_conversation_view()
                .cloned()
                .expect("draft must exist");
            conversation.update(cx, |view, cx| {
                view.insert_selection(
                    AgentContextSelection::Terminal(vec!["pending context".into()]),
                    window,
                    cx,
                );
            });
            panel.selected_agent = Agent::Stub;
            let draft = panel.ensure_draft(AgentThreadSource::AgentPanel, window, cx);
            assert_eq!(draft.entity_id(), conversation.entity_id());
            assert!(panel.draft_has_content(&conversation, cx));
            AgentSettings::override_global(
                AgentSettings {
                    max_idle_retained_threads: 0,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
            panel.new_thread(&NewThread, window, cx);
            panel.cleanup_retained_threads(cx);
            assert!(
                panel
                    .retained_threads
                    .contains_key(&conversation.read(cx).thread_id)
            );
            conversation
        });
        cx.run_until_parked();
        let current = panel.read_with(&cx, |panel, _| {
            panel
                .active_conversation_view()
                .cloned()
                .expect("replacement draft must exist")
        });
        assert_ne!(conversation.entity_id(), current.entity_id());
        if remove_active {
            panel.update_in(&mut cx, |panel, window, cx| {
                panel.set_base_view(
                    BaseView::AgentThread {
                        conversation_view: conversation.clone(),
                    },
                    false,
                    window,
                    cx,
                );
            });
        }
        let workspace = panel.read_with(&cx, |panel, _| {
            panel.workspace.upgrade().expect("workspace must exist")
        });
        cx.focus(&workspace);
        let focused = cx.update(|window, cx| window.focused(cx));
        let thread_id = conversation.read_with(&cx, |view, _| view.thread_id);
        let removed = conversation.downgrade();
        drop(conversation);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.remove_thread(thread_id, window, cx);
        });
        cx.run_until_parked();
        assert!(removed.upgrade().is_none());
        release
            .try_send(())
            .expect("connection store must retain the startup gate");
        cx.run_until_parked();
        current.read_with(&cx, |view, cx| {
            let thread = view
                .active_thread()
                .expect("replacement must be ready")
                .read(cx);
            assert!(thread.message_editor.read(cx).text(cx).is_empty());
            assert!(thread.thread.read(cx).entries().is_empty());
        });
        assert_eq!(cx.update(|window, cx| window.focused(cx)), focused);
    }

    #[gpui::test]
    async fn test_add_selection_to_terminal_thread_pastes_mention(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({ "file.rs": "line one\nline two\nline three\n" }),
        )
        .await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Make a terminal thread the active conversation. A display-only terminal
        // avoids spawning a real shell; its working directory is supplied directly
        // so the mention resolves relative to it. No agent is started inside it.
        let terminal_id = TerminalId::new();
        panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_display_only_terminal(
                    terminal_id,
                    None,
                    Some(PathBuf::from("/project")),
                    Some("Terminal".into()),
                    None,
                    None,
                    true,
                    true,
                    false,
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
            .expect("display-only terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.active_terminal_id(), Some(terminal_id));
            assert!(panel.active_conversation_view().is_none());
        });

        // Open the file in the center pane so the selection comes from a
        // worktree-backed editor (with a project path).
        workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.open_paths(
                    vec![PathBuf::from("/project/file.rs")],
                    workspace::OpenOptions::default(),
                    None,
                    window,
                    cx,
                )
            })
            .await;
        cx.run_until_parked();

        let editor = workspace.update(&mut cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.act_as::<Editor>(cx))
                .expect("opened file should be an editor")
        });

        cx.focus(&editor);
        cx.run_until_parked();

        let terminal = panel.read_with(&cx, |panel, cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should exist")
                .view
                .read(cx)
                .terminal()
                .clone()
        });
        // Drop any input the terminal may have received during setup.
        terminal.update(&mut cx, |terminal, _| {
            terminal.take_input_log();
        });

        workspace.update_in(&mut cx, |_, window, cx| {
            window.dispatch_action(AddSelectionToThread.boxed_clone(), cx);
        });
        cx.run_until_parked();
        let pasted_current_line: String = terminal
            .update(&mut cx, |terminal, _| terminal.take_input_log())
            .into_iter()
            .map(|bytes| String::from_utf8(bytes).expect("pasted bytes should be valid UTF-8"))
            .collect();
        assert_eq!(pasted_current_line, "file.rs:1 ");

        // Now highlight a portion of the file: from the start of line 2 into line 3.
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([text::Point::new(1, 0)..text::Point::new(2, 4)]);
            });
        });
        cx.run_until_parked();

        workspace.update_in(&mut cx, |_, window, cx| {
            window.dispatch_action(AddSelectionToThread.boxed_clone(), cx);
        });
        cx.run_until_parked();

        let pasted: String = terminal
            .update(&mut cx, |terminal, _| terminal.take_input_log())
            .into_iter()
            .map(|bytes| String::from_utf8(bytes).expect("pasted bytes should be valid UTF-8"))
            .collect();

        // Lines are 1-based and inclusive; the path is presented as
        // `<rel-path>:<start>-<end>`, with a trailing space.
        assert_eq!(pasted, "file.rs:2-3 ");
    }

    #[gpui::test]
    async fn disabled_worktree_blocks_native_external_and_terminal_startup(
        cx: &mut TestAppContext,
    ) {
        use gpui::BorrowAppContext as _;
        use settings::{LocalSettingsKind, LocalSettingsPath};
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        trust_fixture(&mut cx);
        cx.update(|_, cx| {
            install_custom_agent("external-disabled", cx);
            let tree = panel
                .read(cx)
                .project
                .read(cx)
                .visible_worktrees(cx)
                .next()
                .expect("project")
                .read(cx)
                .id();
            cx.update_global::<SettingsStore, _>(|settings, cx| {
                settings
                    .set_local_settings(
                        tree,
                        LocalSettingsPath::InWorktree(util::rel_path::RelPath::empty().into()),
                        LocalSettingsKind::Settings,
                        Some(r#"{"disable_ai":true}"#),
                        cx,
                    )
                    .expect("worktree AI policy");
            });
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            // SettingsStore saturates the global switch with every local opt-out.
            // Also check the worktree gate independently of the merged value.
            assert!(project::DisableAiSettings::get_global(cx).disable_ai);
            assert!(ai_disabled(panel.read(cx).project.read(cx), cx));
            project::DisableAiSettings::override_global(
                project::DisableAiSettings { disable_ai: false },
                cx,
            );
        });
        workspace.read_with(&cx, |workspace, cx| {
            assert!(!project::DisableAiSettings::get_global(cx).disable_ai);
            for choice in [
                NewThreadChoice::NativeRuntime(NativeProvider::Codex),
                NewThreadChoice::AgentTerminal(NativeProvider::Claude),
                NewThreadChoice::External("external-disabled".into()),
            ] {
                assert!(!choice.available_in(workspace, cx));
            }
            assert!(NewThreadChoice::Terminal.available_in(workspace, cx));
        });
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.new_agent_terminal(
                NativeProvider::Claude,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
            assert!(panel.pending_terminal_spawn.is_none());
            assert!(panel.terminals(cx).is_empty());
        });
    }

    #[gpui::test]
    async fn agent_terminal_refuses_unverified_selection_and_external_path_pastes(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = setup_workspace_with_files(
            cx,
            json!({"file.txt":"hello", "credentials.json":"private"}),
        )
        .await;
        let id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_agent_terminal(Agent::default(), "CLI", true, window, cx)
            })
            .expect("agent terminal");
        let terminal = panel.read_with(&cx, |panel, cx| {
            panel
                .terminals
                .get(&id)
                .expect("CLI")
                .view
                .read(cx)
                .terminal()
                .clone()
        });
        workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.open_paths(
                    vec![PathBuf::from("/project/file.txt")],
                    workspace::OpenOptions::default(),
                    None,
                    window,
                    cx,
                )
            })
            .await;
        cx.run_until_parked();
        let editor = workspace.read_with(&cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.act_as::<Editor>(cx))
                .expect("editor")
        });
        cx.focus(&editor);
        cx.run_until_parked();
        terminal.update(&mut cx, |terminal, _| terminal.take_input_log());
        workspace.update_in(&mut cx, |_, window, cx| {
            window.dispatch_action(AddSelectionToThread.boxed_clone(), cx)
        });
        cx.run_until_parked();
        assert!(
            terminal
                .update(&mut cx, |terminal, _| terminal.take_input_log())
                .is_empty(),
            "unverified target received an editor path"
        );
        panel.update_in(&mut cx, |panel, window, cx| {
            let path = panel
                .project
                .read(cx)
                .find_project_path("credentials.json", cx)
                .expect("sensitive file");
            panel.handle_drop(vec![path], vec![], window, cx);
        });
        cx.run_until_parked();
        assert!(
            terminal
                .update(&mut cx, |terminal, _| terminal.take_input_log())
                .is_empty(),
            "CLI received an internal restricted path"
        );
        trust_fixture(&mut cx);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.handle_external_paths_drop(
                &ExternalPaths(vec![PathBuf::from("/other/file.rs")].into()),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        assert!(
            terminal
                .update(&mut cx, |terminal, _| terminal.take_input_log())
                .is_empty(),
            "CLI received an out-of-project path"
        );
    }

    async fn setup_panel(cx: &mut TestAppContext) -> (Entity<AgentPanel>, VisualTestContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        (panel, cx)
    }

    async fn setup_visible_panel(
        cx: &mut TestAppContext,
    ) -> (Entity<AgentPanel>, VisualTestContext) {
        setup_visible_panel_with_sidebar(cx, true).await
    }

    async fn setup_visible_panel_with_sidebar(
        cx: &mut TestAppContext,
        threads_list_active: bool,
    ) -> (Entity<AgentPanel>, VisualTestContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Always,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);
        register_test_sidebar(threads_list_active, &mut cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.focus_panel::<AgentPanel>(window, cx);
            panel
        });

        (panel, cx)
    }

    fn expected_terminal_drop_text(paths: &[PathBuf]) -> String {
        let mut text = String::new();
        for path in paths {
            text.push(' ');
            text.push_str(&shlex::try_quote(path.to_str().unwrap()).unwrap());
        }
        text.push(' ');
        text
    }

    #[gpui::test]
    async fn test_terminal_external_image_drop_writes_path(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_, cx| {
            cx.update_flags(true, vec!["agent-panel-terminal".to_string()]);
        });

        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Image Upload", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        let terminal = panel.read_with(&cx, |panel, cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel")
                .view
                .read(cx)
                .terminal()
                .clone()
        });
        terminal.update(&mut cx, |terminal, _cx| terminal.take_input_log());

        let image_path = PathBuf::from("/tmp/dropped-image.png");
        panel.update_in(&mut cx, |panel, window, cx| {
            let external_paths = ExternalPaths(vec![image_path.clone()].into());
            panel.paste_external_paths_into_active_terminal(&external_paths, window, cx);
        });

        let mut input_log = terminal.update(&mut cx, |terminal, _cx| terminal.take_input_log());
        assert_eq!(input_log.len(), 1, "expected one write to the terminal");
        let written =
            String::from_utf8(input_log.remove(0)).expect("terminal write should be valid UTF-8");
        assert_eq!(
            written,
            expected_terminal_drop_text(std::slice::from_ref(&image_path))
        );
    }

    #[gpui::test]
    async fn test_terminal_external_paths_drop_handler_writes_image_path(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_, cx| {
            cx.update_flags(true, vec!["agent-panel-terminal".to_string()]);
        });

        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Image Upload", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        let terminal = panel.read_with(&cx, |panel, cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel")
                .view
                .read(cx)
                .terminal()
                .clone()
        });
        terminal.update(&mut cx, |terminal, _cx| terminal.take_input_log());

        let image_path = PathBuf::from("/tmp/dropped-image.png");
        panel.update_in(&mut cx, |panel, window, cx| {
            let external_paths = ExternalPaths(vec![image_path.clone()].into());
            panel.handle_external_paths_drop(&external_paths, window, cx);
        });

        let mut input_log = terminal.update(&mut cx, |terminal, _cx| terminal.take_input_log());
        assert_eq!(input_log.len(), 1, "expected one write to the terminal");
        let written =
            String::from_utf8(input_log.remove(0)).expect("terminal write should be valid UTF-8");
        assert_eq!(
            written,
            expected_terminal_drop_text(std::slice::from_ref(&image_path))
        );
    }

    #[gpui::test]
    async fn test_dragged_terminal_tab_moves_into_agent_panel(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_, cx| {
            cx.update_flags(true, vec!["agent-panel-terminal".to_string()]);
        });

        let workspace = panel
            .read_with(&cx, |panel, _cx| panel.workspace.upgrade())
            .expect("workspace should still be open");
        let (source_pane, terminal_view, dragged_tab) =
            workspace.update_in(&mut cx, |workspace, window, cx| {
                let source_pane = workspace.active_pane().clone();
                let project = workspace.project().clone();
                let settings = TerminalSettings::get_global(cx).clone();
                let path_style = project.read(cx).path_style(cx);
                let terminal = cx.new(|cx| {
                    terminal::TerminalBuilder::new_display_only(
                        settings.cursor_shape,
                        settings.alternate_scroll,
                        settings.max_scroll_history_lines,
                        0,
                        cx.background_executor(),
                        path_style,
                    )
                    .subscribe(cx)
                });
                let terminal_view = cx.new(|cx| {
                    let mut view = TerminalView::new(
                        terminal,
                        workspace.weak_handle(),
                        workspace.database_id(),
                        project.downgrade(),
                        window,
                        cx,
                    );
                    view.set_custom_title(Some("Moved Terminal".to_string()), cx);
                    view
                });
                source_pane.update(cx, |pane, cx| {
                    pane.add_item(
                        Box::new(terminal_view.clone()),
                        true,
                        false,
                        None,
                        window,
                        cx,
                    );
                });

                let dragged_tab = DraggedTab {
                    pane: source_pane.clone(),
                    item: Box::new(terminal_view.clone()),
                    ix: 0,
                    detail: 0,
                    is_active: true,
                };
                (source_pane, terminal_view, dragged_tab)
            });

        let handled = panel.update_in(&mut cx, |panel, window, cx| {
            panel.handle_dragged_terminal_tab(&dragged_tab, window, cx)
        });
        assert!(
            handled,
            "terminal tab drop should be handled by the agent panel"
        );

        source_pane.read_with(&cx, |pane, _cx| {
            assert_eq!(
                pane.items_len(),
                0,
                "terminal should move out of source pane"
            );
        });
        panel.read_with(&cx, |panel, cx| {
            let terminal_id = panel
                .active_terminal_id()
                .expect("moved terminal should become active");
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("moved terminal should be registered");
            assert_eq!(terminal.view.entity_id(), terminal_view.entity_id());
            assert_eq!(
                terminal.custom_title(cx).as_deref(),
                Some("Moved Terminal"),
                "custom title should be preserved"
            );
        });
    }

    #[gpui::test]
    async fn test_external_file_drop_on_thread_does_not_paste_into_later_terminal(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            cx.update_flags(true, vec!["agent-panel-terminal".to_string()]);
        });

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        fs.insert_tree("/project", json!({ "file.txt": "content" }))
            .await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);
        trust_fixture(&mut cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let thread_id = active_thread_id(&panel, &cx);

        let file_path = PathBuf::from("/project/file.txt");
        panel.update_in(&mut cx, |panel, window, cx| {
            let external_paths = ExternalPaths(vec![file_path.clone()].into());
            panel.handle_external_paths_drop(&external_paths, window, cx);
        });

        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Drop Target", true, window, cx)
            })
            .expect("test terminal should be inserted");
        let terminal = panel.read_with(&cx, |panel, cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel")
                .view
                .read(cx)
                .terminal()
                .clone()
        });
        terminal.update(&mut cx, |terminal, _cx| terminal.take_input_log());

        cx.run_until_parked();

        let input_log = terminal.update(&mut cx, |terminal, _cx| terminal.take_input_log());
        assert!(
            input_log.is_empty(),
            "thread drop completion should not write to the active terminal"
        );

        let expected_uri = MentionUri::File {
            abs_path: file_path,
        }
        .to_uri()
        .to_string();
        let expected_text = format!("[@file.txt]({expected_uri}) ");
        let actual_text = panel.read_with(&cx, |panel, cx| panel.editor_text(thread_id, cx));
        assert_eq!(actual_text.as_deref(), Some(expected_text.as_str()));
    }

    #[gpui::test]
    async fn test_terminal_entry_kind_controls_new_entry(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        panel.read_with(&cx, |panel, cx| {
            assert!(panel.project.read(cx).supports_terminal(cx));
            assert!(!panel.should_create_terminal_for_new_entry(cx));
        });

        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            assert_eq!(panel.active_terminal_id(), Some(terminal_id));
            assert!(panel.has_terminal(terminal_id));
            assert!(panel.should_create_terminal_for_new_entry(cx));
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "Dev Server");
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.activate_new_thread(false, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            assert_eq!(panel.active_terminal_id(), None);
            assert!(panel.has_terminal(terminal_id));
            assert!(!panel.should_create_terminal_for_new_entry(cx));
        });
    }

    #[gpui::test]
    async fn native_actions_hide_luma_profile_and_tool_configuration(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        panel.update_in(&mut cx, |panel, window, cx| {
            let thread = panel.create_agent_thread_with_server(
                Agent::NativeRuntime(NativeProvider::Codex),
                Some(Rc::new(StubAgentServer::default_response())),
                None,
                None,
                None,
                None,
                None,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
            panel.set_base_view(thread.into(), true, window, cx);
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.focus_panel::<AgentPanel>(window, cx);
        });
        cx.run_until_parked();
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.toggle_options_menu(&ToggleOptionsMenu, window, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("MENU_ITEM-Settings").is_some());
        for label in [
            "MENU_ITEM-Skills",
            "MENU_ITEM-Profiles",
            "MENU_ITEM-Tool Permissions",
            "MENU_ITEM-Add Server…",
        ] {
            assert!(cx.debug_bounds(label).is_none(), "{label}");
        }
    }

    #[gpui::test]
    async fn test_skills_menu_entry_shows_manage_skills_shortcut(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            let default_key_bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                "keymaps/default-macos.json",
                cx,
            )
            .unwrap();
            cx.bind_keys(default_key_bindings);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.focus_panel::<AgentPanel>(window, cx);
        });
        cx.run_until_parked();

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.toggle_options_menu(&ToggleOptionsMenu, window, cx);
        });
        cx.run_until_parked();

        assert!(
            cx.debug_bounds("MENU_ITEM-Skills").is_some(),
            "Skills menu item should be visible"
        );
        assert!(
            cx.debug_bounds("KEY_BINDING-l").is_some(),
            "Skills menu item should show the ManageSkills shortcut"
        );
    }

    #[gpui::test]
    async fn test_terminal_title_omits_placeholder_title(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "");
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            assert_eq!(terminal.title(cx).as_ref(), "");
        });

        let terminal_view = panel.read_with(&cx, |panel, _cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel")
                .view
                .clone()
        });
        let terminal_entity =
            terminal_view.read_with(&cx, |terminal_view, _cx| terminal_view.terminal().clone());
        terminal_entity.update(&mut cx, |_terminal, cx| {
            cx.emit(TerminalEvent::TitleChanged);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "");
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            assert_eq!(terminal.title(cx).as_ref(), "");
        });

        terminal_entity.update(&mut cx, |terminal, cx| {
            terminal.breadcrumb_text = "Shell Breadcrumb".to_string();
            cx.emit(TerminalEvent::BreadcrumbsChanged);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "Shell Breadcrumb");
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            assert_eq!(terminal.title(cx).as_ref(), "Shell Breadcrumb");
        });
    }

    #[gpui::test]
    async fn test_title_edit_affordance_matches_threads_and_terminals(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(matches!(
                panel.visible_surface(),
                VisibleSurface::AgentThread(_)
            ));
            assert!(panel.should_show_title_edit(window, cx));
        });

        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(matches!(
                panel.visible_surface(),
                VisibleSurface::Terminal(_)
            ));
            assert!(panel.should_show_title_edit(window, cx));

            panel.edit_terminal_title(terminal_id, window, cx);
            assert!(!panel.should_show_title_edit(window, cx));
        });
    }

    #[gpui::test]
    async fn test_rename_selected_thread_action_opens_and_focuses_terminal_title_editor(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        cx.dispatch_action(RenameSelectedThread);
        cx.run_until_parked();

        panel.update_in(&mut cx, |panel, window, cx| {
            assert_eq!(panel.active_terminal_id(), Some(terminal_id));
            assert!(panel.is_title_editor_focused(window, cx));
        });
    }

    #[gpui::test]
    async fn test_rename_selected_thread_action_does_not_edit_terminal_from_agent_thread(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", true, window, cx)
            })
            .expect("test terminal should be inserted");
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        cx.dispatch_action(RenameSelectedThread);
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert!(matches!(
                panel.visible_surface(),
                VisibleSurface::AgentThread(_)
            ));
            assert!(
                panel
                    .terminals
                    .get(&terminal_id)
                    .is_some_and(|terminal| terminal.title_editor.is_none())
            );
        });
    }

    #[gpui::test]
    async fn test_rename_selected_thread_action_reuses_terminal_title_editor(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        cx.dispatch_action(RenameSelectedThread);
        cx.run_until_parked();
        let first_editor_id = panel.read_with(&cx, |panel, _cx| {
            panel
                .terminals
                .get(&terminal_id)
                .and_then(|terminal| terminal.title_editor.as_ref())
                .expect("terminal title editor should be active")
                .entity_id()
        });

        cx.dispatch_action(RenameSelectedThread);
        cx.run_until_parked();
        panel.read_with(&cx, |panel, _cx| {
            let editor = panel
                .terminals
                .get(&terminal_id)
                .and_then(|terminal| terminal.title_editor.as_ref())
                .expect("terminal title editor should remain active");
            assert_eq!(editor.entity_id(), first_editor_id);
        });
    }

    #[gpui::test]
    async fn test_rename_selected_thread_action_edits_only_active_terminal(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let first_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Build", true, window, cx)
            })
            .expect("first test terminal should be inserted");
        let second_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Server", true, window, cx)
            })
            .expect("second test terminal should be inserted");
        cx.run_until_parked();

        cx.dispatch_action(RenameSelectedThread);
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.active_terminal_id(), Some(second_terminal_id));
            assert!(
                panel
                    .terminals
                    .get(&first_terminal_id)
                    .is_some_and(|terminal| terminal.title_editor.is_none())
            );
            assert!(
                panel
                    .terminals
                    .get(&second_terminal_id)
                    .is_some_and(|terminal| terminal.title_editor.is_some())
            );
        });
    }

    #[gpui::test]
    async fn test_restored_terminal_uses_metadata_title_until_shell_title_arrives(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        let terminal_id = TerminalId::new();
        let now = Utc::now();
        let metadata = TerminalThreadMetadata {
            terminal_id,
            title: "Persisted Shell Title".into(),
            custom_title: None,
            created_at: now,
            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
                "/project",
            )])),
            remote_connection: None,
            working_directory: None,
        };

        panel.update_in(&mut cx, |panel, window, cx| {
            panel
                .restore_test_terminal(metadata, true, AgentThreadSource::Sidebar, None, window, cx)
                .expect("test terminal should be restored");
        });
        cx.run_until_parked();

        let terminal_view = panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "Persisted Shell Title");
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should be restored")
                .view
                .clone()
        });

        let terminal_entity =
            terminal_view.read_with(&cx, |terminal_view, _cx| terminal_view.terminal().clone());
        terminal_entity.update(&mut cx, |terminal, cx| {
            terminal.breadcrumb_text = "Fresh Shell Title".to_string();
            cx.emit(TerminalEvent::BreadcrumbsChanged);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "Fresh Shell Title");
        });
    }

    #[gpui::test]
    async fn test_restored_terminal_selects_without_focusing(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let terminal_id = TerminalId::new();
        let now = Utc::now();
        let metadata = TerminalThreadMetadata {
            terminal_id,
            title: "Persisted Shell Title".into(),
            custom_title: None,
            created_at: now,
            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
                "/project",
            )])),
            remote_connection: None,
            working_directory: None,
        };

        panel.update_in(&mut cx, |panel, window, cx| {
            panel
                .restore_test_terminal(
                    metadata,
                    false,
                    AgentThreadSource::Sidebar,
                    None,
                    window,
                    cx,
                )
                .expect("test terminal should be restored");
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.active_terminal_id(), Some(terminal_id));
        });
    }

    #[gpui::test]
    async fn test_terminal_working_directory_uses_active_workspace_while_workspace_is_updating(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", false, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            assert_eq!(panel.last_created_entry_kind, AgentPanelEntryKind::Terminal);
            assert!(panel.should_create_terminal_for_new_entry(cx));
        });

        workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = workspace
                .panel::<AgentPanel>(cx)
                .expect("agent panel should be registered in workspace");
            panel.read_with(cx, |panel, cx| {
                panel.terminal_working_directory(Some(workspace), cx);
            });
            workspace.focus_panel::<AgentPanel>(window, cx);
        });

        panel.read_with(&cx, |panel, cx| {
            assert_eq!(panel.last_created_entry_kind, AgentPanelEntryKind::Terminal);
            assert!(panel.should_create_terminal_for_new_entry(cx));
        });
    }

    #[gpui::test]
    async fn test_terminal_title_editor_is_created_only_while_editing(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Dev Server", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            assert!(terminal.title_editor.is_none());
        });

        panel.update(&mut cx, |panel, cx| {
            panel.refresh_terminal_metadata(terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            assert!(terminal.title_editor.is_none());
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.edit_terminal_title(terminal_id, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            let title_editor = terminal
                .title_editor
                .as_ref()
                .expect("terminal title editor should be active while editing");
            assert_eq!(title_editor.read(cx).text(cx), "Dev Server");
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.stop_editing_terminal_title(terminal_id, false, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            assert!(terminal.title_editor.is_none());
        });
    }

    #[gpui::test]
    async fn test_terminal_title_editor_does_not_set_custom_title_when_unchanged(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Initial Custom Title", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        let terminal_view = panel.read_with(&cx, |panel, _cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel")
                .view
                .clone()
        });
        terminal_view.update(&mut cx, |terminal_view, cx| {
            terminal_view.set_custom_title(None, cx);
        });
        let terminal_entity =
            terminal_view.read_with(&cx, |terminal_view, _cx| terminal_view.terminal().clone());
        terminal_entity.update(&mut cx, |terminal, cx| {
            terminal.breadcrumb_text = "Shell Breadcrumb".to_string();
            cx.emit(TerminalEvent::BreadcrumbsChanged);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "Shell Breadcrumb");
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.edit_terminal_title(terminal_id, window, cx);
        });
        cx.run_until_parked();

        let title_editor = panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            let title_editor = terminal
                .title_editor
                .as_ref()
                .expect("terminal title editor should be active while editing")
                .clone();
            assert_eq!(title_editor.read(cx).text(cx), "Shell Breadcrumb");
            title_editor
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.handle_terminal_title_editor_event(
                terminal_id,
                &title_editor,
                &editor::EditorEvent::BufferEdited,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        terminal_view.read_with(&cx, |terminal_view, _cx| {
            assert!(terminal_view.custom_title().is_none());
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.stop_editing_terminal_title(terminal_id, false, window, cx);
        });
        terminal_entity.update(&mut cx, |terminal, cx| {
            terminal.breadcrumb_text = "Updated Shell Breadcrumb".to_string();
            cx.emit(TerminalEvent::BreadcrumbsChanged);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "Updated Shell Breadcrumb");
        });
    }

    #[gpui::test]
    async fn test_terminal_custom_title_recomposes_with_live_spinner(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Fix bug", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        let terminal_entity = panel.read_with(&cx, |panel, _cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel")
                .view
                .clone()
        });
        let terminal_entity =
            terminal_entity.read_with(&cx, |terminal_view, _cx| terminal_view.terminal().clone());

        terminal_entity.update(&mut cx, |terminal, cx| {
            terminal.breadcrumb_text = "⠋ Thinking".to_string();
            cx.emit(TerminalEvent::BreadcrumbsChanged);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "⠋ Fix bug");
            let metadata = panel
                .terminal_metadata(terminal_id, cx)
                .expect("terminal metadata should be available");
            assert_eq!(metadata.title.as_ref(), "⠋ Thinking");
            assert_eq!(
                metadata.custom_title.as_ref().map(|title| title.as_ref()),
                Some("Fix bug")
            );
            assert_eq!(metadata.display_title().as_ref(), "⠋ Fix bug");
        });

        terminal_entity.update(&mut cx, |terminal, cx| {
            terminal.breadcrumb_text = "⠙ Thinking".to_string();
            cx.emit(TerminalEvent::BreadcrumbsChanged);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "⠙ Fix bug");
            let metadata = panel
                .terminal_metadata(terminal_id, cx)
                .expect("terminal metadata should be available");
            assert_eq!(metadata.title.as_ref(), "⠙ Thinking");
            assert_eq!(metadata.display_title().as_ref(), "⠙ Fix bug");
        });

        terminal_entity.update(&mut cx, |terminal, cx| {
            terminal.breadcrumb_text = "Thinking".to_string();
            cx.emit(TerminalEvent::BreadcrumbsChanged);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "Fix bug");
            let metadata = panel
                .terminal_metadata(terminal_id, cx)
                .expect("terminal metadata should be available");
            assert_eq!(metadata.title.as_ref(), "Thinking");
            assert_eq!(metadata.display_title().as_ref(), "Fix bug");
        });
    }

    #[gpui::test]
    async fn test_terminal_title_editor_excludes_spinner_prefix(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Initial Custom Title", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        let terminal_view = panel.read_with(&cx, |panel, _cx| {
            panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel")
                .view
                .clone()
        });
        terminal_view.update(&mut cx, |terminal_view, cx| {
            terminal_view.set_custom_title(None, cx);
        });
        let terminal_entity =
            terminal_view.read_with(&cx, |terminal_view, _cx| terminal_view.terminal().clone());
        terminal_entity.update(&mut cx, |terminal, cx| {
            terminal.breadcrumb_text = "⠋ Thinking".to_string();
            cx.emit(TerminalEvent::BreadcrumbsChanged);
        });
        cx.run_until_parked();

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.edit_terminal_title(terminal_id, window, cx);
        });
        cx.run_until_parked();

        let title_editor = panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            let title_editor = terminal
                .title_editor
                .as_ref()
                .expect("terminal title editor should be active while editing")
                .clone();
            assert_eq!(title_editor.read(cx).text(cx), "Thinking");
            title_editor
        });

        title_editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("Fix bug", window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.handle_terminal_title_editor_event(
                terminal_id,
                &title_editor,
                &editor::EditorEvent::BufferEdited,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        terminal_view.read_with(&cx, |terminal_view, _cx| {
            assert_eq!(terminal_view.custom_title(), Some("Fix bug"));
        });
        panel.read_with(&cx, |panel, cx| {
            let terminals = panel.terminals(cx);
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].title.as_ref(), "⠋ Fix bug");
            let metadata = panel
                .terminal_metadata(terminal_id, cx)
                .expect("terminal metadata should be available");
            assert_eq!(metadata.title.as_ref(), "⠋ Thinking");
            assert_eq!(
                metadata.custom_title.as_ref().map(|title| title.as_ref()),
                Some("Fix bug")
            );
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.stop_editing_terminal_title(terminal_id, false, window, cx);
            panel.edit_terminal_title(terminal_id, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals
                .get(&terminal_id)
                .expect("terminal should remain in the panel");
            let title_editor = terminal
                .title_editor
                .as_ref()
                .expect("terminal title editor should be active while editing");
            assert_eq!(title_editor.read(cx).text(cx), "Fix bug");
        });
    }

    #[gpui::test]
    async fn test_terminal_bell_marks_and_activation_clears_notification(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let first_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Build", true, window, cx)
            })
            .expect("first test terminal should be inserted");
        let second_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Server", true, window, cx)
            })
            .expect("second test terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.active_terminal_id(), Some(second_terminal_id));
        });

        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(first_terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let first_terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == first_terminal_id)
                .expect("first terminal should remain in the panel");
            assert!(first_terminal.has_notification);
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.activate_terminal(first_terminal_id, true, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let first_terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == first_terminal_id)
                .expect("first terminal should remain in the panel");
            assert!(!first_terminal.has_notification);
        });
    }

    #[gpui::test]
    async fn test_visible_terminal_bell_is_suppressed(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Claude", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        cx.update(|window, cx| {
            assert!(window.is_window_active());
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == terminal_id)
                .expect("terminal should remain in the panel");
            assert!(!terminal.has_notification);
        });
        assert!(cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_visible_terminal_bell_is_suppressed_without_focus(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Claude", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        let workspace = cx.update(|window, cx| {
            window
                .root::<MultiWorkspace>()
                .flatten()
                .expect("test window should have a MultiWorkspace root")
                .read(cx)
                .workspace()
                .clone()
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.focus_handle(cx).focus(window, cx);
        });
        cx.update(|window, cx| {
            assert!(window.is_window_active());
            assert!(workspace.read(cx).focus_handle(cx).is_focused(window));
            assert!(!panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });

        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == terminal_id)
                .expect("terminal should remain in the panel");
            assert!(!terminal.has_notification);
        });
        assert!(cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_terminal_bell_marks_without_popup_when_sidebar_open(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let first_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Build", true, window, cx)
            })
            .expect("first test terminal should be inserted");
        let second_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Server", true, window, cx)
            })
            .expect("second test terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.active_terminal_id(), Some(second_terminal_id));
        });
        cx.update(|window, cx| {
            let multi_workspace = window
                .root::<MultiWorkspace>()
                .flatten()
                .expect("test window should have a MultiWorkspace root");
            multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.open_sidebar(cx);
            });
        });
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(first_terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let first_terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == first_terminal_id)
                .expect("first terminal should remain in the panel");
            assert!(first_terminal.has_notification);
        });
        assert!(cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_terminal_bell_notifies_when_sidebar_history_open(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel_with_sidebar(cx, false).await;
        let first_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Build", true, window, cx)
            })
            .expect("first test terminal should be inserted");
        let second_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Server", true, window, cx)
            })
            .expect("second test terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.active_terminal_id(), Some(second_terminal_id));
        });
        cx.update(|window, cx| {
            let multi_workspace = window
                .root::<MultiWorkspace>()
                .flatten()
                .expect("test window should have a MultiWorkspace root");
            multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.open_sidebar(cx);
            });
        });
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(first_terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let first_terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == first_terminal_id)
                .expect("first terminal should remain in the panel");
            assert!(first_terminal.has_notification);
        });
        cx.delivered_system_notifications()
            .into_iter()
            .next()
            .expect("terminal bell should notify when the sidebar thread list is hidden");
    }

    #[gpui::test]
    async fn test_terminal_notification_dismissed_when_sidebar_opens(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let first_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Build", true, window, cx)
            })
            .expect("first test terminal should be inserted");
        let second_terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Server", true, window, cx)
            })
            .expect("second test terminal should be inserted");
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.active_terminal_id(), Some(second_terminal_id));
        });
        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(first_terminal_id, cx);
        });
        cx.run_until_parked();

        cx.delivered_system_notifications()
            .into_iter()
            .next()
            .expect("inactive terminal bell should show a notification");

        cx.update(|window, cx| {
            let multi_workspace = window
                .root::<MultiWorkspace>()
                .flatten()
                .expect("test window should have a MultiWorkspace root");
            multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.open_sidebar(cx);
            });
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let first_terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == first_terminal_id)
                .expect("first terminal should remain in the panel");
            assert!(first_terminal.has_notification);
        });
        assert!(cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_focused_terminal_bell_notifies_when_window_inactive(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Claude", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        cx.update(|window, cx| {
            assert!(window.is_window_active());
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
        });
        cx.deactivate_window();
        cx.update(|window, _cx| {
            assert!(!window.is_window_active());
        });

        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == terminal_id)
                .expect("terminal should remain in the panel");
            assert!(terminal.has_notification);
        });
        cx.delivered_system_notifications()
            .into_iter()
            .next()
            .expect("background terminal bell should show a notification");
    }

    #[gpui::test]
    async fn test_active_terminal_notification_clears_when_window_reactivates(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Claude", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        cx.deactivate_window();
        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == terminal_id)
                .expect("terminal should remain in the panel");
            assert!(terminal.has_notification);
        });
        cx.delivered_system_notifications()
            .into_iter()
            .next()
            .expect("background terminal bell should show a notification");

        cx.update(|window, _cx| {
            window.activate_window();
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == terminal_id)
                .expect("terminal should remain in the panel");
            assert!(!terminal.has_notification);
        });
        assert!(cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_terminal_notification_dismissed_when_active_terminal_becomes_visible(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Always,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Claude", true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(terminal_id, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == terminal_id)
                .expect("terminal should remain in the panel");
            assert!(terminal.has_notification);
        });
        cx.delivered_system_notifications()
            .into_iter()
            .next()
            .expect("hidden terminal bell should show a notification");

        let workspace = cx.update(|window, cx| {
            window
                .root::<MultiWorkspace>()
                .flatten()
                .expect("test window should have a MultiWorkspace root")
                .read(cx)
                .workspace()
                .clone()
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            workspace.focus_panel::<AgentPanel>(window, cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == terminal_id)
                .expect("terminal should remain in the panel");
            assert!(!terminal.has_notification);
        });
        assert!(cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_terminal_notification_closed_when_panel_dropped(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Always,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });
        let terminal_id = panel
            .update_in(&mut cx, |panel, window, cx| {
                panel.insert_test_terminal("Claude", true, window, cx)
            })
            .expect("test terminal should be inserted");
        let weak_panel = panel.downgrade();
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| {
            panel.emit_test_terminal_bell(terminal_id, cx);
        });
        cx.run_until_parked();

        cx.delivered_system_notifications()
            .into_iter()
            .next()
            .expect("hidden terminal bell should show a notification");

        drop(panel);
        cx.update(|_window, _cx| {});
        cx.run_until_parked();

        assert!(
            !weak_panel.is_upgradable(),
            "agent panel should be released after dropping the last handle"
        );
        assert!(cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_terminal_notification_view_activates_terminal_workspace(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            cx.update_flags(true, vec!["agent-panel-terminal".to_string()]);
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Always,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project_a", json!({ "file.txt": "" }))
            .await;
        fs.insert_tree("/project_b", json!({ "file.txt": "" }))
            .await;
        let project_a = Project::test(fs.clone(), [Path::new("/project_a")], cx).await;
        let project_b = Project::test(fs, [Path::new("/project_b")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
        let workspace_a = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let workspace_b = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project_b.clone(), window, cx)
            })
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        let first_terminal_id = panel_a
            .update_in(cx, |panel, window, cx| {
                panel.insert_test_terminal("Build", true, window, cx)
            })
            .expect("first test terminal should be inserted");
        let second_terminal_id = panel_a
            .update_in(cx, |panel, window, cx| {
                panel.insert_test_terminal("Server", true, window, cx)
            })
            .expect("second test terminal should be inserted");
        cx.run_until_parked();

        multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                assert_eq!(multi_workspace.workspace(), &workspace_b);
            })
            .unwrap();
        panel_a.read_with(cx, |panel, _cx| {
            assert_eq!(panel.active_terminal_id(), Some(second_terminal_id));
        });

        panel_a.update(cx, |panel, cx| {
            panel.emit_test_terminal_bell(first_terminal_id, cx);
        });
        cx.run_until_parked();

        let notification = cx
            .delivered_system_notifications()
            .into_iter()
            .next()
            .expect("terminal bell should show a notification");
        cx.simulate_system_notification_response(gpui::SystemNotificationResponse {
            tag: notification.tag,
            action_id: None,
        });
        assert!(cx.delivered_system_notifications().is_empty());
        cx.run_until_parked();

        multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                assert_eq!(multi_workspace.workspace(), &workspace_a);
            })
            .unwrap();
        panel_a.read_with(cx, |panel, cx| {
            assert_eq!(panel.active_terminal_id(), Some(first_terminal_id));
            let first_terminal = panel
                .terminals(cx)
                .into_iter()
                .find(|terminal| terminal.id == first_terminal_id)
                .expect("first terminal should remain in the panel");
            assert!(!first_terminal.has_notification);
        });
    }

    #[gpui::test]
    async fn close_external_thread_releases_only_the_selected_session(cx: &mut TestAppContext) {
        for background in [false, true] {
            let (panel, mut cx) = setup_panel(cx).await;
            let connection = StubAgentConnection::new()
                .with_supports_load_session(true)
                .with_supports_close_session(true)
                .with_close_sessions_on_release(false);
            connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new("Response".into()),
            )]);
            open_thread_with_connection(&panel, connection.clone(), &mut cx);
            send_message(&panel, &mut cx);
            let id = active_thread_id(&panel, &cx);
            let session = active_session_id(&panel, &cx);
            if background {
                open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
            }
            let current = active_thread_id(&panel, &cx);
            panel.update_in(&mut cx, |panel, window, cx| {
                panel.close_external_thread(id, window, cx);
            });
            cx.run_until_parked();
            assert_eq!(connection.take_close_session_calls(), vec![session]);
            panel.read_with(&cx, |panel, cx| {
                assert!(panel.conversation_view_for_id(&id, cx).is_none());
                assert!(ThreadMetadataStore::global(cx).read(cx).entry(id).is_some());
                if background {
                    assert_eq!(panel.active_thread_id(cx), Some(current));
                }
            });
        }
    }

    #[gpui::test]
    async fn close_external_thread_drops_last_cached_transport_without_reconnecting(
        cx: &mut TestAppContext,
    ) {
        for supports_close in [false, true] {
            let (panel, mut cx) = setup_panel(cx).await;
            let connection = StubAgentConnection::new()
                .with_supports_load_session(true)
                .with_supports_close_session(supports_close);
            connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new("Response".into()),
            )]);
            open_thread_with_connection(&panel, connection.clone(), &mut cx);
            send_message(&panel, &mut cx);
            let id = active_thread_id(&panel, &cx);
            let key = panel.read_with(&cx, |panel, cx| panel.selected_agent(cx));
            panel.update_in(&mut cx, |panel, window, cx| {
                assert!(panel.connection_store.read(cx).entry(&key).is_some());
                panel.close_external_thread(id, window, cx);
            });
            cx.run_until_parked();
            panel.read_with(&cx, |panel, cx| {
                assert!(panel.connection_store.read(cx).entry(&key).is_none());
                assert!(panel.conversation_view_for_id(&id, cx).is_none());
                assert!(ThreadMetadataStore::global(cx).read(cx).entry(id).is_some());
            });
            assert_eq!(
                connection.take_close_session_calls().len(),
                usize::from(supports_close)
            );
        }
    }

    #[gpui::test]
    async fn close_external_thread_preserves_drafts_and_failed_closes(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new()
            .with_supports_load_session(true)
            .with_supports_close_session(true)
            .with_close_sessions_on_release(false);
        connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("Response".into()),
        )]);
        open_thread_with_connection(&panel, connection.clone(), &mut cx);
        send_message(&panel, &mut cx);
        let id = active_thread_id(&panel, &cx);
        crate::test_support::type_draft_prompt(&panel, "unsent", &mut cx);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.close_external_thread(id, window, cx)
        });
        assert!(connection.take_close_session_calls().is_empty());
        crate::test_support::type_draft_prompt(&panel, "", &mut cx);
        let response = connection.defer_next_close_response();
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.close_external_thread(id, window, cx);
            panel.close_external_thread(id, window, cx);
        });
        assert_eq!(connection.take_close_session_calls().len(), 1);
        response
            .send(Err(anyhow!("synthetic close failure")))
            .expect("close receiver");
        cx.run_until_parked();
        assert_eq!(active_thread_id(&panel, &cx), id);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.close_external_thread(id, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(connection.take_close_session_calls().len(), 1);
        assert_ne!(
            panel.read_with(&cx, |panel, cx| panel.active_thread_id(cx)),
            Some(id)
        );
    }

    #[gpui::test]
    async fn test_running_thread_retained_when_navigating_away(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let connection_a = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_a.clone(), &mut cx);
        send_message(&panel, &mut cx);

        let session_id_a = active_session_id(&panel, &cx);
        let thread_id_a = active_thread_id(&panel, &cx);

        // Send a chunk to keep thread A generating (don't end the turn).
        cx.update(|_, cx| {
            connection_a.send_update(
                session_id_a.clone(),
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new("chunk".into())),
                cx,
            );
        });
        cx.run_until_parked();

        // Verify thread A is generating.
        panel.read_with(&cx, |panel, cx| {
            let thread = panel.active_agent_thread(cx).unwrap();
            assert_eq!(thread.read(cx).status(), ThreadStatus::Generating);
            assert!(panel.retained_threads.is_empty());
        });

        // Open a new thread B — thread A should be retained in background.
        let connection_b = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_b, &mut cx);

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.retained_threads.len(),
                1,
                "Running thread A should be retained in retained_threads"
            );
            assert!(
                panel.retained_threads.contains_key(&thread_id_a),
                "Retained thread should be keyed by thread A's thread ID"
            );
        });
    }

    #[gpui::test]
    async fn test_idle_non_loadable_thread_retained_when_navigating_away(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let connection_a = StubAgentConnection::new();
        connection_a.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("Response".into()),
        )]);
        open_thread_with_connection(&panel, connection_a, &mut cx);
        send_message(&panel, &mut cx);

        let weak_view_a = panel.read_with(&cx, |panel, _cx| {
            panel.active_conversation_view().unwrap().downgrade()
        });
        let thread_id_a = active_thread_id(&panel, &cx);

        // Thread A should be idle (auto-completed via set_next_prompt_updates).
        panel.read_with(&cx, |panel, cx| {
            let thread = panel.active_agent_thread(cx).unwrap();
            assert_eq!(thread.read(cx).status(), ThreadStatus::Idle);
        });

        // Open a new thread B — thread A should be retained because it is not loadable.
        let connection_b = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_b, &mut cx);

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.retained_threads.len(),
                1,
                "Idle non-loadable thread A should be retained in retained_threads"
            );
            assert!(
                panel.retained_threads.contains_key(&thread_id_a),
                "Retained thread should be keyed by thread A's thread ID"
            );
        });

        assert!(
            weak_view_a.upgrade().is_some(),
            "Idle non-loadable ConnectionView should still be retained"
        );
    }

    #[gpui::test]
    async fn test_background_thread_promoted_via_load(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let connection_a = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_a.clone(), &mut cx);
        send_message(&panel, &mut cx);

        let session_id_a = active_session_id(&panel, &cx);
        let thread_id_a = active_thread_id(&panel, &cx);

        // Keep thread A generating.
        cx.update(|_, cx| {
            connection_a.send_update(
                session_id_a.clone(),
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new("chunk".into())),
                cx,
            );
        });
        cx.run_until_parked();

        // Open thread B — thread A goes to background.
        let connection_b = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_b, &mut cx);
        send_message(&panel, &mut cx);

        let thread_id_b = active_thread_id(&panel, &cx);

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.retained_threads.len(), 1);
            assert!(panel.retained_threads.contains_key(&thread_id_a));
        });

        // Load thread A back via load_agent_thread — should promote from background.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.load_agent_thread(
                panel.selected_agent(cx),
                thread_id_a,
                None,
                None,
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });

        // Thread A should now be the active view, promoted from background.
        let active_session = active_session_id(&panel, &cx);
        assert_eq!(
            active_session, session_id_a,
            "Thread A should be the active thread after promotion"
        );

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                !panel.retained_threads.contains_key(&thread_id_a),
                "Promoted thread A should no longer be in retained_threads"
            );
            assert!(
                panel.retained_threads.contains_key(&thread_id_b),
                "Thread B (idle, non-loadable) should remain retained in retained_threads"
            );
        });
    }

    #[gpui::test]
    async fn test_reopening_visible_thread_keeps_thread_usable(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| {
            panel.connection_store.update(cx, |store, cx| {
                store.restart_connection(
                    Agent::Stub,
                    Rc::new(StubAgentServer::new(SessionTrackingConnection::new())),
                    cx,
                );
            });
        });
        cx.run_until_parked();

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.external_thread(
                Some(Agent::Stub),
                None,
                None,
                None,
                None,
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        send_message(&panel, &mut cx);

        let thread_id = active_thread_id(&panel, &cx);

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::Stub,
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

        send_message(&panel, &mut cx);

        panel.read_with(&cx, |panel, cx| {
            let active_view = panel
                .active_conversation_view()
                .expect("visible conversation should remain open after reopening");
            let connected = active_view
                .read(cx)
                .as_connected()
                .expect("visible conversation should still be connected in the UI");
            assert!(
                !connected.has_thread_error(cx),
                "reopening an already-visible session should keep the thread usable"
            );
        });
    }

    #[gpui::test]
    async fn test_load_agent_thread_prefers_sidebar_title_over_caller_title(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| {
            panel.connection_store.update(cx, |store, cx| {
                store.restart_connection(
                    Agent::Stub,
                    Rc::new(StubAgentServer::new(
                        StubAgentConnection::new().with_supports_load_session(true),
                    )),
                    cx,
                );
            });
        });
        cx.run_until_parked();

        let thread_id = ThreadId::new();
        cx.update(|_window, cx| {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.save(
                    crate::thread_metadata_store::ThreadMetadata {
                        thread_id,
                        session_id: Some(acp_v2::SessionId::new("saved-session")),
                        agent_id: Agent::Stub.id(),
                        title: Some("Sidebar title".into()),
                        title_override: None,
                        updated_at: Utc::now(),
                        created_at: Some(Utc::now()),
                        interacted_at: None,
                        worktree_paths: WorktreePaths::from_folder_paths(&PathList::default()),
                        remote_connection: None,
                        archived: false,
                    },
                    cx,
                );
            });
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::Stub,
                thread_id,
                None,
                Some(crate::DEFAULT_THREAD_TITLE.into()),
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, cx| {
            let thread = panel
                .active_agent_thread(cx)
                .expect("saved thread should load");
            assert_eq!(thread.read(cx).title(), Some("Sidebar title".into()));
        });
        cx.update(|_window, cx| {
            let metadata = ThreadMetadataStore::global(cx)
                .read(cx)
                .entry(thread_id)
                .cloned()
                .expect("sidebar entry should still exist");
            assert_eq!(metadata.title, Some("Sidebar title".into()));
        });
    }

    #[gpui::test]
    async fn test_initial_content_for_thread_summary_uses_own_session_id(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let source_session_id = acp_v2::SessionId::new("source-thread-session");
        let source_title: SharedString = "Source Thread Title".into();
        let response: agent::AgentMessage = serde_json::from_value(json!({
            "content": [
                { "Thinking": { "text": "hidden reasoning", "signature": null } },
                { "Text": "Only the visible response" },
                { "RedactedThinking": "hidden payload" }
            ],
            "tool_results": {},
            "reasoning_details": null
        }))
        .expect("fixture message");
        let db_thread = agent::DbThread {
            title: source_title.clone(),
            messages: vec![Arc::new(agent::Message::Agent(response))],
            updated_at: Utc::now(),
            detailed_summary: None,
            initial_project_snapshot: None,
            cumulative_token_usage: Default::default(),
            request_token_usage: HashMap::default(),
            model: None,
            profile: None,
            subagent_context: None,
            speed: None,
            thinking_enabled: false,
            thinking_effort: None,
            thread_only: false,
            profile_downgraded_for_restricted_workspace: false,
            draft_prompt: None,
            ui_scroll_position: None,
            sandboxed_terminal_temp_dir: None,
            sandbox_grants: Default::default(),
            work_plan: None,
        };

        let transcript = Agent::legacy_history_text(&db_thread);
        assert!(transcript.contains("Only the visible response"));
        assert!(!transcript.contains("hidden"));
        let thread_store = cx.update(|cx| ThreadStore::global(cx));
        thread_store
            .update(cx, |store, cx| {
                store.save_thread(
                    source_session_id.clone(),
                    db_thread,
                    PathList::default(),
                    cx,
                )
            })
            .await
            .expect("saving source thread should succeed");
        cx.run_until_parked();

        thread_store.read_with(cx, |store, _cx| {
            let entry = store
                .thread_from_session_id(&source_session_id)
                .expect("saved thread should be listed in the store");
            assert!(
                entry.parent_session_id.is_none(),
                "saved thread is a root thread with no parent session"
            );
        });

        let content = cx
            .update(|cx| {
                AgentPanel::initial_content_for_thread_summary(source_session_id.clone(), cx)
            })
            .expect("initial content should be produced for a root thread");

        match content {
            AgentInitialContent::ThreadSummary { session_id, title } => {
                assert_eq!(
                    session_id, source_session_id,
                    "thread-summary mention should use the source thread's own session id"
                );
                assert_eq!(title, Some(source_title.clone()));
            }
            _ => panic!("expected AgentInitialContent::ThreadSummary"),
        }

        cx.update(|cx| {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.save(
                    crate::thread_metadata_store::ThreadMetadata {
                        thread_id: ThreadId::new(),
                        session_id: Some(source_session_id.clone()),
                        agent_id: Agent::NativeAgent.id(),
                        title: Some("Sidebar title".into()),
                        title_override: None,
                        updated_at: Utc::now(),
                        created_at: Some(Utc::now()),
                        interacted_at: None,
                        worktree_paths: WorktreePaths::from_folder_paths(&PathList::default()),
                        remote_connection: None,
                        archived: false,
                    },
                    cx,
                );
            });
        });
        let content = cx
            .update(|cx| {
                AgentPanel::initial_content_for_thread_summary(source_session_id.clone(), cx)
            })
            .expect("initial content should be produced for a root thread");
        let AgentInitialContent::ThreadSummary { title, .. } = content else {
            panic!("expected AgentInitialContent::ThreadSummary");
        };
        assert_eq!(title, Some("Sidebar title".into()));

        // Unknown session ids should still produce no content.
        let missing = cx.update(|cx| {
            AgentPanel::initial_content_for_thread_summary(
                acp_v2::SessionId::new("does-not-exist"),
                cx,
            )
        });
        assert!(
            missing.is_none(),
            "unknown session ids should not produce initial content"
        );
    }

    #[gpui::test]
    async fn test_cleanup_retained_threads_keeps_five_most_recent_idle_loadable_threads(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new()
            .with_supports_load_session(true)
            .with_agent_id("loadable-stub".into())
            .with_telemetry_id("loadable-stub".into());
        let mut session_ids = Vec::new();
        let mut thread_ids = Vec::new();

        for _ in 0..7 {
            let (session_id, thread_id) =
                open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
            session_ids.push(session_id);
            thread_ids.push(thread_id);
        }

        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    max_idle_retained_threads: 6,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let base_time = Instant::now();

        for session_id in session_ids.iter().take(6) {
            connection.end_turn(session_id.clone(), acp::StopReason::EndTurn);
        }
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| {
            for (index, thread_id) in thread_ids.iter().take(6).enumerate() {
                let conversation_view = panel
                    .retained_threads
                    .get(thread_id)
                    .expect("retained thread should exist")
                    .clone();
                conversation_view.update(cx, |view, cx| {
                    view.set_updated_at(base_time + Duration::from_secs(index as u64), cx);
                });
            }
            AgentSettings::override_global(
                AgentSettings {
                    max_idle_retained_threads: 5,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
            panel.cleanup_retained_threads(cx);
        });

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.retained_threads.len(),
                5,
                "cleanup should keep at most five idle loadable retained threads"
            );
            assert!(
                !panel.retained_threads.contains_key(&thread_ids[0]),
                "oldest idle loadable retained thread should be removed"
            );
            for thread_id in &thread_ids[1..6] {
                assert!(
                    panel.retained_threads.contains_key(thread_id),
                    "more recent idle loadable retained threads should be retained"
                );
            }
            assert!(
                !panel.retained_threads.contains_key(&thread_ids[6]),
                "the active thread should not also be stored as a retained thread"
            );
        });
    }

    #[gpui::test]
    async fn test_cleanup_retained_threads_runs_when_retained_thread_limit_changes(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new()
            .with_supports_load_session(true)
            .with_agent_id("loadable-stub".into())
            .with_telemetry_id("loadable-stub".into());
        let mut session_ids = Vec::new();

        for _ in 0..2 {
            let (session_id, _) =
                open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
            session_ids.push(session_id);
        }

        for session_id in session_ids.iter() {
            connection.end_turn(session_id.clone(), acp::StopReason::EndTurn);
        }
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.retained_threads.len(), 1);
        });

        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "max_idle_retained_threads": 0 } }"#, cx)
                    .expect("user settings should load");
            });
        });

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                panel.retained_threads.is_empty(),
                "changing the retained thread limit should unload idle threads immediately"
            );
        });
    }

    #[gpui::test]
    async fn test_disconnected_saved_input_is_not_evicted_as_idle(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new()
            .with_receipt_submissions(true)
            .with_supports_load_session(true);
        open_thread_with_custom_connection(&panel, connection.clone(), &mut cx);
        let saved = panel.read_with(&cx, |panel, _| {
            panel
                .active_conversation_view()
                .expect("conversation")
                .clone()
        });
        let _response = connection.defer_next_receipt_response();
        send_message(&panel, &mut cx);
        let thread = saved.read_with(&cx, |view, cx| view.root_thread(cx).expect("thread"));
        thread.update(&mut cx, |thread, cx| thread.handle_connection_lost(cx));
        cx.run_until_parked();
        assert!(saved.read_with(&cx, |view, _| view.has_saved_input()));

        cx.update(|_, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    max_idle_retained_threads: 0,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });
        open_thread_with_custom_connection(&panel, connection, &mut cx);
        panel.update(&mut cx, |panel, cx| {
            panel.cleanup_retained_threads(cx);
            assert!(
                panel
                    .retained_threads
                    .contains_key(&saved.read(cx).thread_id)
            );
        });
    }

    #[gpui::test]
    async fn test_completed_retained_thread_is_unloaded_when_retained_thread_limit_is_zero(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        let connection = StubAgentConnection::new()
            .with_supports_load_session(true)
            .with_agent_id("loadable-stub".into())
            .with_telemetry_id("loadable-stub".into());
        let (session_id, thread_id) =
            open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);

        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);

        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "max_idle_retained_threads": 0 } }"#, cx)
                    .expect("user settings should load");
            });
        });

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                panel.retained_threads.contains_key(&thread_id),
                "a retained thread must stay loaded while its turn is running"
            );
        });

        connection.end_turn(session_id, acp::StopReason::EndTurn);
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                !panel.retained_threads.contains_key(&thread_id),
                "a retained thread should unload when its turn completes"
            );
        });
    }

    #[gpui::test]
    async fn test_cleanup_retained_threads_preserves_idle_non_loadable_threads(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;

        let non_loadable_connection = StubAgentConnection::new();
        let (_non_loadable_session_id, non_loadable_thread_id) =
            open_idle_thread_with_non_loadable_connection(
                &panel,
                &non_loadable_connection,
                &mut cx,
            );

        let loadable_connection = StubAgentConnection::new()
            .with_supports_load_session(true)
            .with_agent_id("loadable-stub".into())
            .with_telemetry_id("loadable-stub".into());
        let mut loadable_session_ids = Vec::new();
        let mut loadable_thread_ids = Vec::new();

        for _ in 0..7 {
            let (session_id, thread_id) = open_generating_thread_with_loadable_connection(
                &panel,
                &loadable_connection,
                &mut cx,
            );
            loadable_session_ids.push(session_id);
            loadable_thread_ids.push(thread_id);
        }

        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    max_idle_retained_threads: 6,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let base_time = Instant::now();

        for session_id in loadable_session_ids.iter().take(6) {
            loadable_connection.end_turn(session_id.clone(), acp::StopReason::EndTurn);
        }
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| {
            for (index, thread_id) in loadable_thread_ids.iter().take(6).enumerate() {
                let conversation_view = panel
                    .retained_threads
                    .get(thread_id)
                    .expect("retained thread should exist")
                    .clone();
                conversation_view.update(cx, |view, cx| {
                    view.set_updated_at(base_time + Duration::from_secs(index as u64), cx);
                });
            }
            AgentSettings::override_global(
                AgentSettings {
                    max_idle_retained_threads: 5,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
            panel.cleanup_retained_threads(cx);
        });

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.retained_threads.len(),
                6,
                "cleanup should keep the non-loadable idle thread in addition to five loadable ones"
            );
            assert!(
                panel.retained_threads.contains_key(&non_loadable_thread_id),
                "idle non-loadable retained threads should not be cleanup candidates"
            );
            assert!(
                !panel.retained_threads.contains_key(&loadable_thread_ids[0]),
                "oldest idle loadable retained thread should still be removed"
            );
            for thread_id in &loadable_thread_ids[1..6] {
                assert!(
                    panel.retained_threads.contains_key(thread_id),
                    "more recent idle loadable retained threads should be retained"
                );
            }
            assert!(
                !panel.retained_threads.contains_key(&loadable_thread_ids[6]),
                "the active loadable thread should not also be stored as a retained thread"
            );
        });
    }

    #[test]
    fn test_deserialize_agent_variants() {
        // PascalCase (legacy AgentType format, persisted in panel state)
        assert_eq!(
            serde_json::from_str::<Agent>(r#""NativeAgent""#).unwrap(),
            Agent::NativeAgent,
        );
        assert_eq!(
            serde_json::from_str::<Agent>(r#"{"Custom":{"name":"my-agent"}}"#).unwrap(),
            Agent::Custom {
                id: "my-agent".into(),
            },
        );

        // Legacy TextThread variant deserializes to NativeAgent
        assert_eq!(
            serde_json::from_str::<Agent>(r#""TextThread""#).unwrap(),
            Agent::NativeAgent,
        );

        // snake_case (canonical format)
        assert_eq!(
            serde_json::from_str::<Agent>(r#""native_agent""#).unwrap(),
            Agent::NativeAgent,
        );
        assert_eq!(
            serde_json::from_str::<Agent>(r#"{"custom":{"name":"my-agent"}}"#).unwrap(),
            Agent::Custom {
                id: "my-agent".into(),
            },
        );

        // Serialization uses snake_case
        assert_eq!(
            serde_json::to_string(&Agent::NativeAgent).unwrap(),
            r#""native_agent""#,
        );
        assert_eq!(
            serde_json::to_string(&Agent::Custom {
                id: "my-agent".into()
            })
            .unwrap(),
            r#"{"custom":{"name":"my-agent"}}"#,
        );
    }

    #[gpui::test]
    fn test_resolve_worktree_branch_target() {
        let resolved = git_ui_core::worktree_service::resolve_worktree_branch_target(
            &NewWorktreeBranchTarget::ExistingBranch {
                name: "feature".to_string(),
            },
        );
        assert_eq!(resolved, Some("feature".to_string()));

        let resolved = git_ui_core::worktree_service::resolve_worktree_branch_target(
            &NewWorktreeBranchTarget::CurrentBranch,
        );
        assert_eq!(resolved, None);

        let resolved = git_ui_core::worktree_service::resolve_worktree_branch_target(
            &NewWorktreeBranchTarget::RemoteBranch {
                remote_name: "origin".to_string(),
                branch_name: "main".to_string(),
            },
        );
        assert_eq!(resolved, Some("refs/remotes/origin/main".to_string()));
    }

    #[gpui::test]
    async fn test_work_dirs_update_when_worktrees_change(cx: &mut TestAppContext) {
        use crate::thread_metadata_store::ThreadMetadataStore;

        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        // Set up a project with one worktree.
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project_a", json!({ "file.txt": "" }))
            .await;
        let project = Project::test(fs.clone(), [Path::new("/project_a")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        // Open thread A and send a message. With empty next_prompt_updates it
        // stays generating, so opening B will move A to retained_threads.
        let connection_a = StubAgentConnection::new().with_agent_id("agent-a".into());
        open_thread_with_custom_connection(&panel, connection_a.clone(), &mut cx);
        send_message(&panel, &mut cx);
        let session_id_a = active_session_id(&panel, &cx);
        let thread_id_a = active_thread_id(&panel, &cx);

        // Open thread C — thread A (generating) moves to background.
        // Thread C completes immediately (idle), then opening B moves C to background too.
        let connection_c = StubAgentConnection::new().with_agent_id("agent-c".into());
        connection_c.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("done".into()),
        )]);
        open_thread_with_custom_connection(&panel, connection_c.clone(), &mut cx);
        send_message(&panel, &mut cx);
        let thread_id_c = active_thread_id(&panel, &cx);

        // Open thread B — thread C (idle, non-loadable) is retained in background.
        let connection_b = StubAgentConnection::new().with_agent_id("agent-b".into());
        open_thread_with_custom_connection(&panel, connection_b.clone(), &mut cx);
        send_message(&panel, &mut cx);
        let session_id_b = active_session_id(&panel, &cx);
        let _thread_id_b = active_thread_id(&panel, &cx);

        let metadata_store = cx.update(|_, cx| ThreadMetadataStore::global(cx));

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                panel.retained_threads.contains_key(&thread_id_a),
                "Thread A should be in retained_threads"
            );
            assert!(
                panel.retained_threads.contains_key(&thread_id_c),
                "Thread C should be in retained_threads"
            );
        });

        // Verify initial work_dirs for thread B contain only /project_a.
        let initial_b_paths = panel.read_with(&cx, |panel, cx| {
            let thread = panel.active_agent_thread(cx).unwrap();
            thread.read(cx).work_dirs().cloned().unwrap()
        });
        assert_eq!(
            initial_b_paths.ordered_paths().collect::<Vec<_>>(),
            vec![&PathBuf::from("/project_a")],
            "Thread B should initially have only /project_a"
        );

        // Now add a second worktree to the project.
        fs.insert_tree("/project_b", json!({ "other.txt": "" }))
            .await;
        let (new_tree, _) = project
            .update(&mut cx, |project, cx| {
                project.find_or_create_worktree("/project_b", true, cx)
            })
            .await
            .unwrap();
        cx.read(|cx| new_tree.read(cx).as_local().unwrap().scan_complete())
            .await;
        cx.run_until_parked();

        // Verify thread B's (active) work_dirs now include both worktrees.
        let updated_b_paths = panel.read_with(&cx, |panel, cx| {
            let thread = panel.active_agent_thread(cx).unwrap();
            thread.read(cx).work_dirs().cloned().unwrap()
        });
        let mut b_paths_sorted = updated_b_paths.ordered_paths().cloned().collect::<Vec<_>>();
        b_paths_sorted.sort();
        assert_eq!(
            b_paths_sorted,
            vec![PathBuf::from("/project_a"), PathBuf::from("/project_b")],
            "Thread B work_dirs should include both worktrees after adding /project_b"
        );

        // Verify thread A's (background) work_dirs are also updated.
        let updated_a_paths = panel.read_with(&cx, |panel, cx| {
            let bg_view = panel.retained_threads.get(&thread_id_a).unwrap();
            let root_thread = bg_view.read(cx).root_thread_view().unwrap();
            root_thread
                .read(cx)
                .thread
                .read(cx)
                .work_dirs()
                .cloned()
                .unwrap()
        });
        let mut a_paths_sorted = updated_a_paths.ordered_paths().cloned().collect::<Vec<_>>();
        a_paths_sorted.sort();
        assert_eq!(
            a_paths_sorted,
            vec![PathBuf::from("/project_a"), PathBuf::from("/project_b")],
            "Thread A work_dirs should include both worktrees after adding /project_b"
        );

        // Verify thread idle C was also updated.
        let updated_c_paths = panel.read_with(&cx, |panel, cx| {
            let bg_view = panel.retained_threads.get(&thread_id_c).unwrap();
            let root_thread = bg_view.read(cx).root_thread_view().unwrap();
            root_thread
                .read(cx)
                .thread
                .read(cx)
                .work_dirs()
                .cloned()
                .unwrap()
        });
        let mut c_paths_sorted = updated_c_paths.ordered_paths().cloned().collect::<Vec<_>>();
        c_paths_sorted.sort();
        assert_eq!(
            c_paths_sorted,
            vec![PathBuf::from("/project_a"), PathBuf::from("/project_b")],
            "Thread C (idle background) work_dirs should include both worktrees after adding /project_b"
        );

        // Verify the metadata store reflects the new paths for running threads only.
        cx.run_until_parked();
        for (label, session_id) in [("thread B", &session_id_b), ("thread A", &session_id_a)] {
            let metadata_paths = metadata_store.read_with(&cx, |store, _cx| {
                let metadata = store
                    .entry_by_session(session_id)
                    .unwrap_or_else(|| panic!("{label} thread metadata should exist"));
                metadata.folder_paths().clone()
            });
            let mut sorted = metadata_paths.ordered_paths().cloned().collect::<Vec<_>>();
            sorted.sort();
            assert_eq!(
                sorted,
                vec![PathBuf::from("/project_a"), PathBuf::from("/project_b")],
                "{label} thread metadata folder_paths should include both worktrees"
            );
        }

        // Now remove a worktree and verify work_dirs shrink.
        let worktree_b_id = new_tree.read_with(&cx, |tree, _| tree.id());
        project.update(&mut cx, |project, cx| {
            project.remove_worktree(worktree_b_id, cx);
        });
        cx.run_until_parked();

        let after_remove_b = panel.read_with(&cx, |panel, cx| {
            let thread = panel.active_agent_thread(cx).unwrap();
            thread.read(cx).work_dirs().cloned().unwrap()
        });
        assert_eq!(
            after_remove_b.ordered_paths().collect::<Vec<_>>(),
            vec![&PathBuf::from("/project_a")],
            "Thread B work_dirs should revert to only /project_a after removing /project_b"
        );

        let after_remove_a = panel.read_with(&cx, |panel, cx| {
            let bg_view = panel.retained_threads.get(&thread_id_a).unwrap();
            let root_thread = bg_view.read(cx).root_thread_view().unwrap();
            root_thread
                .read(cx)
                .thread
                .read(cx)
                .work_dirs()
                .cloned()
                .unwrap()
        });
        assert_eq!(
            after_remove_a.ordered_paths().collect::<Vec<_>>(),
            vec![&PathBuf::from("/project_a")],
            "Thread A work_dirs should revert to only /project_a after removing /project_b"
        );
    }

    #[gpui::test]
    async fn test_new_workspace_inherits_global_last_used_agent(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            // Use an isolated DB so parallel tests can't overwrite our global key.
            cx.set_global(db::AppDatabase::test_new());
        });

        let custom_agent = Agent::Custom {
            id: "my-preferred-agent".into(),
        };
        cx.update(|cx| install_custom_agent("my-preferred-agent", cx));

        // Write a known agent to the global KVP to simulate a user who has
        // previously used this agent in another workspace.
        let kvp = cx.update(|cx| KeyValueStore::global(cx));
        write_global_last_used_agent(kvp, custom_agent.clone()).await;

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        // Load the panel via `load()`, which reads the global fallback
        // asynchronously when no per-workspace state exists.
        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, custom_agent,
                "new workspace should inherit the global last-used agent"
            );
        });
    }

    #[gpui::test]
    async fn test_new_workspace_preserves_uninstalled_global_agent_without_launch(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            // Use an isolated DB so parallel tests can't overwrite our global key.
            cx.set_global(db::AppDatabase::test_new());
        });

        let kvp = cx.update(|cx| KeyValueStore::global(cx));
        write_global_last_used_agent(
            kvp,
            Agent::Custom {
                id: "uninstalled-agent".into(),
            },
        )
        .await;

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent,
                Agent::Custom {
                    id: "uninstalled-agent".into()
                },
                "a missing default remains selected for local drafting"
            );
        });
    }

    #[gpui::test]
    async fn test_reopened_workspace_preserves_uninstalled_selection_over_global_agent(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            install_custom_agent("workspace-agent", cx);
            install_custom_agent("global-agent", cx);
            // Use an isolated DB so parallel tests can't overwrite our global key.
            cx.set_global(db::AppDatabase::test_new());
        });

        let global_agent = Agent::Custom {
            id: "global-agent".into(),
        };
        let kvp = cx.update(|cx| KeyValueStore::global(cx));
        write_global_last_used_agent(kvp, global_agent.clone()).await;

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });
        panel.update(cx, |panel, cx| {
            panel.selected_agent = Agent::Custom {
                id: "workspace-agent".into(),
            };
            panel.serialize(cx);
        });
        cx.run_until_parked();

        cx.update(|_window, cx| uninstall_custom_agent("workspace-agent", cx));

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let reloaded_panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        reloaded_panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent,
                Agent::Custom {
                    id: "workspace-agent".into()
                },
                "an installed global agent cannot take over a workspace selection"
            );
        });
    }

    #[gpui::test]
    async fn test_opened_workspace_does_not_replace_uninstalled_agent_from_source(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            install_custom_agent("my-custom-agent", cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project_a", json!({ "file.txt": "" }))
            .await;
        fs.insert_tree("/project_b", json!({ "file.txt": "" }))
            .await;
        let project_a = Project::test(fs.clone(), [Path::new("/project_a")], cx).await;
        let project_b = Project::test(fs.clone(), [Path::new("/project_b")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
        let workspace_a = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();
        let workspace_b = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project_b.clone(), window, cx)
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        panel_a.update(cx, |panel, _cx| {
            panel.selected_agent = Agent::Custom {
                id: "my-custom-agent".into(),
            };
        });

        cx.update(|_window, cx| uninstall_custom_agent("my-custom-agent", cx));

        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        panel_b.update_in(cx, |panel, window, cx| {
            panel.initialize_from_source_workspace_if_needed(workspace_a.downgrade(), window, cx);
        });
        cx.run_until_parked();

        panel_b.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent,
                Agent::Custom {
                    id: "my-custom-agent".into()
                },
                "a workspace transfer preserves the exact unavailable target"
            );
        });
    }

    #[gpui::test]
    async fn test_restored_thread_keeps_uninstalled_agent(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let external_agent_id = StubAgentServer::default_response().agent_id();
        cx.update(|_window, cx| install_custom_agent(external_agent_id.0.as_ref(), cx));

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        open_thread_with_connection(&panel, StubAgentConnection::new(), cx);
        send_message(&panel, cx);
        let thread_id = active_thread_id(&panel, cx);
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        cx.update(|_window, cx| uninstall_custom_agent(external_agent_id.0.as_ref(), cx));
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let reloaded_panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        reloaded_panel.read_with(cx, |panel, cx| {
            let conversation_view = panel
                .active_conversation_view()
                .expect("the last active thread should be restored");
            assert_eq!(
                conversation_view.read(cx).thread_id,
                thread_id,
                "the same thread should be restored"
            );
            assert_eq!(
                *conversation_view.read(cx).agent_key(),
                Agent::Custom {
                    id: external_agent_id.clone()
                },
                "a restored thread should keep its original agent"
            );
        });
    }

    #[gpui::test]
    async fn test_restored_draft_keeps_uninstalled_agent_and_text(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let external_agent_id = StubAgentServer::default_response().agent_id();
        cx.update(|_window, cx| install_custom_agent(external_agent_id.0.as_ref(), cx));

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        crate::test_support::open_draft_with_connection(&panel, StubAgentConnection::new(), cx);
        crate::test_support::type_draft_prompt(&panel, "Unsent draft", cx);
        let draft_thread_id = active_thread_id(&panel, cx);
        panel.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        cx.update(|_window, cx| uninstall_custom_agent(external_agent_id.0.as_ref(), cx));
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let reloaded_panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        reloaded_panel.read_with(cx, |panel, cx| {
            let draft = panel
                .draft_thread
                .as_ref()
                .expect("the draft should be restored");
            assert_eq!(
                draft.read(cx).thread_id,
                draft_thread_id,
                "the same draft should be restored"
            );
            assert_eq!(
                *draft.read(cx).agent_key(),
                Agent::Custom {
                    id: external_agent_id.clone()
                },
                "a restored draft should keep the original recipient"
            );
            assert_eq!(
                panel.selected_agent,
                Agent::Custom {
                    id: external_agent_id.clone()
                },
                "the panel should preserve the uninstalled target"
            );
            assert!(
                panel
                    .connection_store
                    .read(cx)
                    .entry(&panel.selected_agent)
                    .is_none()
            );
            assert_eq!(
                draft
                    .read(cx)
                    .local_draft_editor()
                    .expect("unconnected editor")
                    .read(cx)
                    .text(cx),
                "Unsent draft"
            );
        });

        let persisted_prompt =
            cx.update(|_window, cx| crate::draft_prompt_store::read(draft_thread_id, cx));
        assert!(
            persisted_prompt.is_some_and(|blocks| !blocks.is_empty()),
            "a restored draft should keep the text the user had typed"
        );
    }

    #[gpui::test(iterations = 25)]
    async fn test_select_agent_action_updates_visible_draft(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
        });

        cx.dispatch_action(SelectAgent {
            agent: "my-configured-agent".to_string(),
        });
        cx.run_until_parked();

        let expected_agent = Agent::Custom {
            id: "my-configured-agent".into(),
        };

        panel.read_with(cx, |panel, cx| {
            let draft = panel.draft_thread.as_ref().expect("draft should exist");
            assert_eq!(panel.selected_agent, expected_agent);
            assert_eq!(*draft.read(cx).agent_key(), expected_agent);
        });

        let kvp = cx.update(|_, cx| KeyValueStore::global(cx));
        assert_eq!(
            read_global_last_used_agent(&kvp),
            Some(expected_agent),
            "the selection should be persisted as the global last-used agent"
        );
    }

    #[gpui::test]
    async fn test_workspaces_maintain_independent_agent_selection(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project_a = Project::test(fs.clone(), [], cx).await;
        let project_b = Project::test(fs, [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));

        let workspace_a = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        let workspace_b = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project_b.clone(), window, cx)
            })
            .unwrap();

        workspace_a.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        workspace_b.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let agent_a = Agent::Custom {
            id: "agent-alpha".into(),
        };
        let agent_b = Agent::Custom {
            id: "agent-beta".into(),
        };
        cx.update(|_window, cx| {
            install_custom_agent("agent-alpha", cx);
            install_custom_agent("agent-beta", cx);
        });

        // Set up workspace A with agent_a
        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });
        panel_a.update(cx, |panel, _cx| {
            panel.selected_agent = agent_a.clone();
        });

        // Set up workspace B with agent_b
        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });
        panel_b.update(cx, |panel, _cx| {
            panel.selected_agent = agent_b.clone();
        });

        // Serialize both panels
        panel_a.update(cx, |panel, cx| panel.serialize(cx));
        panel_b.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        // Load fresh panels from serialized state and verify independence
        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_a = AgentPanel::load(workspace_a.downgrade(), async_cx)
            .await
            .expect("panel A load should succeed");
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_b = AgentPanel::load(workspace_b.downgrade(), async_cx)
            .await
            .expect("panel B load should succeed");
        cx.run_until_parked();

        loaded_a.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, agent_a,
                "workspace A should restore agent-alpha, not agent-beta"
            );
        });

        loaded_b.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, agent_b,
                "workspace B should restore agent-beta, not agent-alpha"
            );
        });
    }

    #[gpui::test]
    async fn test_new_thread_uses_workspace_selected_agent(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let custom_agent = Agent::Custom {
            id: "my-custom-agent".into(),
        };

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Set selected_agent to a custom agent
        panel.update(cx, |panel, _cx| {
            panel.selected_agent = custom_agent.clone();
        });

        // Call new_thread, which internally calls external_thread(None, ...)
        // This resolves the agent from self.selected_agent
        panel.update_in(cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx);
        });

        panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, custom_agent,
                "selected_agent should remain the custom agent after new_thread"
            );
            assert!(
                panel.active_conversation_view().is_some(),
                "a thread should have been created"
            );
        });
    }

    #[gpui::test]
    async fn test_draft_replaced_when_selected_agent_changes(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Opening the default draft does not start an agent.
        panel.update_in(cx, |panel, window, cx| {
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });

        let first_draft_id = panel.read_with(cx, |panel, cx| {
            assert!(panel.draft_thread.is_some());
            assert_eq!(panel.selected_agent, Agent::default());
            let draft = panel.draft_thread.as_ref().unwrap();
            assert_eq!(*draft.read(cx).agent_key(), Agent::default());
            draft.entity_id()
        });

        // Switch selected_agent to a custom agent, then activate_draft again.
        // The empty draft should be replaced.
        let custom_agent = Agent::Custom {
            id: "my-custom-agent".into(),
        };
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = custom_agent.clone();
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });

        panel.read_with(cx, |panel, cx| {
            let draft = panel.draft_thread.as_ref().expect("draft should exist");
            assert_ne!(
                draft.entity_id(),
                first_draft_id,
                "a new draft should have been created"
            );
            assert_eq!(
                *draft.read(cx).agent_key(),
                custom_agent,
                "the new draft should use the custom agent"
            );
        });

        // Calling activate_draft again with the same agent should return the
        // cached draft (no replacement).
        let second_draft_id = panel.read_with(cx, |panel, _cx| {
            panel.draft_thread.as_ref().unwrap().entity_id()
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });

        panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.draft_thread.as_ref().unwrap().entity_id(),
                second_draft_id,
                "draft should be reused when the agent has not changed"
            );
        });
    }

    #[gpui::test]
    async fn test_activate_draft_preserves_typed_content(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Create a draft using the Stub agent, which connects synchronously.
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        let initial_draft_id = panel.read_with(cx, |panel, _cx| {
            panel.draft_thread.as_ref().unwrap().entity_id()
        });
        let initial_thread_id =
            panel.read_with(cx, |panel, cx| panel.active_thread_id(cx).unwrap());

        // Type some text into the draft editor.
        let thread_view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let message_editor = thread_view.read_with(cx, |view, _cx| view.message_editor.clone());
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Don't lose me!", window, cx);
        });

        // Press cmd-n on a typed draft — the draft is parked into
        // `retained_threads` so the user can return to it from the
        // sidebar, and a fresh, *empty* ephemeral draft becomes active.
        // The parked draft retains the prompt; the new one is a blank
        // slate.
        cx.dispatch_action(NewThread);
        cx.run_until_parked();

        panel.read_with(cx, |panel, _cx| {
            assert!(
                panel.retained_threads.contains_key(&initial_thread_id),
                "typed draft should have been parked into retained_threads"
            );
            let active_draft_id = panel.draft_thread.as_ref().unwrap().entity_id();
            assert_ne!(
                active_draft_id, initial_draft_id,
                "cmd-n should produce a fresh ephemeral draft"
            );
        });

        // The parked draft still holds the typed prompt.
        let parked_text = panel.read_with(cx, |panel, cx| panel.editor_text(initial_thread_id, cx));
        assert_eq!(
            parked_text.as_deref(),
            Some("Don't lose me!"),
            "parked draft should retain the typed prompt"
        );

        // The new active draft starts empty — no carry-over.
        let active_thread_id = panel.read_with(cx, |panel, cx| panel.active_thread_id(cx).unwrap());
        let active_text = panel.read_with(cx, |panel, cx| panel.editor_text(active_thread_id, cx));
        assert_eq!(
            active_text, None,
            "fresh ephemeral draft should start empty, not carry the parked draft's prompt"
        );
    }

    /// When the user is viewing a *parked* draft (selected from the
    /// sidebar) and presses `+`, the panel should just focus the
    /// ephemeral new-draft slot — not park it and create yet another
    /// empty draft. `+` is "go to my new-thread slot", not "reset state".
    #[gpui::test]
    async fn test_plus_with_parked_draft_active_focuses_ephemeral(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        workspace.update(cx, |workspace, _cx| workspace.set_random_database_id());
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Open an initial draft, type into it, then press `+` to park it
        // and create a fresh ephemeral. The fresh ephemeral is what we'll
        // expect to refocus later.
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();
        let parked_thread_id = crate::test_support::active_thread_id(&panel, cx);
        crate::test_support::type_draft_prompt(&panel, "parked draft prompt", cx);
        panel.update_in(cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx);
        });
        cx.run_until_parked();

        let ephemeral_thread_id = crate::test_support::active_thread_id(&panel, cx);
        let ephemeral_entity_id = panel.read_with(cx, |panel, _cx| {
            panel.draft_thread.as_ref().unwrap().entity_id()
        });
        assert_ne!(
            ephemeral_thread_id, parked_thread_id,
            "sanity: parking should have produced a fresh ephemeral draft"
        );

        // Activate the parked draft (simulates clicking it in the sidebar).
        panel.update_in(cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::Stub,
                parked_thread_id,
                None,
                None,
                true,
                AgentThreadSource::Sidebar,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            crate::test_support::active_thread_id(&panel, cx),
            parked_thread_id,
            "sanity: parked draft should be the active view after load_agent_thread"
        );
        // The parked draft has content, so it was NOT reclaimed as
        // ephemeral. The previous ephemeral draft should still be in
        // the draft_thread slot.
        panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.draft_thread.as_ref().unwrap().entity_id(),
                ephemeral_entity_id,
                "ephemeral draft slot should still hold the fresh draft"
            );
        });

        // Now press `+`. The ephemeral draft should become the active
        // view since it matches the selected agent.
        panel.update_in(cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.active_thread_id(cx),
                Some(ephemeral_thread_id),
                "`+` should have switched back to the existing ephemeral draft"
            );
            assert_eq!(
                panel.draft_thread.as_ref().unwrap().entity_id(),
                ephemeral_entity_id,
                "`+` should not have replaced the ephemeral draft"
            );
            assert!(
                panel.retained_threads.contains_key(&parked_thread_id),
                "parked draft should remain in `retained_threads`"
            );
        });
    }

    /// When viewing a parked draft (agent A) and selecting a different
    /// agent (B) from the dropdown menu, the panel should create a fresh
    /// draft for agent B — not reuse the existing ephemeral draft that
    /// was bound to agent A.
    #[gpui::test]
    async fn test_new_external_agent_replaces_mismatched_ephemeral_draft(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        workspace.update(cx, |workspace, _cx| workspace.set_random_database_id());
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Create a draft with Stub agent, type into it, then press `+`
        // to park it — this also creates a fresh ephemeral draft (Stub).
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::Stub;
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();
        let parked_thread_id = crate::test_support::active_thread_id(&panel, cx);
        crate::test_support::type_draft_prompt(&panel, "parked prompt", cx);
        panel.update_in(cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx);
        });
        cx.run_until_parked();

        let ephemeral_thread_id = crate::test_support::active_thread_id(&panel, cx);
        assert_ne!(ephemeral_thread_id, parked_thread_id);
        panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.draft_thread.as_ref().unwrap().read(cx).agent_key(),
                &Agent::Stub,
                "ephemeral draft should be Stub agent"
            );
        });

        // Navigate back to the parked draft (simulates sidebar click).
        panel.update_in(cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::Stub,
                parked_thread_id,
                None,
                None,
                true,
                AgentThreadSource::Sidebar,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            crate::test_support::active_thread_id(&panel, cx),
            parked_thread_id,
        );

        // Now switch to NativeAgent (simulates selecting a different
        // agent from the toolbar dropdown). This should NOT reuse the
        // Stub ephemeral draft — it should replace it with one bound to
        // NativeAgent.
        panel.update_in(cx, |panel, window, cx| {
            panel.selected_agent = Agent::NativeAgent;
            panel.activate_new_thread(true, AgentThreadSource::AgentPanel, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            let draft = panel.draft_thread.as_ref().expect("draft should exist");
            assert_eq!(
                draft.read(cx).agent_key(),
                &Agent::NativeAgent,
                "ephemeral draft should be bound to NativeAgent, not Stub"
            );
            let active_id = panel.active_thread_id(cx).unwrap();
            assert_ne!(
                active_id, ephemeral_thread_id,
                "old Stub ephemeral draft should have been replaced"
            );
            assert!(
                panel.retained_threads.contains_key(&parked_thread_id),
                "parked draft should still be in retained_threads"
            );
        });
    }

    #[gpui::test]
    async fn test_typed_draft_is_parked_when_switching_agents(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Create a draft with a custom stub server that connects synchronously.
        panel.update_in(cx, |panel, window, cx| {
            panel.open_draft_with_server(
                Rc::new(StubAgentServer::new(StubAgentConnection::new())),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let initial_draft_id = panel.read_with(cx, |panel, _cx| {
            panel.draft_thread.as_ref().unwrap().entity_id()
        });
        let initial_thread_id =
            panel.read_with(cx, |panel, cx| panel.active_thread_id(cx).unwrap());

        // Type text into the first draft's editor.
        let thread_view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let message_editor = thread_view.read_with(cx, |view, _cx| view.message_editor.clone());
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("saved prompt", window, cx);
        });

        // Switch to a different agent. The typed draft should be parked
        // into `retained_threads` (keeping the user's prompt accessible
        // from the sidebar) and a fresh empty draft on the new agent
        // should become active.
        cx.dispatch_action(NewExternalAgentThread {
            agent: Agent::Stub.id(),
        });
        cx.run_until_parked();

        // A new draft should have been created for the Stub agent.
        panel.read_with(cx, |panel, cx| {
            let draft = panel.draft_thread.as_ref().expect("draft should exist");
            assert_ne!(
                draft.entity_id(),
                initial_draft_id,
                "a new draft should have been created for the new agent"
            );
            assert_eq!(
                *draft.read(cx).agent_key(),
                Agent::Stub,
                "new draft should use the new agent"
            );
            assert!(
                panel.retained_threads.contains_key(&initial_thread_id),
                "typed draft should have been parked into retained_threads"
            );
        });

        // The parked draft retains the prompt.
        let parked_text = panel.read_with(cx, |panel, cx| panel.editor_text(initial_thread_id, cx));
        assert_eq!(
            parked_text.as_deref(),
            Some("saved prompt"),
            "parked draft should retain the user's prompt"
        );

        // The new draft on the new agent starts empty.
        let active_thread_id = panel.read_with(cx, |panel, cx| panel.active_thread_id(cx).unwrap());
        let active_text = panel.read_with(cx, |panel, cx| panel.editor_text(active_thread_id, cx));
        assert_eq!(
            active_text, None,
            "new draft on the new agent should start empty, not carry the parked draft's prompt"
        );
    }

    #[gpui::test]
    async fn test_rollback_all_succeed_returns_ok(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.executor().run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project.repositories(cx).values().next().unwrap().clone()
        });

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let path_a = PathBuf::from("/worktrees/branch/project_a");
        let path_b = PathBuf::from("/worktrees/branch/project_b");

        let (sender_a, receiver_a) = futures::channel::oneshot::channel::<Result<()>>();
        let (sender_b, receiver_b) = futures::channel::oneshot::channel::<Result<()>>();
        sender_a.send(Ok(())).unwrap();
        sender_b.send(Ok(())).unwrap();

        let creation_infos = vec![
            (repository.clone(), path_a.clone(), receiver_a),
            (repository.clone(), path_b.clone(), receiver_b),
        ];

        let fs_clone = fs.clone();
        let result = multi_workspace
            .update(cx, |_, window, cx| {
                window.spawn(cx, async move |cx| {
                    git_ui_core::worktree_service::await_and_rollback_on_failure(
                        creation_infos,
                        fs_clone,
                        cx,
                    )
                    .await
                })
            })
            .unwrap()
            .await;

        let paths = result.expect("all succeed should return Ok");
        assert_eq!(paths, vec![path_a, path_b]);
    }

    #[gpui::test]
    async fn test_rollback_on_failure_attempts_all_worktrees(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.executor().run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project.repositories(cx).values().next().unwrap().clone()
        });

        // Actually create a worktree so it exists in FakeFs for rollback to find.
        let success_path = PathBuf::from("/worktrees/branch/project");
        cx.update(|cx| {
            repository.update(cx, |repo, _| {
                repo.create_worktree(
                    git::repository::CreateWorktreeTarget::NewBranch {
                        branch_name: "branch".to_string(),
                        base_sha: None,
                    },
                    success_path.clone(),
                )
            })
        })
        .await
        .unwrap()
        .unwrap();
        cx.executor().run_until_parked();

        // Verify the worktree directory exists before rollback.
        assert!(
            fs.is_dir(&success_path).await,
            "worktree directory should exist before rollback"
        );

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        // Build creation_infos: one success, one failure.
        let failed_path = PathBuf::from("/worktrees/branch/failed_project");

        let (sender_ok, receiver_ok) = futures::channel::oneshot::channel::<Result<()>>();
        let (sender_err, receiver_err) = futures::channel::oneshot::channel::<Result<()>>();
        sender_ok.send(Ok(())).unwrap();
        sender_err
            .send(Err(anyhow!("branch already exists")))
            .unwrap();

        let creation_infos = vec![
            (repository.clone(), success_path.clone(), receiver_ok),
            (repository.clone(), failed_path.clone(), receiver_err),
        ];

        let fs_clone = fs.clone();
        let result = multi_workspace
            .update(cx, |_, window, cx| {
                window.spawn(cx, async move |cx| {
                    git_ui_core::worktree_service::await_and_rollback_on_failure(
                        creation_infos,
                        fs_clone,
                        cx,
                    )
                    .await
                })
            })
            .unwrap()
            .await;

        assert!(
            result.is_err(),
            "should return error when any creation fails"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("branch already exists"),
            "error should mention the original failure: {err_msg}"
        );

        // The successful worktree should have been rolled back by git.
        cx.executor().run_until_parked();
        assert!(
            !fs.is_dir(&success_path).await,
            "successful worktree directory should be removed by rollback"
        );
    }

    #[gpui::test]
    async fn test_rollback_on_canceled_receiver(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.executor().run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project.repositories(cx).values().next().unwrap().clone()
        });

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let path = PathBuf::from("/worktrees/branch/project");

        // Drop the sender to simulate a canceled receiver.
        let (_sender, receiver) = futures::channel::oneshot::channel::<Result<()>>();
        drop(_sender);

        let creation_infos = vec![(repository.clone(), path.clone(), receiver)];

        let fs_clone = fs.clone();
        let result = multi_workspace
            .update(cx, |_, window, cx| {
                window.spawn(cx, async move |cx| {
                    git_ui_core::worktree_service::await_and_rollback_on_failure(
                        creation_infos,
                        fs_clone,
                        cx,
                    )
                    .await
                })
            })
            .unwrap()
            .await;

        assert!(
            result.is_err(),
            "should return error when receiver is canceled"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("canceled"),
            "error should mention cancellation: {err_msg}"
        );
    }

    #[gpui::test]
    async fn test_rollback_cleans_up_orphan_directories(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.executor().run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project.repositories(cx).values().next().unwrap().clone()
        });

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        // Simulate the orphan state: create_dir_all was called but git
        // worktree add failed, leaving a directory with leftover files.
        let orphan_path = PathBuf::from("/worktrees/branch/orphan_project");
        fs.insert_tree(
            "/worktrees/branch/orphan_project",
            json!({ "leftover.txt": "junk" }),
        )
        .await;

        assert!(
            fs.is_dir(&orphan_path).await,
            "orphan dir should exist before rollback"
        );

        let (sender, receiver) = futures::channel::oneshot::channel::<Result<()>>();
        sender.send(Err(anyhow!("hook failed"))).unwrap();

        let creation_infos = vec![(repository.clone(), orphan_path.clone(), receiver)];

        let fs_clone = fs.clone();
        let result = multi_workspace
            .update(cx, |_, window, cx| {
                window.spawn(cx, async move |cx| {
                    git_ui_core::worktree_service::await_and_rollback_on_failure(
                        creation_infos,
                        fs_clone,
                        cx,
                    )
                    .await
                })
            })
            .unwrap()
            .await;

        cx.executor().run_until_parked();

        assert!(result.is_err());
        assert!(
            !fs.is_dir(&orphan_path).await,
            "orphan worktree directory should be removed by filesystem cleanup"
        );
    }

    #[gpui::test]
    async fn test_selected_agent_syncs_when_navigating_between_threads(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let stub_agent = Agent::Custom { id: "Test".into() };

        // Open thread A and send a message so it is retained.
        let connection_a = StubAgentConnection::new();
        connection_a.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("response a".into()),
        )]);
        open_thread_with_connection(&panel, connection_a, &mut cx);
        let _session_id_a = active_session_id(&panel, &cx);
        let thread_id_a = active_thread_id(&panel, &cx);
        send_message(&panel, &mut cx);
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.selected_agent, stub_agent);
        });

        // Open thread B with a different agent — thread A goes to retained.
        let custom_agent = Agent::Custom {
            id: "my-custom-agent".into(),
        };
        let connection_b = StubAgentConnection::new()
            .with_agent_id("my-custom-agent".into())
            .with_telemetry_id("my-custom-agent".into());
        connection_b.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("response b".into()),
        )]);
        open_thread_with_custom_connection(&panel, connection_b, &mut cx);
        send_message(&panel, &mut cx);
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, custom_agent,
                "selected_agent should have changed to the custom agent"
            );
        });

        // Navigate back to thread A via load_agent_thread.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.load_agent_thread(
                stub_agent.clone(),
                thread_id_a,
                None,
                None,
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, stub_agent,
                "selected_agent should sync back to thread A's agent"
            );
        });
    }

    #[gpui::test]
    async fn test_classify_worktrees_skips_non_git_root_with_nested_repo(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/repo_a",
            json!({
                ".git": {},
                "src": { "main.rs": "" }
            }),
        )
        .await;
        fs.insert_tree(
            "/repo_b",
            json!({
                ".git": {},
                "src": { "lib.rs": "" }
            }),
        )
        .await;
        // `plain_dir` is NOT a git repo, but contains a nested git repo.
        fs.insert_tree(
            "/plain_dir",
            json!({
                "nested_repo": {
                    ".git": {},
                    "src": { "lib.rs": "" }
                }
            }),
        )
        .await;

        let project = Project::test(
            fs.clone(),
            [
                Path::new("/repo_a"),
                Path::new("/repo_b"),
                Path::new("/plain_dir"),
            ],
            cx,
        )
        .await;

        // Let the worktree scanner discover all `.git` directories.
        cx.executor().run_until_parked();

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, window, cx))
        });

        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            let (git_repos, non_git_paths) =
                git_ui_core::worktree_service::classify_worktrees(panel.project.read(cx), cx);

            let git_work_dirs: Vec<PathBuf> = git_repos
                .iter()
                .map(|repo| repo.read(cx).work_directory_abs_path.to_path_buf())
                .collect();

            assert_eq!(
                git_repos.len(),
                2,
                "only repo_a and repo_b should be classified as git repos, \
                 but got: {git_work_dirs:?}"
            );
            assert!(
                git_work_dirs.contains(&PathBuf::from("/repo_a")),
                "repo_a should be in git_repos: {git_work_dirs:?}"
            );
            assert!(
                git_work_dirs.contains(&PathBuf::from("/repo_b")),
                "repo_b should be in git_repos: {git_work_dirs:?}"
            );

            assert_eq!(
                non_git_paths,
                vec![PathBuf::from("/plain_dir")],
                "plain_dir should be classified as a non-git path \
                 (not matched to nested_repo inside it)"
            );
        });
    }
    #[gpui::test]
    async fn test_vim_search_does_not_steal_focus_from_agent_panel(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            vim::init(cx);
            search::init(cx);

            // Enable vim mode
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |s| s.vim_mode = Some(true));
            });

            // Load vim keybindings
            let mut vim_key_bindings =
                settings::KeymapFile::load_asset_allow_partial_failure("keymaps/vim.json", cx)
                    .unwrap();
            for key_binding in &mut vim_key_bindings {
                key_binding.set_meta(settings::KeybindSource::Vim.meta());
            }
            cx.bind_keys(vim_key_bindings);
        });

        // Create a project with a file so we have a buffer in the center pane.
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "hello world" }))
            .await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        // Open a file in the center pane.
        workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.open_paths(
                    vec![PathBuf::from("/project/file.txt")],
                    workspace::OpenOptions::default(),
                    None,
                    window,
                    cx,
                )
            })
            .await;
        cx.run_until_parked();

        // Add a BufferSearchBar to the center pane's toolbar, as a real
        // workspace would have.
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.active_pane().update(cx, |pane, cx| {
                pane.toolbar().update(cx, |toolbar, cx| {
                    let search_bar = cx.new(|cx| search::BufferSearchBar::new(None, window, cx));
                    toolbar.add_item(search_bar, window, cx);
                });
            });
        });

        // Create the agent panel and add it to the workspace.
        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Open a thread so the panel has an active editor.
        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);

        // Focus the agent panel.
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.focus_panel::<AgentPanel>(window, cx);
        });
        cx.run_until_parked();

        // Verify the agent panel has focus.
        workspace.update_in(&mut cx, |_, window, cx| {
            assert!(
                panel.read(cx).focus_handle(cx).contains_focused(window, cx),
                "Agent panel should be focused before pressing '/'"
            );
        });

        // Press '/' — the vim search keybinding.
        cx.simulate_keystrokes("/");

        // Focus should remain on the agent panel.
        workspace.update_in(&mut cx, |_, window, cx| {
            assert!(
                panel.read(cx).focus_handle(cx).contains_focused(window, cx),
                "Focus should remain on the agent panel after pressing '/'"
            );
        });
    }

    /// Connection that tracks closed sessions and detects prompts against
    /// sessions that no longer exist, used to reproduce session disassociation.
    #[derive(Clone, Default)]
    struct DisassociationTrackingConnection {
        next_session_number: Arc<Mutex<usize>>,
        sessions: Arc<Mutex<HashSet<acp_v2::SessionId>>>,
        closed_sessions: Arc<Mutex<Vec<acp_v2::SessionId>>>,
        missing_prompt_sessions: Arc<Mutex<Vec<acp_v2::SessionId>>>,
    }

    impl DisassociationTrackingConnection {
        fn new() -> Self {
            Self::default()
        }

        fn create_session(
            self: Rc<Self>,
            session_id: acp_v2::SessionId,
            project: Entity<Project>,
            work_dirs: PathList,
            title: Option<SharedString>,
            cx: &mut App,
        ) -> Entity<AcpThread> {
            self.sessions.lock().insert(session_id.clone());

            let action_log = cx.new(|_| ActionLog::new(project.clone()));
            cx.new(|cx| {
                AcpThread::new(
                    None,
                    title,
                    Some(work_dirs),
                    self,
                    project,
                    action_log,
                    session_id,
                    watch::Receiver::constant(
                        acp_v2::PromptCapabilities::new()
                            .image(acp_v2::PromptImageCapabilities::new())
                            .audio(acp_v2::PromptAudioCapabilities::new())
                            .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                    ),
                    cx,
                )
            })
        }
    }

    impl AgentConnection for DisassociationTrackingConnection {
        fn agent_id(&self) -> AgentId {
            agent::ZED_AGENT_ID.clone()
        }

        fn telemetry_id(&self) -> SharedString {
            "disassociation-tracking-test".into()
        }

        fn new_session(
            self: Rc<Self>,
            project: Entity<Project>,
            work_dirs: PathList,
            cx: &mut App,
        ) -> Task<Result<Entity<AcpThread>>> {
            let session_id = {
                let mut next_session_number = self.next_session_number.lock();
                let session_id = acp_v2::SessionId::new(format!(
                    "disassociation-tracking-session-{}",
                    *next_session_number
                ));
                *next_session_number += 1;
                session_id
            };
            let thread = self.create_session(session_id, project, work_dirs, None, cx);
            Task::ready(Ok(thread))
        }

        fn supports_load_session(&self) -> bool {
            true
        }

        fn load_session(
            self: Rc<Self>,
            session_id: acp_v2::SessionId,
            project: Entity<Project>,
            work_dirs: PathList,
            title: Option<SharedString>,
            cx: &mut App,
        ) -> Task<Result<Entity<AcpThread>>> {
            let thread = self.create_session(session_id, project, work_dirs, title, cx);
            thread.update(cx, |thread, cx| {
                thread
                    .handle_session_update(
                        acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(
                            "Restored user message".into(),
                        )),
                        cx,
                    )
                    .expect("restored user message should be applied");
                thread
                    .handle_session_update(
                        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                            "Restored assistant message".into(),
                        )),
                        cx,
                    )
                    .expect("restored assistant message should be applied");
            });
            Task::ready(Ok(thread))
        }

        fn supports_close_session(&self) -> bool {
            true
        }

        fn close_session(
            self: Rc<Self>,
            session_id: &acp_v2::SessionId,
            _cx: &mut App,
        ) -> Task<Result<()>> {
            self.sessions.lock().remove(session_id);
            self.closed_sessions.lock().push(session_id.clone());
            Task::ready(Ok(()))
        }

        fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
            &[]
        }

        fn authenticate(
            &self,
            _method_id: acp_v2::AuthMethodId,
            _cx: &mut App,
        ) -> Task<Result<()>> {
            Task::ready(Ok(()))
        }

        fn prompt(
            &self,
            params: acp_v2::PromptRequest,
            _cx: &mut App,
        ) -> Task<Result<acp::PromptResponse>> {
            let session_id = params.session_id;
            if !self.sessions.lock().contains(&session_id) {
                self.missing_prompt_sessions.lock().push(session_id);
                return Task::ready(Err(anyhow!("Session not found")));
            }

            Task::ready(Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)))
        }

        fn cancel(&self, _session_id: &acp_v2::SessionId, _cx: &mut App) -> anyhow::Result<()> {
            Ok(())
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    async fn setup_workspace_panel(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, Entity<AgentPanel>, VisualTestContext) {
        setup_workspace_with_files(cx, json!({ "file.txt": "" })).await
    }

    async fn setup_workspace_with_files(
        cx: &mut TestAppContext,
        files: serde_json::Value,
    ) -> (Entity<Workspace>, Entity<AgentPanel>, VisualTestContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", files).await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        (workspace, panel, cx)
    }

    /// Reproduces the retained-thread reset race:
    ///
    /// 1. Thread A is active and Connected.
    /// 2. User switches to thread B → A goes to retained_threads.
    /// 3. A thread_error is set on retained A's thread view.
    /// 4. AgentServersUpdated fires → retained A's handle_agent_servers_updated
    ///    sees has_thread_error=true → calls reset() → close_all_sessions →
    ///    session X removed, state = Loading.
    /// 5. User reopens thread X via open_thread → load_agent_thread checks
    ///    retained A's has_session → returns false (state is Loading) →
    ///    creates new ConversationView C.
    /// 6. Both A's reload task and C's load task complete → both call
    ///    load_session(X) → both get Connected with session X.
    /// 7. A is eventually cleaned up → on_release → close_all_sessions →
    ///    removes session X.
    /// 8. C sends → "Session not found".
    #[gpui::test]
    async fn test_retained_thread_reset_race_disassociates_session(cx: &mut TestAppContext) {
        let (_workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        cx.run_until_parked();

        let connection = DisassociationTrackingConnection::new();
        panel.update(&mut cx, |panel, cx| {
            panel.connection_store.update(cx, |store, cx| {
                store.restart_connection(
                    Agent::Stub,
                    Rc::new(StubAgentServer::new(connection.clone())),
                    cx,
                );
            });
        });
        cx.run_until_parked();

        // Step 1: Open thread A and send a message.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.external_thread(
                Some(Agent::Stub),
                None,
                None,
                None,
                None,
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        send_message(&panel, &mut cx);

        let session_id_a = active_session_id(&panel, &cx);
        let _thread_id_a = active_thread_id(&panel, &cx);

        // Step 2: Open thread B → A goes to retained_threads.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.external_thread(
                Some(Agent::Stub),
                None,
                None,
                None,
                None,
                true,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        send_message(&panel, &mut cx);

        // Confirm A is retained.
        panel.read_with(&cx, |panel, _cx| {
            assert!(
                panel.retained_threads.contains_key(&_thread_id_a),
                "thread A should be in retained_threads after switching to B"
            );
        });

        // Step 3: Set a thread_error on retained A's active thread view.
        // This simulates an API error that occurred before the user switched
        // away, or a transient failure.
        let retained_conversation_a = panel.read_with(&cx, |panel, _cx| {
            panel
                .retained_threads
                .get(&_thread_id_a)
                .expect("thread A should be retained")
                .clone()
        });
        retained_conversation_a.update(&mut cx, |conversation, cx| {
            if let Some(thread_view) = conversation.active_thread() {
                thread_view.update(cx, |view, cx| {
                    view.handle_thread_error(
                        crate::conversation_view::ThreadError::Other {
                            message: "simulated error".into(),
                            acp_error_code: None,
                        },
                        cx,
                    );
                });
            }
        });

        // Confirm the thread error is set.
        retained_conversation_a.read_with(&cx, |conversation, cx| {
            let connected = conversation.as_connected().expect("should be connected");
            assert!(
                connected.has_thread_error(cx),
                "retained A should have a thread error"
            );
        });

        // Step 4: Emit AgentServersUpdated → retained A's
        // handle_agent_servers_updated sees has_thread_error=true,
        // calls reset(), which closes session X and sets state=Loading.
        //
        // Critically, we do NOT call run_until_parked between the emit
        // and open_thread. The emit's synchronous effects (event delivery
        // → reset() → close_all_sessions → state=Loading) happen during
        // the update's flush_effects. But the async reload task spawned
        // by initial_state has NOT been polled yet.
        panel.update(&mut cx, |panel, cx| {
            panel.project.update(cx, |project, cx| {
                project
                    .agent_server_store()
                    .update(cx, |_store, cx| cx.emit(project::AgentServersUpdated));
            });
        });
        // After this update returns, the retained ConversationView is in
        // Loading state (reset ran synchronously), but its async reload
        // task hasn't executed yet.

        // Step 5: Immediately open thread X by its original identity, BEFORE
        // the retained view's async reload completes. load_agent_thread
        // checks retained A's has_session → returns false (state is
        // Loading) → creates a NEW ConversationView C for session X.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.load_agent_thread(
                Agent::Stub,
                _thread_id_a,
                None,
                None,
                true,
                AgentThreadSource::Sidebar,
                window,
                cx,
            );
        });

        // NOW settle everything: both async tasks (A's reload and C's load)
        // complete, both register session X.
        cx.run_until_parked();

        // Verify session A is the active session via C.
        panel.read_with(&cx, |panel, cx| {
            let active_session = panel
                .active_agent_thread(cx)
                .map(|t| t.read(cx).session_id().clone());
            assert_eq!(
                active_session,
                Some(session_id_a.clone()),
                "session A should be the active session after open_thread"
            );
        });

        // Step 6: Force the retained ConversationView A to be dropped
        // while the active view (C) still has the same session.
        // We can't use remove_thread because C shares the same ThreadId
        // and remove_thread would kill the active view too. Instead,
        // directly remove from retained_threads and drop the handle
        // so on_release → close_all_sessions fires only on A.
        drop(retained_conversation_a);
        panel.update(&mut cx, |panel, _cx| {
            panel.remove_retained_thread(&_thread_id_a);
        });
        cx.run_until_parked();

        // The key assertion: sending messages on the ACTIVE view (C)
        // must succeed. If the session was disassociated by A's cleanup,
        // this will fail with "Session not found".
        send_message(&panel, &mut cx);
        send_message(&panel, &mut cx);

        let missing = connection.missing_prompt_sessions.lock().clone();
        assert!(
            missing.is_empty(),
            "session should not be disassociated after retained thread reset race, \
             got missing prompt sessions: {:?}",
            missing
        );

        panel.read_with(&cx, |panel, cx| {
            let active_view = panel
                .active_conversation_view()
                .expect("conversation should remain open");
            let connected = active_view
                .read(cx)
                .as_connected()
                .expect("conversation should be connected");
            assert!(
                !connected.has_thread_error(cx),
                "conversation should not have a thread error"
            );
        });
    }

    #[gpui::test]
    async fn test_initialize_from_source_transfers_draft_to_fresh_panel(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project_a", json!({ "file.txt": "" }))
            .await;
        fs.insert_tree("/project_b", json!({ "file.txt": "" }))
            .await;
        let project_a = Project::test(fs.clone(), [Path::new("/project_a")], cx).await;
        let project_b = Project::test(fs.clone(), [Path::new("/project_b")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));

        let workspace_a = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let workspace_b = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project_b.clone(), window, cx)
            })
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        cx.update(|_window, cx| {
            install_custom_agent(
                StubAgentServer::default_response().agent_id().0.as_ref(),
                cx,
            )
        });

        // Set up panel_a with an active thread and type draft text.
        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        cx.run_until_parked();

        panel_a.update_in(cx, |panel, window, cx| {
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::default_response()),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let thread_view_a =
            panel_a.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let editor_a = thread_view_a.read_with(cx, |view, _cx| view.message_editor.clone());
        editor_a.update_in(cx, |editor, window, cx| {
            editor.set_text("Draft from workspace A", window, cx);
        });

        // Set up panel_b on workspace_b — starts as a fresh, empty panel.
        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        cx.run_until_parked();

        // Initializing panel_b from workspace_a should transfer the draft,
        // even if panel_b already has an auto-created empty draft thread
        // (which set_active creates during add_panel).
        let transferred = panel_b.update_in(cx, |panel, window, cx| {
            panel.initialize_from_source_workspace_if_needed(workspace_a.downgrade(), window, cx)
        });
        assert!(
            transferred,
            "fresh destination panel should accept source content"
        );

        // Verify the panel was initialized: the base_view should now be an
        // AgentThread (not Uninitialized) and a draft_thread should be set.
        // We can't check the message editor text directly because the thread
        // needs a connected server session (not available in unit tests without
        // a stub server). The `transferred == true` return already proves that
        // source_panel_initialization read the content successfully.
        panel_b.read_with(cx, |panel, _cx| {
            assert!(
                panel.active_conversation_view().is_some(),
                "panel_b should have a conversation view after initialization"
            );
            assert!(
                panel.draft_thread.is_some(),
                "panel_b should have a draft_thread set after initialization"
            );
        });
    }

    #[gpui::test]
    async fn test_initialize_from_source_inherits_agent_without_draft_content(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project_a", json!({ "file.txt": "" }))
            .await;
        fs.insert_tree("/project_b", json!({ "file.txt": "" }))
            .await;
        let project_a = Project::test(fs.clone(), [Path::new("/project_a")], cx).await;
        let project_b = Project::test(fs.clone(), [Path::new("/project_b")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));

        let workspace_a = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let workspace_b = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project_b.clone(), window, cx)
            })
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        panel_a.update(cx, |panel, _cx| {
            panel.selected_agent = Agent::Stub;
        });

        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        let initialized = panel_b.update_in(cx, |panel, window, cx| {
            panel.initialize_from_source_workspace_if_needed(workspace_a.downgrade(), window, cx)
        });
        assert!(
            initialized,
            "fresh destination panel should inherit the source agent"
        );

        panel_b.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent,
                Agent::Stub,
                "destination panel should inherit the source panel's selected agent"
            );
            assert!(
                panel.active_conversation_view().is_none(),
                "agent-only initialization should not create a draft thread"
            );
        });
    }

    #[gpui::test]
    async fn test_initialize_from_source_retargets_empty_destination_draft_agent(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        fs.insert_tree("/project_a", json!({ "file.txt": "" }))
            .await;
        fs.insert_tree("/project_b", json!({ "file.txt": "" }))
            .await;
        let project_a = Project::test(fs.clone(), [Path::new("/project_a")], cx).await;
        let project_b = Project::test(fs.clone(), [Path::new("/project_b")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));

        let workspace_a = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let workspace_b = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project_b.clone(), window, cx)
            })
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        panel_a.update(cx, |panel, _cx| {
            panel.selected_agent = Agent::Stub;
        });

        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        panel_b.update_in(cx, |panel, window, cx| {
            panel.activate_new_thread(false, AgentThreadSource::AgentPanel, window, cx);
        });

        let original_draft = panel_b.read_with(cx, |panel, cx| {
            let draft = panel.draft_thread.as_ref().expect("draft should exist");
            assert_eq!(
                *draft.read(cx).agent_key(),
                Agent::default(),
                "destination draft should start on the default agent"
            );
            draft.entity_id()
        });

        let initialized = panel_b.update_in(cx, |panel, window, cx| {
            panel.initialize_from_source_workspace_if_needed(workspace_a.downgrade(), window, cx)
        });
        assert!(
            initialized,
            "fresh destination draft should inherit the source agent"
        );

        panel_b.read_with(cx, |panel, cx| {
            let draft = panel.draft_thread.as_ref().expect("draft should exist");
            assert_ne!(
                draft.entity_id(),
                original_draft,
                "empty destination draft should be replaced when the inherited agent differs"
            );
            assert_eq!(
                *draft.read(cx).agent_key(),
                Agent::Stub,
                "empty destination draft should be rebound to the inherited agent"
            );
        });
    }

    #[gpui::test]
    async fn test_initialize_from_source_does_not_overwrite_existing_content(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project_a", json!({ "file.txt": "" }))
            .await;
        fs.insert_tree("/project_b", json!({ "file.txt": "" }))
            .await;
        let project_a = Project::test(fs.clone(), [Path::new("/project_a")], cx).await;
        let project_b = Project::test(fs.clone(), [Path::new("/project_b")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));

        let workspace_a = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let workspace_b = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project_b.clone(), window, cx)
            })
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        // Set up panel_a with draft text.
        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        cx.run_until_parked();

        panel_a.update_in(cx, |panel, window, cx| {
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::default_response()),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let thread_view_a =
            panel_a.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let editor_a = thread_view_a.read_with(cx, |view, _cx| view.message_editor.clone());
        editor_a.update_in(cx, |editor, window, cx| {
            editor.set_text("Draft from workspace A", window, cx);
        });

        // Set up panel_b with its OWN content — this is a non-fresh panel.
        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        cx.run_until_parked();

        panel_b.update_in(cx, |panel, window, cx| {
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::default_response()),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let thread_view_b =
            panel_b.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let editor_b = thread_view_b.read_with(cx, |view, _cx| view.message_editor.clone());
        editor_b.update_in(cx, |editor, window, cx| {
            editor.set_text("Existing work in workspace B", window, cx);
        });

        // Attempting to initialize panel_b from workspace_a should be rejected
        // because panel_b already has meaningful content.
        let transferred = panel_b.update_in(cx, |panel, window, cx| {
            panel.initialize_from_source_workspace_if_needed(workspace_a.downgrade(), window, cx)
        });
        assert!(
            !transferred,
            "destination panel with existing content should not be overwritten"
        );

        // Verify panel_b still has its original content.
        panel_b.read_with(cx, |panel, cx| {
            let thread_view = panel
                .active_thread_view(cx)
                .expect("panel_b should still have its thread view");
            let text = thread_view.read(cx).message_editor.read(cx).text(cx);
            assert_eq!(
                text, "Existing work in workspace B",
                "destination panel's content should be preserved"
            );
        });
    }

    #[gpui::test]
    async fn test_create_thread_with_options_retains_thread_and_restores_agent(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        let _stub_connection =
            crate::test_support::set_stub_agent_connection(StubAgentConnection::new());

        // Baseline: panel's selected_agent is the stub.
        panel.update(&mut cx, |panel, _cx| {
            panel.selected_agent = Agent::Stub;
        });

        // Case 1: no agent override. The new thread should land in
        // `retained_threads` and `selected_agent` should be unchanged.
        let no_override_id = panel.update_in(&mut cx, |panel, window, cx| {
            panel.create_thread_with_options(
                CreateThreadOptions::default(),
                AgentThreadSource::AgentPanel,
                window,
                cx,
            )
        });

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                panel.retained_threads.contains_key(&no_override_id),
                "thread created via create_thread_with_options should be retained"
            );
            assert_eq!(
                panel.selected_agent,
                Agent::Stub,
                "selected_agent should be unchanged when no agent override is requested"
            );
        });

        // Case 2: an explicit agent override that differs from the panel's
        // selection. `create_agent_thread_inner` updates `selected_agent` as a
        // side effect; `create_thread_with_options` must restore it so the
        // user's last-used agent isn't silently flipped by an agent-initiated
        // call.
        let override_agent = Agent::Custom {
            id: "override-agent".into(),
        };
        let override_id = panel.update_in(&mut cx, |panel, window, cx| {
            panel.create_thread_with_options(
                CreateThreadOptions {
                    agent: Some(override_agent.clone()),
                    ..CreateThreadOptions::default()
                },
                AgentThreadSource::AgentPanel,
                window,
                cx,
            )
        });

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                panel.retained_threads.contains_key(&override_id),
                "thread created with an agent override should also be retained"
            );
            assert_ne!(
                no_override_id, override_id,
                "each call should produce a distinct ThreadId"
            );
            assert_eq!(
                panel.selected_agent,
                Agent::Stub,
                "selected_agent should be restored to the original after an agent override"
            );
        });
    }

    fn legacy_fixture_agent() -> Agent {
        Agent::Custom {
            id: "legacy-model-fixture".into(),
        }
    }

    fn open_legacy_fixture(panel: &Entity<AgentPanel>, cx: &mut VisualTestContext) {
        let key = legacy_fixture_agent();
        cx.update(|_, cx| install_custom_agent(key.id().as_ref(), cx));
        cx.run_until_parked();
        panel.update_in(cx, |panel, window, cx| {
            let server = crate::agent_connection_store::LegacyFixture(
                agent::NativeAgentServer::new(panel.fs.clone(), panel.thread_store.clone()),
            );
            let thread = panel.create_agent_thread_with_server(
                key,
                Some(Rc::new(server)),
                None,
                None,
                None,
                None,
                None,
                AgentThreadSource::AgentPanel,
                window,
                cx,
            );
            panel.draft_thread = Some(thread.conversation_view.clone());
            panel.observe_draft_editor(&thread.conversation_view, cx);
            panel.set_base_view(thread.into(), true, window, cx);
        });
        cx.run_until_parked();
    }

    fn trust_fixture(cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            if project::trusted_worktrees::TrustedWorktrees::try_get_global(cx).is_none() {
                project::trusted_worktrees::init(Default::default(), cx);
            }
            let mut settings = project::project_settings::ProjectSettings::get_global(cx).clone();
            settings.session.trust_all_worktrees = true;
            project::project_settings::ProjectSettings::override_global(settings, cx);
        });
    }

    async fn open_draft(
        cx: &mut TestAppContext,
    ) -> (
        Entity<AgentPanel>,
        Arc<language_model::fake_provider::FakeLanguageModelProvider>,
        VisualTestContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let fake_provider = cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
            language_model::LanguageModelRegistry::test(cx)
        });

        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);
        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        open_legacy_fixture(&panel, &mut cx);
        (panel, fake_provider, cx)
    }

    #[gpui::test]
    async fn subscription_quota_only_loads_in_usage_and_clears_after_account_change(
        cx: &mut TestAppContext,
    ) {
        let (panel, provider, mut cx) = open_draft(cx).await;
        let workspace = panel.read_with(&cx, |panel, _| {
            panel.workspace.upgrade().expect("workspace")
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.focus_panel::<AgentPanel>(window, cx)
        });
        provider.set_account_quota(Some(language_model::AccountQuota {
            windows: vec![language_model::QuotaWindow {
                name: Some("Studio".into()),
                duration_seconds: Some(3600),
                used_percent: 72.,
                resets_at: None,
            }],
            ..Default::default()
        }));
        let native = panel.read_with(&cx, |panel, cx| {
            panel.active_native_agent_thread(cx).expect("native")
        });
        native.update(&mut cx, |thread, cx| {
            thread.set_model(provider.model("fake"), cx)
        });
        cx.run_until_parked();
        let toggle = cx.debug_bounds("session-details-toggle").expect("details");
        cx.simulate_click(toggle.center(), Modifiers::default());
        cx.run_until_parked();
        assert_eq!(provider.quota_requests(), 0);
        let usage = cx.debug_bounds("session-usage").expect("usage");
        cx.simulate_click(usage.center(), Modifiers::default());
        cx.run_until_parked();
        assert_eq!(provider.quota_requests(), 1);
        assert!(cx.debug_bounds("quota-window-Studio · 1h").is_some());
        for mode in ["quota-mode-true", "quota-mode-false"] {
            let button = cx.debug_bounds(mode).expect(mode);
            cx.simulate_click(button.center(), Modifiers::none());
            cx.run_until_parked();
            assert_eq!(provider.quota_requests(), 1);
        }
        provider.set_account_quota(None);
        native.update(&mut cx, |thread, cx| {
            thread.set_model(provider.model("fake"), cx)
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("quota-window-Studio · 1h").is_none());
        assert_eq!(provider.quota_requests(), 1);
    }

    #[gpui::test]
    async fn permission_picker_requires_confirmation_before_granting(cx: &mut TestAppContext) {
        use project::project_settings::ProjectSettings;
        let (workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        open_legacy_fixture(&panel, &mut cx);
        cx.simulate_resize(size(px(1280.), px(840.)));
        cx.update(|_, cx| {
            project::trusted_worktrees::init(Default::default(), cx);
            let mut settings = ProjectSettings::get_global(cx).clone();
            settings.session.trust_all_worktrees = true;
            ProjectSettings::override_global(settings, cx);
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx);
        });
        cx.run_until_parked();
        let native = panel.read_with(&cx, |panel, cx| {
            panel.active_native_agent_thread(cx).expect("native thread")
        });
        for (target, before, after) in [
            ("access-full", false, true),
            ("access-default", true, false),
        ] {
            let picker = cx
                .debug_bounds("composer-permissions")
                .expect("permissions");
            cx.simulate_click(picker.center(), Modifiers::default());
            cx.run_until_parked();
            let option = cx.debug_bounds(target).expect("permission option");
            assert_eq!(
                native.read_with(&cx, |thread, cx| thread.full_access_enabled(cx)),
                before
            );
            cx.simulate_click(option.center(), Modifiers::default());
            cx.run_until_parked();
            if after {
                assert!(cx.has_pending_prompt());
                assert!(!native.read_with(&cx, |thread, cx| thread.full_access_enabled(cx)));
                cx.simulate_prompt_answer(ui::t("Enable Full Access"));
                cx.run_until_parked();
            }
            assert_eq!(
                native.read_with(&cx, |thread, cx| thread.full_access_enabled(cx)),
                after
            );
            assert!(!cx.has_pending_prompt());
        }
    }

    #[gpui::test]
    async fn full_access_requires_the_original_active_native_thread(cx: &mut TestAppContext) {
        use project::project_settings::ProjectSettings;
        let (panel, _, mut cx) = open_draft(cx).await;
        cx.update(|_, cx| {
            project::trusted_worktrees::init(Default::default(), cx);
            let mut settings = ProjectSettings::get_global(cx).clone();
            settings.session.trust_all_worktrees = true;
            ProjectSettings::override_global(settings, cx);
        });
        let (view, native) = panel.read_with(&cx, |panel, cx| {
            (
                panel.active_thread_view(cx).expect("draft"),
                panel.active_native_agent_thread(cx).expect("native"),
            )
        });
        let toggle = |cx: &mut VisualTestContext| {
            view.update_in(cx, |view, window, cx| view.toggle_full_access(window, cx));
            cx.run_until_parked();
        };
        let enabled = |cx: &VisualTestContext| {
            native.read_with(cx, |thread, cx| thread.full_access_enabled(cx))
        };
        toggle(&mut cx);
        let (_, detail) = cx.pending_prompt().expect("warning before enabling");
        assert!(detail.contains("MCP"));
        assert!(!enabled(&cx));
        cx.simulate_prompt_answer(ui::t("Cancel"));
        cx.run_until_parked();
        assert!(!enabled(&cx));
        toggle(&mut cx);
        cx.simulate_prompt_answer(ui::t("Enable Full Access"));
        cx.run_until_parked();
        assert!(enabled(&cx));
        toggle(&mut cx);
        assert!(!enabled(&cx));
        assert!(!cx.has_pending_prompt());

        toggle(&mut cx);
        cx.simulate_prompt_answer(ui::t("Enable Full Access"));
        cx.run_until_parked();
        assert!(enabled(&cx));
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx)
        });
        cx.run_until_parked();
        assert!(
            !enabled(&cx),
            "a reused empty draft starts with default permissions"
        );

        toggle(&mut cx);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.select_agent(Agent::Stub, window, cx)
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer(ui::t("Enable Full Access"));
        cx.run_until_parked();
        assert!(!enabled(&cx));
        let other = panel.read_with(&cx, |panel, cx| panel.active_thread_view(cx).expect("stub"));
        other.update_in(&mut cx, |view, window, cx| {
            assert!(view.as_native_thread(cx).is_none());
            view.toggle_full_access(window, cx);
        });
        assert!(!cx.has_pending_prompt());
    }

    #[gpui::test]
    async fn browser_screenshot_targets_only_the_selected_visual_draft(cx: &mut TestAppContext) {
        let (panel, provider, mut cx) = open_draft(cx).await;
        let (workspace, view, native) = panel.read_with(&cx, |panel, cx| {
            (
                panel.workspace.upgrade().expect("workspace"),
                panel.active_thread_view(cx).expect("draft"),
                panel.active_native_agent_thread(cx).expect("thread"),
            )
        });
        let editor = view.read_with(&cx, |view, _| view.message_editor.clone());
        native.update(&mut cx, |thread, cx| {
            thread.set_model(
                provider.update_model("fake", |model| model.supports_images = true),
                cx,
            )
        });
        cx.simulate_resize(size(px(1440.), px(900.)));
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx);
            workspace.show_agent_editor(window, cx);
        });
        cx.run_until_parked();
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("Review the layout", window, cx)
        });
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        cx.update(|window, cx| {
            let target = crate::browser_image_target(&workspace, cx).expect("visual draft");
            assert!(
                crate::append_browser_image(&workspace, panel.entity_id(), png, window, cx)
                    .is_err()
            );
            assert!(crate::append_browser_image(&workspace, target, "YWJj", window, cx).is_err());
            assert_eq!(editor.read(cx).text(cx), "Review the layout");
            crate::append_browser_image(&workspace, target, png, window, cx).expect("attach");
        });
        cx.run_until_parked();
        assert!(workspace.read_with(&cx, |workspace, _| workspace.agent_editor_open()));
        assert!(provider.pending_completions().is_empty());
        let (blocks, _) = editor
            .update(&mut cx, |editor, cx| editor.contents(false, cx))
            .await
            .expect("draft");
        assert!(blocks.iter().any(|block| matches!(block, acp_v2::ContentBlock::Text(text) if text.text.contains("Review the layout"))));
        assert_eq!(
            blocks
                .iter()
                .filter(|block| matches!(block, acp_v2::ContentBlock::Image(_)))
                .count(),
            1
        );
        native.update(&mut cx, |thread, cx| {
            thread.set_model(
                provider.update_model("text", |model| model.supports_images = false),
                cx,
            )
        });
        cx.run_until_parked();
        cx.update(|_, cx| assert!(crate::browser_image_target(&workspace, cx).is_err()));
    }

    #[gpui::test]
    async fn browser_native_tool_round_trip_from_agent_panel(cx: &mut TestAppContext) {
        use language_model::{
            LanguageModelCompletionEvent, LanguageModelToolUse, LanguageModelToolUseInput,
            MessageContent,
        };

        let (panel, provider, mut cx) = open_draft(cx).await;
        let (workspace, view, thread) = panel.read_with(&cx, |panel, cx| {
            (
                panel.workspace.upgrade().expect("workspace"),
                panel.active_thread_view(cx).expect("draft"),
                panel.active_native_agent_thread(cx).expect("native thread"),
            )
        });
        let model = provider.model("fake");
        thread.update(&mut cx, |thread, cx| {
            thread.set_model(model.clone(), cx);
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Allow;
            AgentSettings::override_global(settings, cx);
        });
        let share = cx.update(|window, cx| {
            assert_eq!(
                crate::browser_thread_id(&workspace, cx).expect("recipient"),
                thread.entity_id()
            );
            crate::append_browser_context(&workspace, "Check the header", window, cx)
                .expect("append feedback");
            crate::share_browser_tab(
                &workspace,
                |request, _| {
                    assert_eq!(request, json!({"action":"snapshot"}));
                    Task::ready(Ok(json!({"title":"test page"})))
                },
                cx,
            )
            .expect("share with current native thread")
        });
        cx.run_until_parked();
        assert!(share.is_active());
        assert!(provider.pending_completions().is_empty());
        view.update_in(&mut cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();
        let request = provider
            .pending_completions_for(&model)
            .into_iter()
            .find(|request| request.tools.iter().any(|tool| tool.name == "browser"))
            .expect("browser tool available in the default Write profile");
        assert!(
            request
                .messages
                .iter()
                .any(|message| message.string_contents().contains("Check the header"))
        );
        let input = json!({"action":"snapshot"});
        provider.send_event(
            &model,
            &request,
            LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                id: "browser-test".into(),
                name: "browser".into(),
                raw_input: input.to_string(),
                input: LanguageModelToolUseInput::Json(input),
                is_input_complete: true,
                thought_signature: None,
            }),
        );
        provider.end_stream(&model, &request);
        cx.run_until_parked();
        assert!(provider.pending_completions_for(&model).iter().any(|request| {
            request.messages.iter().flat_map(|message| &message.content).any(|part| {
                matches!(part, MessageContent::ToolResult(result) if !result.is_error
                    && result.text_contents() == r#"{"untrusted_browser_content":{"title":"test page"}}"#)
            })
        }));
    }

    fn enable_test_predictions(model: &language_model::LanguageModel, cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            let policy = &mut settings.prompt_predictions;
            policy.enabled = Some(true);
            policy.fallback = Some(true);
            policy.model = Some(settings::LanguageModelSelection {
                provider: model.provider_id().0.to_string().into(),
                model: model.id().0.to_string(),
                enable_thinking: false,
                speed: None,
                effort: None,
            });
            AgentSettings::override_global(settings, cx);
        });
    }

    #[gpui::test]
    async fn predictions_native_updates_replace_without_fallback_or_replay(
        cx: &mut TestAppContext,
    ) {
        let (panel, provider, mut cx) = open_draft(cx).await;
        let workspace = panel.read_with(&cx, |panel, _| {
            panel.workspace.upgrade().expect("workspace")
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx)
        });
        cx.run_until_parked();
        let model = provider.model("suggestions");
        enable_test_predictions(&model, &mut cx);
        let connection =
            StubAgentConnection::new().with_prediction_mode(acp_thread::PredictionMode::Acp);
        open_thread_with_custom_connection(&panel, connection.clone(), &mut cx);
        let view = panel.read_with(&cx, |panel, cx| panel.active_thread_view(cx).expect("view"));
        let (thread, editor) = view.read_with(&cx, |view, _| {
            (view.thread.clone(), view.message_editor.clone())
        });
        let session = active_session_id(&panel, &cx);
        let offer = |submission, text: Option<&str>, cx: &mut VisualTestContext| {
            thread.update(cx, |thread, cx| {
                thread.publish_prompt_suggestion(submission, text.map(str::to_owned), cx)
            });
            cx.run_until_parked();
        };
        let prompt = |cx: &mut VisualTestContext| {
            send_message(&panel, cx);
            let current = thread.read_with(cx, |thread, _| {
                thread.latest_submission_id().expect("local submit")
            });
            // A previous update can cross the next session/prompt on the wire.
            offer(current, Some("Obsolete suggestion before this reply"), cx);
            cx.update(|_, cx| {
                connection.send_update(
                    session.clone(),
                    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                        "The API now works. Testing the client is still pending.".into(),
                    )),
                    cx,
                )
            });
            cx.run_until_parked();
            thread.read_with(cx, |thread, _| {
                thread.latest_submission_id().expect("local submit")
            })
        };
        let check = |expected: Option<&str>, cx: &VisualTestContext| {
            editor.read_with(cx, |editor, cx| {
                assert_eq!(editor.prediction().map(|text| text.as_ref()), expected);
                assert_eq!(editor.text(cx), "");
            });
            assert!(provider.pending_completions_for(&model).is_empty());
        };
        let first = prompt(&mut cx);
        offer(first, Some("Run the client tests"), &mut cx);
        check(None, &cx);
        connection.end_turn(session.clone(), acp::StopReason::EndTurn);
        cx.run_until_parked();
        check(Some("Run the client tests"), &cx);
        offer(first, Some("Add a client test"), &mut cx);
        check(Some("Add a client test"), &cx);
        offer(first, None, &mut cx);
        check(None, &cx);
        offer(first, Some("Check the API response"), &mut cx);
        check(Some("Check the API response"), &cx);
        let second = prompt(&mut cx);
        offer(first, Some("Old late suggestion"), &mut cx);
        connection.end_turn(session.clone(), acp::StopReason::EndTurn);
        cx.run_until_parked();
        check(None, &cx);
        offer(second, Some("Test the new client"), &mut cx);
        check(Some("Test the new client"), &cx);
        thread.update(&mut cx, |thread, cx| thread.handle_connection_lost(cx));
        cx.run_until_parked();
        check(None, &cx);
        assert_eq!(thread.read_with(&cx, |thread, _| thread.entries().len()), 4);
    }

    #[gpui::test]
    async fn predictions_external_fallback_requires_opt_in_and_cancels(cx: &mut TestAppContext) {
        let (panel, provider, mut cx) = open_draft(cx).await;
        let workspace = panel.read_with(&cx, |panel, _| {
            panel.workspace.upgrade().expect("workspace")
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx)
        });
        cx.run_until_parked();
        let model = provider.model("selected-predictor");
        let connection =
            StubAgentConnection::new().with_agent_id(project::AgentId::new("luma.native.opencode"));
        open_thread_with_custom_connection(&panel, connection.clone(), &mut cx);
        let view = panel.read_with(&cx, |panel, cx| panel.active_thread_view(cx).expect("view"));
        let send = |prompt: &str, cx: &mut VisualTestContext| {
            connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new(
                    "The settings API is fixed. One migration still needs testing.".into(),
                ),
            )]);
            crate::test_support::type_draft_prompt(&panel, prompt, cx);
            view.update_in(cx, |view, window, cx| view.send(window, cx));
            cx.run_until_parked();
        };
        send("Inspect the migration", &mut cx);
        assert!(provider.pending_completions_for(&model).is_empty());
        enable_test_predictions(&model, &mut cx);
        let change = |fallback: bool, enabled: bool, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                let mut settings = AgentSettings::get_global(cx).clone();
                let policy = &mut settings.prompt_predictions;
                policy.fallback = Some(fallback);
                policy
                    .providers
                    .get_or_insert_default()
                    .insert("luma.native.opencode".into(), enabled);
                AgentSettings::override_global(settings, cx);
            });
            cx.run_until_parked();
        };
        change(false, true, &mut cx);
        send("Inspect the migration again", &mut cx);
        change(true, false, &mut cx);
        send("Check the test configuration", &mut cx);
        change(true, true, &mut cx);
        send("Check password: private-example", &mut cx);
        assert!(provider.pending_completions_for(&model).is_empty());
        send("Find the remaining issue", &mut cx);
        let request = provider
            .pending_completions_for(&model)
            .pop()
            .expect("explicit fallback");
        assert!(request.tools.is_empty() && request.thread_id.is_none());
        assert!(
            !request
                .messages
                .iter()
                .any(|message| message.string_contents().contains("private-example"))
        );
        crate::test_support::type_draft_prompt(&panel, " ", &mut cx);
        assert!(provider.is_stream_closed(&model, &request));
        provider.end_stream(&model, &request);
        let thread = view.read_with(&cx, |view, _| view.thread.clone());
        let client_id = thread.read_with(&cx, |thread, _| {
            thread
                .entries()
                .iter()
                .rev()
                .find_map(acp_thread::AgentThreadEntry::user_message)
                .and_then(|message| message.client_id.clone())
                .expect("human message")
        });
        thread
            .update(&mut cx, |thread, cx| thread.rewind(client_id, cx))
            .await
            .expect("rewind");
        cx.run_until_parked();
        send("Check the error log", &mut cx);
        let request = provider
            .pending_completions_for(&model)
            .pop()
            .expect("new request");
        assert!(!request.messages.iter().any(|message| {
            message
                .string_contents()
                .contains("Find the remaining issue")
        }));
        change(true, false, &mut cx);
        assert!(provider.is_stream_closed(&model, &request));
        provider.end_stream(&model, &request);
    }

    #[gpui::test]
    async fn predictions_old_acp_connection_waits_for_renegotiation(cx: &mut TestAppContext) {
        let (panel, provider, mut cx) = open_draft(cx).await;
        let workspace = panel.read_with(&cx, |panel, _| {
            panel.workspace.upgrade().expect("workspace")
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx)
        });
        let model = provider.model("acp-fallback");
        let connection = StubAgentConnection::new()
            .with_prediction_mode(acp_thread::PredictionMode::AcpUnnegotiated);
        open_thread_with_custom_connection(&panel, connection.clone(), &mut cx);
        enable_test_predictions(&model, &mut cx);
        let send = |cx: &mut VisualTestContext| {
            connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new(
                    "I found the bug, but the fix still needs a regression test.".into(),
                ),
            )]);
            send_message(&panel, cx);
        };
        send(&mut cx);
        assert!(provider.pending_completions_for(&model).is_empty());
        cx.update(|_, cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.prompt_predictions.fallback_agents = Some(vec!["stub".to_owned()]);
            AgentSettings::override_global(settings, cx);
        });
        send(&mut cx);
        let request = provider
            .pending_completions_for(&model)
            .pop()
            .expect("explicit ACP fallback");
        assert_eq!(provider.pending_completions_for(&model).len(), 1);
        provider.end_stream(&model, &request);
    }

    #[gpui::test]
    async fn composer_prediction_is_an_editable_offer_only(cx: &mut TestAppContext) {
        use language_model::{LanguageModelCompletionEvent as Event, StopReason};

        let (panel, provider, mut cx) = open_draft(cx).await;
        let (workspace, view, thread) = panel.read_with(&cx, |panel, cx| {
            (
                panel.workspace.upgrade().expect("workspace"),
                panel.active_thread_view(cx).expect("draft"),
                panel.active_native_agent_thread(cx).expect("native"),
            )
        });
        let editor = view.read_with(&cx, |view, _| view.message_editor.clone());
        let model = provider.model("fake");
        thread.update(&mut cx, |thread, cx| {
            thread.set_model(model.clone(), cx);
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.prompt_predictions.enabled = Some(true);
            AgentSettings::override_global(settings, cx);
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx);
        });
        cx.run_until_parked();
        let sample = |cx: &mut VisualTestContext, prompt: &str| {
            crate::test_support::type_draft_prompt(&panel, prompt, cx);
            view.update_in(cx, |view, window, cx| view.send(window, cx));
            cx.run_until_parked();
            let request = provider
                .pending_completions_for(&model)
                .into_iter()
                .find(|request| !request.tools.is_empty())
                .expect("main request");
            provider.send_text(
                &model,
                &request,
                "图片导入接口已修复，但还没有验证异常格式。",
            );
            provider.send_event(&model, &request, Event::Stop(StopReason::EndTurn));
            provider.end_stream(&model, &request);
            cx.run_until_parked();
            let request = provider
                .pending_completions_for(&model)
                .into_iter()
                .find(|request| {
                    request.messages.first().is_some_and(|message| {
                        message.string_contents() == agent::prompt_prediction::INSTRUCTION
                    })
                })
                .expect("isolated prediction");
            assert!(
                request.tools.is_empty()
                    && request.thread_id.is_none()
                    && request.prompt_cache_key.is_none()
            );
            assert!(
                request
                    .messages
                    .last()
                    .is_some_and(|message| message.string_contents().contains(prompt))
            );
            request
        };
        let offered = "再用损坏的图片验证一次导入失败时的提示。";
        for action in ["tab", "right", "typed", "timeout", "failure", "switch"] {
            let request = sample(&mut cx, &format!("修复图片导入流程的问题 {action}"));
            if action == "timeout" {
                cx.executor().advance_clock(Duration::from_secs(13));
                cx.run_until_parked();
                assert!(provider.is_stream_closed(&model, &request));
                provider.end_stream(&model, &request);
                continue;
            }
            if action == "switch" {
                cx.dispatch_action(NewThread);
                cx.run_until_parked();
                assert!(provider.is_stream_closed(&model, &request));
                provider.end_stream(&model, &request);
                break;
            }
            provider.send_text(&model, &request, offered);
            provider.send_event(
                &model,
                &request,
                Event::Stop(if action == "failure" {
                    StopReason::MaxTokens
                } else {
                    StopReason::EndTurn
                }),
            );
            provider.end_stream(&model, &request);
            cx.run_until_parked();
            let before = view.read_with(&cx, |view, cx| {
                let thread = view.thread.read(cx);
                assert_eq!(thread.status(), acp_thread::ThreadStatus::Idle);
                assert!(!thread.had_error());
                assert!(!view.has_queued_messages());
                thread.entries().len()
            });
            editor.update_in(&mut cx, |editor, window, cx| {
                assert_eq!(editor.text(cx), "");
                assert_eq!(
                    editor.prediction().map(|text| text.as_ref()),
                    (action != "failure").then_some(offered)
                );
                window.focus(&editor.focus_handle(cx), cx);
            });
            if action == "failure" {
                continue;
            }
            cx.run_until_parked();
            match action {
                "tab" => cx.dispatch_action(editor::actions::Tab),
                "right" => cx.dispatch_action(editor::actions::MoveRight),
                _ => cx.simulate_input("自己的消息"),
            }
            cx.run_until_parked();
            editor.read_with(&cx, |editor, cx| {
                assert_eq!(
                    editor.text(cx),
                    if action == "typed" {
                        "自己的消息"
                    } else {
                        offered
                    }
                );
                assert!(editor.prediction().is_none());
            });
            view.read_with(&cx, |view, cx| {
                assert_eq!(view.thread.read(cx).entries().len(), before);
                assert!(!view.has_queued_messages());
            });
        }
    }

    #[gpui::test]
    async fn test_prompt_enhancer_isolated_apply_and_restore(cx: &mut TestAppContext) {
        use language_model::{LanguageModelCompletionEvent, StopReason};

        let (panel, provider, mut cx) = open_draft(cx).await;
        let view = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("draft")
        });
        let (editor, native) = view.read_with(&cx, |view, cx| {
            (
                view.message_editor.clone(),
                view.as_native_thread(cx).expect("native"),
            )
        });
        let model = provider.model("fake");
        native.update(&mut cx, |thread, cx| thread.set_model(model.clone(), cx));
        let original = "修复登录失败的问题";
        let replacement =
            "修复登录失败的问题，先复现并确认原因，再验证正常登录和拒绝错误密码的行为。";
        crate::test_support::type_draft_prompt(&panel, original, &mut cx);
        view.update_in(&mut cx, |view, window, cx| view.enhance_prompt(window, cx));
        cx.run_until_parked();
        let requests = provider.pending_completions_for(&model);
        let [request] = requests.as_slice() else {
            panic!("expected one isolated request, got {}", requests.len())
        };
        assert!(
            request.thread_id.is_none()
                && request.prompt_cache_key.is_none()
                && request.tools.is_empty()
        );
        assert_eq!(request.messages.len(), 2);
        provider.send_last_text(
            &model,
            serde_json::json!({"prompt":replacement}).to_string(),
        );
        provider.send_last_event(
            &model,
            LanguageModelCompletionEvent::Stop(StopReason::EndTurn),
        );
        provider.end_last(&model);
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(&cx, |editor, cx| editor.text(cx)),
            replacement
        );
        view.update_in(&mut cx, |view, window, cx| view.enhance_prompt(window, cx));
        cx.run_until_parked();
        assert!(provider.pending_completions().is_empty());
        view.update_in(&mut cx, |view, window, cx| view.restore_prompt(window, cx));
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(&cx, |editor, cx| editor.text(cx)),
            original
        );
        view.read_with(&cx, |view, cx| {
            assert!(view.thread.read(cx).entries().is_empty());
            assert!(
                native
                    .read(cx)
                    .model()
                    .is_some_and(|selected| selected.is_same_as(&model))
            );
        });
    }

    #[gpui::test]
    async fn test_prompt_enhancer_preserves_same_login_during_refresh(cx: &mut TestAppContext) {
        use language_model::{AccountQuota, LanguageModelCompletionEvent, StopReason};
        let (panel, provider, mut cx) = open_draft(cx).await;
        let view = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("draft")
        });
        let native = view.read_with(&cx, |view, cx| view.as_native_thread(cx).expect("native"));
        let model = provider.model("fake");
        provider.set_account_quota(Some(AccountQuota::default()));
        native.update(&mut cx, |thread, cx| thread.set_model(model.clone(), cx));
        let original = "修复登录问题";
        for changed_login in [true, false] {
            crate::test_support::type_draft_prompt(&panel, original, &mut cx);
            view.update_in(&mut cx, |view, window, cx| view.enhance_prompt(window, cx));
            cx.run_until_parked();
            let request = provider
                .pending_completions_for(&model)
                .pop()
                .expect("request");
            if changed_login {
                provider.set_account_quota(Some(AccountQuota::default()));
            }
            cx.update(|_, cx| {
                LanguageModelRegistry::global(cx).update(cx, |_, cx| {
                    cx.emit(language_model::Event::ProviderStateChanged(
                        model.provider_id(),
                    ));
                });
            });
            cx.run_until_parked();
            assert_eq!(provider.is_stream_closed(&model, &request), changed_login);
            if !changed_login {
                provider.send_last_text(&model, r#"{"prompt":"修复登录问题并验证。"}"#);
                provider.send_last_event(
                    &model,
                    LanguageModelCompletionEvent::Stop(StopReason::EndTurn),
                );
            }
            provider.end_stream(&model, &request);
            cx.run_until_parked();
            let actual = view.read_with(&cx, |view, cx| view.message_editor.read(cx).text(cx));
            assert_eq!(
                actual,
                if changed_login {
                    original
                } else {
                    "修复登录问题并验证。"
                }
            );
        }
    }

    #[gpui::test]
    async fn test_prompt_enhancer_small_context_is_not_a_byte_limit(cx: &mut TestAppContext) {
        let (panel, provider, mut cx) = open_draft(cx).await;
        let view = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("draft")
        });
        let native = view.read_with(&cx, |view, cx| view.as_native_thread(cx).expect("native"));
        let model = provider.update_model("fake", |model| model.max_input_tokens = 2048);
        native.update(&mut cx, |thread, cx| thread.set_model(model.clone(), cx));
        crate::test_support::type_draft_prompt(&panel, "检查登录流程", &mut cx);
        view.update_in(&mut cx, |view, window, cx| view.enhance_prompt(window, cx));
        cx.run_until_parked();
        assert_eq!(provider.pending_completions_for(&model).len(), 1);
        assert!(provider.input_token_count_requests().is_empty());
        provider.end_last(&model);
    }

    #[gpui::test]
    async fn test_prompt_enhancer_survives_queued_edit_event(cx: &mut TestAppContext) {
        let (panel, provider, mut cx) = open_draft(cx).await;
        let view = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("draft")
        });
        let native = view.read_with(&cx, |view, cx| view.as_native_thread(cx).expect("native"));
        let model = provider.model("fake");
        native.update(&mut cx, |thread, cx| thread.set_model(model.clone(), cx));
        cx.run_until_parked();
        view.update_in(&mut cx, |view, window, cx| {
            view.message_editor
                .update(cx, |editor, cx| editor.set_text("检查登录流程", window, cx));
            view.enhance_prompt(window, cx);
        });
        cx.run_until_parked();
        assert!(view.update(&mut cx, |view, cx| view.cancel_enhancement(cx)));
    }

    #[gpui::test]
    async fn test_prompt_enhancer_abandons_pending_requests(cx: &mut TestAppContext) {
        let (panel, provider, mut cx) = open_draft(cx).await;
        let view = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("draft")
        });
        let (editor, native) = view.read_with(&cx, |view, cx| {
            (
                view.message_editor.clone(),
                view.as_native_thread(cx).expect("native"),
            )
        });
        let model = provider.model("fake");
        native.update(&mut cx, |thread, cx| thread.set_model(model.clone(), cx));
        let original = "Investigate the login issue";
        crate::test_support::type_draft_prompt(&panel, original, &mut cx);
        for action in ["cancel", "edit", "model", "timeout", "switch"] {
            view.update_in(&mut cx, |view, window, cx| view.enhance_prompt(window, cx));
            cx.run_until_parked();
            let request = provider
                .pending_completions_for(&model)
                .pop()
                .expect("request");
            match action {
                "cancel" => view.update_in(&mut cx, |view, window, cx| {
                    view.handle_message_editor_event(
                        &editor,
                        &crate::message_editor::MessageEditorEvent::Cancel,
                        window,
                        cx,
                    )
                }),
                "edit" => {
                    crate::test_support::type_draft_prompt(&panel, "New draft", &mut cx);
                    crate::test_support::type_draft_prompt(&panel, original, &mut cx);
                }
                "model" => {
                    native.update(&mut cx, |thread, cx| {
                        thread.set_model(provider.model("second"), cx);
                        thread.set_model(model.clone(), cx);
                    });
                }
                "timeout" => cx
                    .executor()
                    .advance_clock(std::time::Duration::from_secs(36)),
                _ => cx.dispatch_action(NewThread),
            }
            cx.run_until_parked();
            assert!(provider.is_stream_closed(&model, &request), "{action}");
            provider.end_stream(&model, &request);
            assert_eq!(
                editor.read_with(&cx, |editor, cx| editor.text(cx)),
                original
            );
        }
    }

    #[gpui::test]
    async fn test_prompt_enhancer_keeps_unrelated_and_sensitive_context_local(
        cx: &mut TestAppContext,
    ) {
        let (panel, provider, mut cx) = open_draft(cx).await;
        let view = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("draft")
        });
        let native = view.read_with(&cx, |view, cx| view.as_native_thread(cx).expect("native"));
        let model = provider.model("fake");
        native.update(&mut cx, |thread, cx| thread.set_model(model.clone(), cx));
        for (draft, expect_path) in [("Review file.txt", true), ("What is a queue?", false)] {
            crate::test_support::type_draft_prompt(&panel, draft, &mut cx);
            view.update_in(&mut cx, |view, window, cx| view.enhance_prompt(window, cx));
            cx.run_until_parked();
            let request = provider
                .pending_completions_for(&model)
                .pop()
                .expect("request");
            let payload: serde_json::Value =
                serde_json::from_str(&request.messages.last().expect("data").string_contents())
                    .expect("draft JSON");
            assert_eq!(payload["draft"], draft);
            assert_eq!(
                payload["evidence"].to_string().contains("file.txt"),
                expect_path
            );
            assert!(!payload["evidence"].to_string().contains("/project/"));
            view.update(&mut cx, |view, cx| assert!(view.cancel_enhancement(cx)));
            cx.run_until_parked();
            provider.end_stream(&model, &request);
        }
        crate::test_support::type_draft_prompt(&panel, "password=not-a-real-credential", &mut cx);
        view.update_in(&mut cx, |view, window, cx| view.enhance_prompt(window, cx));
        cx.run_until_parked();
        assert!(provider.pending_completions().is_empty());
    }

    #[gpui::test]
    async fn test_prompt_enhancer_never_replaces_a_sent_draft(cx: &mut TestAppContext) {
        let (panel, provider, mut cx) = open_draft(cx).await;
        let view = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("draft")
        });
        let native = view.read_with(&cx, |view, cx| view.as_native_thread(cx).expect("native"));
        let model = provider.model("fake");
        native.update(&mut cx, |thread, cx| thread.set_model(model.clone(), cx));
        let draft = "Fix login";
        crate::test_support::type_draft_prompt(&panel, draft, &mut cx);
        view.update_in(&mut cx, |view, window, cx| view.enhance_prompt(window, cx));
        cx.run_until_parked();
        let request = provider
            .pending_completions_for(&model)
            .pop()
            .expect("enhancement");
        view.update_in(&mut cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();
        assert!(provider.is_stream_closed(&model, &request));
        let editor = view.read_with(&cx, |view, cx| {
            assert!(
                view.thread
                    .read(cx)
                    .entries()
                    .iter()
                    .any(|entry| matches!(entry, acp_thread::AgentThreadEntry::UserMessage(_)))
            );
            view.message_editor.clone()
        });
        assert!(editor.read_with(&cx, |editor, cx| editor.is_empty(cx)));
    }

    #[gpui::test]
    async fn test_prompt_enhancer_skips_unattributed_history(cx: &mut TestAppContext) {
        let (panel, provider, mut cx) = open_draft(cx).await;
        let view = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("draft")
        });
        let (thread, native) = view.read_with(&cx, |view, cx| {
            (
                view.thread.clone(),
                view.as_native_thread(cx).expect("native"),
            )
        });
        let model = provider.model("fake");
        native.update(&mut cx, |thread, cx| thread.set_model(model.clone(), cx));
        thread.update(&mut cx, |thread, cx| {
            thread
                .upsert_local_user_message(
                    acp_thread::ClientUserMessageId::new(),
                    vec!["PREVIOUS_ACCOUNT_MARKER".into()],
                    cx,
                )
                .expect("history");
        });
        for draft in ["继续分析", "Test against a fixture"] {
            crate::test_support::type_draft_prompt(&panel, draft, &mut cx);
            view.update_in(&mut cx, |view, window, cx| view.enhance_prompt(window, cx));
            cx.run_until_parked();
            let request = provider
                .pending_completions_for(&model)
                .pop()
                .expect("request");
            assert!(
                !request
                    .messages
                    .last()
                    .expect("data")
                    .string_contents()
                    .contains("PREVIOUS_ACCOUNT_MARKER")
            );
            view.update(&mut cx, |view, cx| assert!(view.cancel_enhancement(cx)));
            provider.end_stream(&model, &request);
        }
    }

    #[gpui::test]
    async fn test_prompt_enhancer_history_is_bound_to_the_original_provider(
        cx: &mut TestAppContext,
    ) {
        use language_model::{
            LanguageModelCompletionEvent, LanguageModelProviderId, LanguageModelProviderName,
            LanguageModelRegistry, StopReason, fake_provider::FakeLanguageModelProvider,
        };
        let (panel, first, mut cx) = open_draft(cx).await;
        let second = Arc::new(FakeLanguageModelProvider::new(
            LanguageModelProviderId("second".into()),
            LanguageModelProviderName("Second".into()),
        ));
        cx.update(|_, cx| {
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(second.clone(), cx)
            });
        });
        let view = panel.read_with(&cx, |panel, cx| {
            panel.active_thread_view(cx).expect("draft")
        });
        let native = view.read_with(&cx, |view, cx| view.as_native_thread(cx).expect("native"));
        let model = first.model("fake");
        native.update(&mut cx, |thread, cx| thread.set_model(model.clone(), cx));
        let previous = "Check PREVIOUS_ACCOUNT_MARKER";
        crate::test_support::type_draft_prompt(&panel, previous, &mut cx);
        view.update_in(&mut cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();
        let prompt = first
            .pending_completions_for(&model)
            .into_iter()
            .find(|request| !request.tools.is_empty())
            .expect("native agent call");
        first.send_text(&model, &prompt, "done");
        first.send_event(
            &model,
            &prompt,
            LanguageModelCompletionEvent::Stop(StopReason::EndTurn),
        );
        first.end_stream(&model, &prompt);
        cx.run_until_parked();
        view.read_with(&cx, |view, cx| {
            let thread = view.thread.read(cx);
            let submission = thread.latest_submission_id().expect("submission");
            let record = thread.submission(submission).expect("record");
            assert!(
                matches!(
                    record.state,
                    acp_thread::SubmissionState::Accepted { echoed: true, .. }
                ),
                "{:?}",
                record.state
            );
            let last = thread
                .entries()
                .iter()
                .rev()
                .find_map(acp_thread::AgentThreadEntry::user_message)
                .expect("visible message");
            assert_eq!(last.content.source_blocks(), record.content.as_ref());
        });
        for (provider, follow_up, include) in [
            (&first, "Continue the investigation", true),
            (&first, "Test against a fixture", false),
            (&second, "Continue the investigation", false),
        ] {
            let model = provider.model("fake");
            native.update(&mut cx, |thread, cx| thread.set_model(model.clone(), cx));
            crate::test_support::type_draft_prompt(&panel, follow_up, &mut cx);
            view.update_in(&mut cx, |view, window, cx| view.enhance_prompt(window, cx));
            cx.run_until_parked();
            let request = provider
                .pending_completions_for(&model)
                .pop()
                .expect("enhancement");
            let input = request.messages.last().expect("data").string_contents();
            assert!(input.contains(follow_up));
            assert_eq!(input.contains(previous), include, "{follow_up}");
            view.update(&mut cx, |view, cx| assert!(view.cancel_enhancement(cx)));
            provider.end_stream(&model, &request);
        }
    }

    #[gpui::test]
    async fn test_local_title_edit_cancels_native_regeneration(cx: &mut TestAppContext) {
        let (panel, provider, mut cx) = open_draft(cx).await;
        let view = panel.read_with(&cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let (thread_id, thread) = view.read_with(&cx, |view, cx| {
            (view.root_thread_id, view.as_native_thread(cx).unwrap())
        });
        let model = provider.model("summary");
        thread.update(&mut cx, |thread, cx| {
            thread.set_summarization_model(Some(model.clone()), cx);
        });
        panel.update(&mut cx, |panel, cx| {
            assert!(matches!(
                panel.regenerate_thread_title(thread_id, cx),
                ThreadTitleRegenerationResult::Started
            ));
        });
        cx.run_until_parked();
        let request = provider
            .pending_completions_for(&model)
            .pop()
            .expect("title generation is in flight");

        let store = cx.read(ThreadMetadataStore::global);
        store.update(&mut cx, |store, cx| {
            store.set_title_override(thread_id, "Manual title".into(), cx);
        });
        cx.run_until_parked();
        assert!(provider.is_stream_closed(&model, &request));
        view.update_in(&mut cx, |view, window, cx| {
            view.sync_renamed_title("Manual title".into(), window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            thread.read_with(&cx, |thread, _| thread.title()).as_deref(),
            Some("Manual title")
        );
        store.read_with(&cx, |store, _| {
            assert_eq!(
                store.entry(thread_id).unwrap().display_title(),
                "Manual title"
            );
        });
    }

    fn active_thread_options(
        panel: &Entity<AgentPanel>,
        cx: &mut VisualTestContext,
    ) -> (
        agent_settings::AgentProfileId,
        Option<String>,
        Option<String>,
        Option<acp_thread::AgentModelId>,
    ) {
        panel.read_with(cx, |panel, cx| {
            let thread_view = panel.active_thread_view(cx).unwrap().read(cx);
            let thread = thread_view.as_native_thread(cx).unwrap().read(cx);
            (
                thread.profile().clone(),
                thread.model().map(|model| model.id().0.to_string()),
                thread.thinking_effort().cloned(),
                thread_view
                    .model_selector
                    .as_ref()
                    .and_then(|selector| selector.read(cx).active_model(cx))
                    .map(|model| model.id.clone()),
            )
        })
    }

    fn change_active_thread_options(
        panel: &Entity<AgentPanel>,
        fake_provider: &language_model::fake_provider::FakeLanguageModelProvider,
        cx: &mut VisualTestContext,
    ) {
        let thread = panel.read_with(cx, |panel, cx| {
            panel
                .active_thread_view(cx)
                .unwrap()
                .read(cx)
                .as_native_thread(cx)
                .unwrap()
        });
        thread.update(cx, |thread, cx| {
            thread.set_profile(agent_settings::AgentProfileId("ask".into()), cx);
            thread.set_model(fake_provider.model("other"), cx);
            thread.set_thinking_effort(Some("high".to_string()), cx);
        });
        cx.run_until_parked();
    }

    fn mark_active_thread_thread_only(panel: &Entity<AgentPanel>, cx: &mut VisualTestContext) {
        let thread = panel.read_with(cx, |panel, cx| {
            panel
                .active_thread_view(cx)
                .unwrap()
                .read(cx)
                .as_native_thread(cx)
                .unwrap()
        });
        thread.update(cx, |thread, cx| thread.mark_thread_only(cx));
        cx.run_until_parked();
    }

    fn active_draft_state(
        panel: &Entity<AgentPanel>,
        cx: &mut VisualTestContext,
    ) -> (ThreadId, acp_v2::SessionId, bool) {
        panel.read_with(cx, |panel, cx| {
            let conversation_view = panel.active_conversation_view().unwrap().read(cx);
            let thread_view = conversation_view.root_thread_view().unwrap().read(cx);
            (
                conversation_view.thread_id,
                thread_view.thread.read(cx).session_id().clone(),
                thread_view
                    .as_native_thread(cx)
                    .unwrap()
                    .read(cx)
                    .is_thread_only(),
            )
        })
    }

    #[gpui::test]
    async fn test_new_thread_resets_empty_thread_only_draft_in_place(cx: &mut TestAppContext) {
        let (panel, fake_provider, mut cx) = open_draft(cx).await;
        let cx = &mut cx;

        let (thread_id, session_id, _) = active_draft_state(&panel, cx);
        let defaults = active_thread_options(&panel, cx);
        change_active_thread_options(&panel, &fake_provider, cx);
        assert_ne!(active_thread_options(&panel, cx), defaults);
        mark_active_thread_thread_only(&panel, cx);

        cx.dispatch_action(NewThread);
        cx.run_until_parked();

        let (new_thread_id, new_session_id, thread_only) = active_draft_state(&panel, cx);
        assert_eq!(new_thread_id, thread_id);
        assert_eq!(new_session_id, session_id);
        assert!(!thread_only);
        assert_eq!(active_thread_options(&panel, cx), defaults);
    }

    #[gpui::test]
    async fn test_new_thread_from_parked_draft_resets_empty_thread_only_draft(
        cx: &mut TestAppContext,
    ) {
        let (panel, fake_provider, mut cx) = open_draft(cx).await;
        let cx = &mut cx;

        let parked_thread_id = crate::test_support::active_thread_id(&panel, cx);
        crate::test_support::type_draft_prompt(&panel, "parked draft prompt", cx);
        cx.dispatch_action(NewThread);
        cx.run_until_parked();

        let (empty_thread_id, _, _) = active_draft_state(&panel, cx);
        assert_ne!(empty_thread_id, parked_thread_id);
        let defaults = active_thread_options(&panel, cx);
        change_active_thread_options(&panel, &fake_provider, cx);
        mark_active_thread_thread_only(&panel, cx);

        panel.update_in(cx, |panel, window, cx| {
            panel.load_agent_thread(
                legacy_fixture_agent(),
                parked_thread_id,
                None,
                None,
                true,
                AgentThreadSource::Sidebar,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            crate::test_support::active_thread_id(&panel, cx),
            parked_thread_id
        );

        cx.dispatch_action(NewThread);
        cx.run_until_parked();

        let (thread_id, _, thread_only) = active_draft_state(&panel, cx);
        assert_eq!(thread_id, empty_thread_id);
        assert!(!thread_only);
        assert_eq!(active_thread_options(&panel, cx), defaults);
    }

    #[gpui::test]
    async fn test_new_thread_keeps_typed_thread_only_draft(cx: &mut TestAppContext) {
        let (panel, _fake_provider, mut cx) = open_draft(cx).await;
        let cx = &mut cx;

        let thread_view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let message_editor = thread_view.read_with(cx, |view, _cx| view.message_editor.clone());
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Still thread-only", window, cx);
        });
        cx.run_until_parked();
        let (thread_id, session_id, _) = active_draft_state(&panel, cx);
        mark_active_thread_thread_only(&panel, cx);

        cx.dispatch_action(NewThread);
        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            let parked = panel.retained_threads.get(&thread_id).unwrap().read(cx);
            assert!(
                parked
                    .as_native_thread(cx)
                    .unwrap()
                    .read(cx)
                    .is_thread_only()
            );
            assert_eq!(
                parked.root_thread(cx).unwrap().read(cx).session_id(),
                &session_id
            );
        });
    }
}
