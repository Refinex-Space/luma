mod symbols;
pub(crate) use symbols::{SymbolMatch, search_symbols};

use std::cell::RefCell;
use std::cmp::Reverse;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::DEFAULT_THREAD_TITLE;
use crate::thread_metadata_store::ThreadMetadataStore;
use acp_thread::MentionUri;
use agent_client_protocol::v2::schema as acp;
use anyhow::Result;
use editor::{CompletionProvider, Editor, code_context_menus::COMPLETION_MENU_MAX_WIDTH};
use fuzzy::{PathMatch, StringMatch, StringMatchCandidate};
use gpui::{
    App, BackgroundExecutor, Entity, Focusable, Hsla, SharedString, Task, WeakEntity, Window,
};
use language::{Buffer, CodeLabel, CodeLabelBuilder, HighlightId};
use lsp::CompletionContext;
use project::lsp_store::CompletionDocumentation;
use project::{
    Completion, CompletionDisplayOptions, CompletionGroup, CompletionResponse, DiagnosticSummary,
    PathMatchCandidateSet, Project, ProjectPath, WorktreeId,
};

use rope::Point;
use settings::Settings;
use terminal::terminal_settings::TerminalSettings;
use terminal_view::{TerminalView, terminal_panel::TerminalPanel};
use text::{Anchor, ToOffset as _, ToPoint as _};
use ui::IconName;
use ui::prelude::*;
use util::ResultExt as _;
use util::paths::PathStyle;
use util::rel_path::RelPath;
use util::truncate_and_remove_front;
use workspace::Workspace;

use crate::AgentPanel;
use crate::mention_set::MentionSet;
use crate::message_editor::{MessageEditor, MessageEditorEvent, SharedSessionCapabilities};

#[derive(Clone)]
pub(crate) enum AgentContextSelection {
    Editor(Vec<(Entity<Buffer>, Range<text::Anchor>)>),
    Terminal(Vec<String>),
}

#[derive(Clone)]
pub(crate) enum AgentContextSource {
    Editor(WeakEntity<Editor>),
    TerminalView(WeakEntity<TerminalView>),
    TerminalPanel,
}

impl AgentContextSource {
    pub(crate) fn read_selection(
        &self,
        workspace: &Workspace,
        include_current_line: bool,
        cx: &mut App,
    ) -> Option<AgentContextSelection> {
        match self {
            Self::Editor(handle) => {
                let editor = handle.upgrade()?;
                let ranges = editor_selection_ranges(&editor, include_current_line, cx);
                (!ranges.is_empty()).then_some(AgentContextSelection::Editor(ranges))
            }
            Self::TerminalView(handle) => {
                let terminal_view = handle.upgrade()?;
                terminal_view_selection(&terminal_view, cx)
                    .map(|text| AgentContextSelection::Terminal(vec![text]))
            }
            Self::TerminalPanel => {
                let panel = workspace.panel::<TerminalPanel>(cx)?;
                let selections = panel.read(cx).terminal_selections(cx);
                (!selections.is_empty()).then_some(AgentContextSelection::Terminal(selections))
            }
        }
    }

    pub(crate) fn from_focused(workspace: &Workspace, window: &Window, cx: &App) -> Option<Self> {
        if let Some(agent_panel) = workspace.panel::<AgentPanel>(cx)
            && agent_panel.focus_handle(cx).contains_focused(window, cx)
        {
            return None;
        }

        if let Some(active_item) = workspace.active_item(cx) {
            if let Some(editor) = active_item.act_as::<Editor>(cx) {
                if editor.focus_handle(cx).is_focused(window) {
                    return Some(Self::Editor(editor.downgrade()));
                }
            } else if let Some(terminal_view) = active_item.act_as::<TerminalView>(cx)
                && terminal_view.focus_handle(cx).is_focused(window)
            {
                return Some(Self::TerminalView(terminal_view.downgrade()));
            }
        }

        if let Some(panel) = workspace.panel::<TerminalPanel>(cx)
            && panel.focus_handle(cx).contains_focused(window, cx)
        {
            return Some(Self::TerminalPanel);
        }

        None
    }

    pub(crate) fn from_active(workspace: &Workspace, cx: &App) -> Option<Self> {
        if let Some(active_item) = workspace.active_item(cx) {
            if let Some(editor) = active_item.act_as::<Editor>(cx) {
                return Some(Self::Editor(editor.downgrade()));
            } else if let Some(terminal_view) = active_item.act_as::<TerminalView>(cx) {
                return Some(Self::TerminalView(terminal_view.downgrade()));
            }
        }
        if terminal_panel_dock_is_open(workspace, cx) {
            return Some(Self::TerminalPanel);
        }
        None
    }

    pub(crate) fn exists(&self, workspace: &Workspace, cx: &App) -> bool {
        match self {
            Self::Editor(handle) => handle.upgrade().is_some(),
            Self::TerminalView(handle) => handle.upgrade().is_some(),
            Self::TerminalPanel => terminal_panel_dock_is_open(workspace, cx),
        }
    }
}

fn terminal_panel_dock_is_open(workspace: &Workspace, cx: &App) -> bool {
    if workspace.panel::<TerminalPanel>(cx).is_none() {
        return false;
    }
    let position = TerminalSettings::get_global(cx).dock.into();
    workspace.dock_at_position(position).read(cx).is_open()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptContextEntry {
    Mode(PromptContextType),
    Selection,
}

impl PromptContextEntry {
    pub fn keyword(&self) -> &'static str {
        match self {
            Self::Mode(mode) => mode.keyword(),
            Self::Selection => "selection",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptContextType {
    File,
    Symbol,
    Fetch,
    Thread,
    Skill,
    Diagnostics,
    BranchDiff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptLocalCommand {
    Database,
    Quality,
    Review,
    Test,
    Debug,
    Verify,

    Plan,
    Goal,
    Status,
    Model,
    Profile,
    Context,
    New,
    Search,
    Diff,
    Export,
    Skills,
    Settings,
    ThumbsUp,
    ThumbsDown,
}

impl PromptLocalCommand {
    pub fn menu_label(&self) -> String {
        format!("/{}  {}", self.keyword(), self.label())
    }

    pub fn keyword(&self) -> &'static str {
        match self {
            Self::Database => "database",
            Self::Quality => "quality",
            Self::Review => "review",
            Self::Test => "test",
            Self::Debug => "debug",
            Self::Verify => "verify",
            Self::Plan => "plan",
            Self::Goal => "goal",
            Self::Status => "status",
            Self::Model => "model",
            Self::Profile => "mode",
            Self::Context => "context",
            Self::New => "new",
            Self::Search => "search",
            Self::Diff => "diff",
            Self::Export => "export",
            Self::Skills => "skills",
            Self::Settings => "settings",
            Self::ThumbsUp => "helpful",
            Self::ThumbsDown => "not-helpful",
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            Self::Database => ui::t("Database"),
            Self::Quality => ui::t("Code Quality"),
            Self::Review => ui::t("Review workspace"),
            Self::Test => ui::t("Task results"),
            Self::Debug => ui::t("Debug context"),
            Self::Verify => ui::t("Browser check"),
            Self::Plan => ui::t("Plan first"),
            Self::Goal => ui::t("Set a goal"),
            Self::Status => ui::t("Session details"),
            Self::Model => ui::t("Select Model"),
            Self::Profile => ui::t("Change Mode"),
            Self::Context => ui::t("Add Context"),
            Self::New => ui::t("New Thread"),
            Self::Search => ui::t("Search Thread"),
            Self::Diff => ui::t("Review Changes"),
            Self::Export => ui::t("Open as Markdown"),
            Self::Skills => ui::t("Skills"),
            Self::Settings => ui::t("Agent Settings"),
            Self::ThumbsUp => ui::t("Positive Feedback"),
            Self::ThumbsDown => ui::t("Negative Feedback"),
        }
    }
    pub fn description(&self) -> &'static str {
        match self {
            Self::Database => {
                ui::t("Open the database panel. Connections stay private until shared.")
            }
            Self::Quality => ui::t("Inspect local findings and recheck a fix."),
            Self::Review => ui::t("Compare changes with the start of this session."),
            Self::Test => ui::t("Inspect completed and running tasks before adding a summary."),
            Self::Debug => ui::t("Inspect the paused frame without sharing variables."),
            Self::Verify => ui::t("Test a local page in an isolated browser."),
            Self::Plan => ui::t("Maintain steps, dependencies and verification notes here."),
            Self::Goal => ui::t("Keep a goal for this session without starting a task."),
            Self::Status => ui::t("Show the executor, model, context and available tools."),
            Self::Model => ui::t("Choose a model for this conversation."),
            Self::Profile => ui::t("Choose a mode offered by the connected agent."),
            Self::Context => ui::t("Attach files, selections or diagnostics."),
            Self::New => ui::t("Start a new conversation."),
            Self::Search => ui::t("Find a message in this conversation."),
            Self::Diff => ui::t("Review changes made in this conversation."),
            Self::Export => ui::t("Open this conversation in a Markdown tab."),
            Self::Skills => ui::t("Manage skills in Luma settings."),
            Self::Settings => ui::t("Manage models, connections and tools."),
            Self::ThumbsUp => ui::t("Mark this response as helpful locally. Nothing is sent."),
            Self::ThumbsDown => ui::t("Add a private note to this response. Nothing is sent."),
        }
    }
    pub fn icon(&self) -> IconName {
        match self {
            Self::Database => IconName::Database,
            Self::Quality => IconName::ToolDiagnostics,
            Self::Review => IconName::FileDiff,
            Self::Test => IconName::ListTodo,
            Self::Debug => IconName::ToolTerminal,
            Self::Verify => IconName::Eye,
            Self::Plan => IconName::ListTodo,
            Self::Goal => IconName::Eye,
            Self::Status => IconName::Info,
            Self::Model => IconName::Sparkle,
            Self::Profile => IconName::Settings,
            Self::Context => IconName::AtSign,
            Self::New => IconName::Plus,
            Self::Search => IconName::MagnifyingGlass,
            Self::Diff => IconName::Diff,
            Self::Export => IconName::FileMarkdown,
            Self::Skills => IconName::Book,
            Self::Settings => IconName::Settings,
            Self::ThumbsUp => IconName::ThumbsUp,
            Self::ThumbsDown => IconName::ThumbsDown,
        }
    }
}

impl TryFrom<&str> for PromptContextType {
    type Error = String;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "file" => Ok(Self::File),
            "symbol" => Ok(Self::Symbol),
            "fetch" => Ok(Self::Fetch),
            "thread" => Ok(Self::Thread),
            "skill" => Ok(Self::Skill),
            "diagnostics" => Ok(Self::Diagnostics),
            "diff" => Ok(Self::BranchDiff),
            _ => Err(format!("Invalid context picker mode: {}", value)),
        }
    }
}

impl PromptContextType {
    pub fn keyword(&self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Symbol => "symbol",
            Self::Fetch => "fetch",
            Self::Thread => "thread",
            Self::Skill => "skill",
            Self::Diagnostics => "diagnostics",
            Self::BranchDiff => "branch diff",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::File => ui::t("Files & Directories"),
            Self::Symbol => ui::t("Symbols"),
            Self::Fetch => ui::t("Fetch"),
            Self::Thread => ui::t("Threads"),
            Self::Skill => ui::t("Skills"),
            Self::Diagnostics => ui::t("Diagnostics"),
            Self::BranchDiff => ui::t("Branch Diff"),
        }
    }

    pub fn icon(&self) -> IconName {
        match self {
            Self::File => IconName::File,
            Self::Symbol => IconName::Code,
            Self::Fetch => IconName::ToolWeb,
            Self::Thread => IconName::Thread,
            Self::Skill => IconName::Sparkle,
            Self::Diagnostics => IconName::Warning,
            Self::BranchDiff => IconName::GitBranch,
        }
    }
}

pub(crate) enum Match {
    File(FileMatch),
    Symbol(SymbolMatch),
    Thread(SessionMatch),
    RecentThread(SessionMatch),
    Fetch(SharedString),
    Skill(AvailableSkill),
    Entry(EntryMatch),
    BranchDiff(BranchDiffMatch),
}

#[derive(Debug, Clone)]
pub struct BranchDiffMatch {
    pub base_ref: SharedString,
}

impl Match {
    pub fn score(&self) -> f64 {
        match self {
            Match::File(file) => file.mat.score,
            Match::Entry(mode) => mode.mat.as_ref().map(|mat| mat.score).unwrap_or(1.),
            Match::Thread(_) => 1.,
            Match::RecentThread(_) => 1.,
            Match::Symbol(_) => 1.,
            Match::Skill(_) => 1.,
            Match::Fetch(_) => 1.,
            Match::BranchDiff(_) => 1.,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionMatch {
    session_id: acp::SessionId,
    title: SharedString,
}

pub struct EntryMatch {
    mat: Option<StringMatch>,
    entry: PromptContextEntry,
}

fn session_title(title: Option<SharedString>) -> SharedString {
    title
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| SharedString::new_static(DEFAULT_THREAD_TITLE))
}

#[derive(Debug, Clone)]
pub struct AvailableSkill {
    pub name: Arc<str>,
    pub description: Arc<str>,
    /// Scope prefix for this skill: empty for global skills, or the
    /// worktree root name for project-local skills.
    pub source: SharedString,
    pub skill_file_path: PathBuf,
    pub warning: Option<SharedString>,
}

fn skill_completion_icon_path(
    skill: &AvailableSkill,
    uri: &MentionUri,
    cx: &mut App,
) -> SharedString {
    if skill.warning.is_some() {
        IconName::Warning.path().into()
    } else {
        uri.icon_path(cx)
    }
}

fn skill_completion_icon_color(skill: &AvailableSkill, cx: &App) -> Option<Hsla> {
    skill.warning.is_some().then(|| cx.theme().status().warning)
}

fn skill_completion_documentation(skill: &AvailableSkill) -> CompletionDocumentation {
    let text = match &skill.warning {
        Some(warning) => warning.clone(),
        None => skill.description.to_string().into(),
    };
    CompletionDocumentation::MultiLinePlainText(text)
}

#[derive(Debug, Clone)]
pub struct AvailableCommand {
    pub name: Arc<str>,
    pub documentation: CompletionDocumentation,
    pub requires_argument: bool,
    /// Source category used to group the command in the slash popup. `None`
    /// means the command came from an external ACP agent.
    pub category: Option<acp_thread::CommandCategory>,
    pub skill: bool,
}

impl AvailableCommand {
    fn category_order(&self) -> u8 {
        match self.category {
            Some(acp_thread::CommandCategory::Native) => 0,
            Some(acp_thread::CommandCategory::Mcp) => 1,
            None => 2,
        }
    }

    /// Completion group key and header label for this command's category.
    fn group(&self) -> CompletionGroup {
        if self.skill {
            return CompletionGroup {
                key: "skills".into(),
                label: Some(ui::t("Skills").into()),
            };
        }
        let (key, label) = match self.category {
            Some(acp_thread::CommandCategory::Native) => ("commands", ui::t("Agent commands")),
            Some(acp_thread::CommandCategory::Mcp) => {
                ("mcp-commands", ui::t("MCP Server Commands"))
            }
            None => ("acp-commands", ui::t("Agent commands")),
        };
        CompletionGroup {
            key: key.into(),
            label: Some(label.into()),
        }
    }
}

#[derive(Debug, Clone)]
enum SlashCompletionCandidate {
    Skill(AvailableSkill),
    Command(AvailableCommand),
    LocalCommand(PromptLocalCommand),
}

impl SlashCompletionCandidate {
    fn name(&self) -> &str {
        match self {
            Self::Skill(skill) => &skill.name,
            Self::Command(command) => &command.name,
            Self::LocalCommand(command) => command.keyword(),
        }
    }
}

/// Stable group identity for a slash completion: skills are one group, commands
/// are grouped by category. This identifies which section header an entry sits
/// under; the order the groups appear in is decided by relevance (see
/// [`group_by_relevance`]).
fn slash_completion_group_key(candidate: &SlashCompletionCandidate) -> u32 {
    match candidate {
        SlashCompletionCandidate::Skill(_)
        | SlashCompletionCandidate::Command(AvailableCommand { skill: true, .. }) => 0,
        SlashCompletionCandidate::Command(command) => 1 + command.category_order() as u32,
        SlashCompletionCandidate::LocalCommand(_) => 4,
    }
}

/// Reorders `items` (which must already be in relevance/score order, best
/// first) so that each group's entries stay contiguous while the groups
/// themselves are ordered by their best-ranked member. The sort is stable, so
/// within a group the original order is preserved.
fn group_by_relevance<T>(items: &mut [T], group_key: impl Fn(&T) -> u32) {
    let mut group_best_rank: collections::HashMap<u32, usize> = collections::HashMap::default();
    for (rank, item) in items.iter().enumerate() {
        group_best_rank.entry(group_key(item)).or_insert(rank);
    }
    items.sort_by_key(|item| group_best_rank[&group_key(item)]);
}

pub(super) struct PromptCompletionProvider {
    message_editor: WeakEntity<MessageEditor>,
    session_capabilities: SharedSessionCapabilities,
    mention_set: Entity<MentionSet>,
    local_commands: RefCell<Vec<PromptLocalCommand>>,
    workspace: WeakEntity<Workspace>,
}

impl PromptCompletionProvider {
    pub(super) fn new(
        message_editor: WeakEntity<MessageEditor>,
        session_capabilities: SharedSessionCapabilities,
        mention_set: Entity<MentionSet>,
        workspace: WeakEntity<Workspace>,
    ) -> Self {
        Self {
            message_editor,
            session_capabilities,
            mention_set,
            local_commands: RefCell::default(),
            workspace,
        }
    }

    pub(super) fn set_local_commands(&self, commands: Vec<PromptLocalCommand>) {
        self.local_commands.replace(commands);
    }

    pub(super) fn has_local_command(&self, keyword: &str) -> bool {
        self.local_commands
            .borrow()
            .iter()
            .any(|command| command.keyword() == keyword)
    }

    pub(super) fn supports_context(&self, mode: PromptContextType, cx: &App) -> bool {
        match mode {
            PromptContextType::File | PromptContextType::Symbol => true,
            PromptContextType::Thread => {
                self.mention_set.read(cx).has_thread_store()
                    && self.session_capabilities.read().supports_embedded_context()
            }
            PromptContextType::Fetch
            | PromptContextType::Skill
            | PromptContextType::Diagnostics
            | PromptContextType::BranchDiff => {
                self.session_capabilities.read().supports_embedded_context()
            }
        }
    }

    fn completion_for_entry(
        entry: PromptContextEntry,
        source_range: Range<Anchor>,
        message_editor: &WeakEntity<MessageEditor>,
        workspace: &Entity<Workspace>,
        cx: &mut App,
    ) -> Option<Completion> {
        match entry {
            PromptContextEntry::Mode(mode) => Some(Completion {
                replace_range: source_range,
                new_text: format!("@{} ", mode.keyword()),
                label: CodeLabel::plain(mode.label().to_string(), None),
                icon_path: Some(mode.icon().path().into()),
                icon_color: None,
                documentation: None,
                source: project::CompletionSource::Custom,
                match_start: None,
                snippet_deduplication_key: None,
                insert_text_mode: None,
                // This ensures that when a user accepts this completion, the
                // completion menu will still be shown after "@category " is
                // inserted
                confirm: Some(Arc::new(|_, _, _| true)),
                group: None,
            }),
            PromptContextEntry::Selection => {
                let selection = workspace.update(cx, |workspace, cx| {
                    AgentContextSource::from_active(workspace, cx)?
                        .read_selection(workspace, false, cx)
                })?;
                Some(MessageEditor::completion_for_selection(
                    message_editor.clone(),
                    source_range,
                    selection,
                ))
            }
        }
    }

    fn completion_for_thread(
        session_id: acp::SessionId,
        title: Option<SharedString>,
        source_range: Range<Anchor>,
        recent: bool,
        message_editor: WeakEntity<MessageEditor>,
        cx: &mut App,
    ) -> Completion {
        let title = session_title(title);
        let uri = MentionUri::Thread {
            id: session_id,
            name: title.to_string(),
        };

        let icon_for_completion = if recent {
            IconName::HistoryRerun.path().into()
        } else {
            uri.icon_path(cx)
        };

        let new_text = format!("{} ", uri.as_link());

        let new_text_len = new_text.len();
        Completion {
            replace_range: source_range.clone(),
            new_text,
            label: CodeLabel::plain(title.to_string(), None),
            documentation: None,
            insert_text_mode: None,
            source: project::CompletionSource::Custom,
            match_start: None,
            snippet_deduplication_key: None,
            icon_path: Some(icon_for_completion),
            icon_color: None,
            confirm: Some(MessageEditor::confirm_completion_callback(
                message_editor,
                title,
                source_range.start,
                new_text_len - 1,
                uri,
            )),
            group: None,
        }
    }

    fn completion_for_skill(
        skill: AvailableSkill,
        source_range: Range<Anchor>,
        message_editor: WeakEntity<MessageEditor>,
        cx: &mut App,
    ) -> Completion {
        let uri = MentionUri::Skill {
            name: skill.name.to_string(),
            source: skill.source.to_string(),
            skill_file_path: skill.skill_file_path.clone(),
        };
        let new_text = format!("{} ", uri.as_link());
        let new_text_len = new_text.len();
        let icon_path = skill_completion_icon_path(&skill, &uri, cx);
        let crease_text: SharedString = uri.name().into();
        let source_highlight_id = cx
            .theme()
            .syntax()
            .highlight_id("variable")
            .map(HighlightId::new);
        let label = build_skill_label(&skill, source_highlight_id);
        Completion {
            replace_range: source_range.clone(),
            new_text,
            label,
            documentation: Some(skill_completion_documentation(&skill)),
            insert_text_mode: None,
            source: project::CompletionSource::Custom,
            match_start: None,
            snippet_deduplication_key: None,
            icon_path: Some(icon_path),
            icon_color: skill_completion_icon_color(&skill, cx),
            confirm: Some(MessageEditor::confirm_completion_callback(
                message_editor,
                crease_text,
                source_range.start,
                new_text_len - 1,
                uri,
            )),
            group: None,
        }
    }

    fn completion_for_path(
        project_path: ProjectPath,
        path_prefix: &RelPath,
        is_recent: bool,
        is_directory: bool,
        source_range: Range<Anchor>,
        message_editor: WeakEntity<MessageEditor>,
        project: &Entity<Project>,
        label_max_chars: usize,
        cx: &mut App,
    ) -> Option<Completion> {
        let path_style = project.read(cx).path_style(cx);
        let (file_name, directory) =
            extract_file_name_and_directory(&project_path.path, path_prefix, path_style);

        let label = build_code_label_for_path(
            &file_name,
            directory.as_ref().map(|s| s.as_ref()),
            None,
            label_max_chars,
            cx,
        );

        let abs_path = project.read(cx).absolute_path(&project_path, cx)?;
        let tree = project
            .read(cx)
            .worktree_for_id(project_path.worktree_id, cx)?;
        if !crate::message_editor::context::permitted_entry(tree.read(cx), &project_path.path) {
            return None;
        }

        let uri = if is_directory {
            MentionUri::Directory { abs_path }
        } else {
            MentionUri::File { abs_path }
        };

        let crease_icon_path = uri.icon_path(cx);
        let completion_icon_path = if is_recent {
            IconName::HistoryRerun.path().into()
        } else {
            crease_icon_path
        };

        let new_text = format!("{} ", uri.as_link());
        let new_text_len = new_text.len();
        Some(Completion {
            replace_range: source_range.clone(),
            new_text,
            label,
            documentation: None,
            source: project::CompletionSource::Custom,
            icon_path: Some(completion_icon_path),
            icon_color: None,
            match_start: None,
            snippet_deduplication_key: None,
            insert_text_mode: None,
            confirm: Some(MessageEditor::confirm_completion_callback(
                message_editor,
                file_name,
                source_range.start,
                new_text_len - 1,
                uri,
            )),
            group: None,
        })
    }

    fn completion_for_symbol(
        symbol: SymbolMatch,
        original: &str,
        source_range: Range<Anchor>,
        message_editor: WeakEntity<MessageEditor>,
        project: &Entity<Project>,
        label_max_chars: usize,
        cx: &mut App,
    ) -> Option<Completion> {
        if !symbol.is_current_source(project.read(cx), cx) {
            return None;
        }
        let project_path = symbol.path();
        let abs_path = project.read(cx).absolute_path(project_path, cx)?;
        let file_name = project_path.path.file_name()?.to_string();

        let position = symbol.position();
        let mut label = build_code_label_for_path(
            symbol.name(),
            Some(&file_name),
            Some(position.row.saturating_add(1)),
            label_max_chars,
            cx,
        );
        if symbol.show_column {
            label
                .text
                .push_str(&format!(":{}", position.column.saturating_add(1)));
        }

        let uri = MentionUri::Symbol {
            abs_path,
            name: symbol.name().to_owned(),
            line_range: symbol.line_range(),
        };
        let new_text = format!("{} ", uri.as_link());
        let icon_path = uri.icon_path(cx);
        Some(Completion {
            replace_range: source_range.clone(),
            new_text,
            label,
            documentation: None,
            source: project::CompletionSource::Custom,
            icon_path: Some(icon_path),
            icon_color: None,
            match_start: None,
            snippet_deduplication_key: None,
            insert_text_mode: None,
            confirm: Some(MessageEditor::confirm_symbol_callback(
                message_editor,
                source_range.start,
                original.to_owned(),
                uri,
                symbol,
                cx,
            )),
            group: None,
        })
    }

    fn completion_for_fetch(
        source_range: Range<Anchor>,
        url_to_fetch: SharedString,
        message_editor: WeakEntity<MessageEditor>,
        cx: &mut App,
    ) -> Option<Completion> {
        let new_text = format!("@fetch {} ", url_to_fetch);
        let url_to_fetch = url::Url::parse(url_to_fetch.as_ref())
            .or_else(|_| url::Url::parse(&format!("https://{url_to_fetch}")))
            .ok()?;
        let mention_uri = MentionUri::Fetch {
            url: url_to_fetch.clone(),
        };
        let icon_path = mention_uri.icon_path(cx);
        Some(Completion {
            replace_range: source_range.clone(),
            new_text: new_text.clone(),
            label: CodeLabel::plain(url_to_fetch.to_string(), None),
            documentation: None,
            source: project::CompletionSource::Custom,
            icon_path: Some(icon_path),
            icon_color: None,
            match_start: None,
            snippet_deduplication_key: None,
            insert_text_mode: None,
            confirm: Some(MessageEditor::confirm_completion_callback(
                message_editor,
                url_to_fetch.to_string().into(),
                source_range.start,
                new_text.len() - 1,
                mention_uri,
            )),
            group: None,
        })
    }

    fn completion_for_diagnostics(
        source_range: Range<Anchor>,
        message_editor: WeakEntity<MessageEditor>,
        project: &Entity<Project>,
        cx: &mut App,
    ) -> Vec<Completion> {
        let summary = project.read(cx).diagnostic_summary(false, cx);
        if summary.error_count == 0 && summary.warning_count == 0 {
            return Vec::new();
        }
        let icon_path = MentionUri::Diagnostics {
            include_errors: true,
            include_warnings: false,
        }
        .icon_path(cx);

        let mut completions = Vec::new();

        let cases = [
            (summary.error_count > 0, true, false),
            (summary.warning_count > 0, false, true),
            (
                summary.error_count > 0 && summary.warning_count > 0,
                true,
                true,
            ),
        ];

        for (condition, include_errors, include_warnings) in cases {
            if condition {
                completions.push(Self::build_diagnostics_completion(
                    diagnostics_submenu_label(summary, include_errors, include_warnings),
                    source_range.clone(),
                    message_editor.clone(),
                    icon_path.clone(),
                    include_errors,
                    include_warnings,
                    summary,
                ));
            }
        }

        completions
    }

    fn build_diagnostics_completion(
        menu_label: String,
        source_range: Range<Anchor>,
        message_editor: WeakEntity<MessageEditor>,
        icon_path: SharedString,
        include_errors: bool,
        include_warnings: bool,
        summary: DiagnosticSummary,
    ) -> Completion {
        let uri = MentionUri::Diagnostics {
            include_errors,
            include_warnings,
        };
        let crease_text = diagnostics_crease_label(summary, include_errors, include_warnings);
        let display_text = format!("@{}", crease_text);
        let new_text = format!("[{}]({}) ", display_text, uri.to_uri());
        let new_text_len = new_text.len();
        Completion {
            replace_range: source_range.clone(),
            new_text,
            label: CodeLabel::plain(menu_label, None),
            documentation: None,
            source: project::CompletionSource::Custom,
            icon_path: Some(icon_path),
            icon_color: None,
            match_start: None,
            snippet_deduplication_key: None,
            insert_text_mode: None,
            confirm: Some(MessageEditor::confirm_completion_callback(
                message_editor,
                crease_text,
                source_range.start,
                new_text_len - 1,
                uri,
            )),
            group: None,
        }
    }

    fn build_branch_diff_completion(
        base_ref: SharedString,
        source_range: Range<Anchor>,
        message_editor: WeakEntity<MessageEditor>,
        cx: &mut App,
    ) -> Completion {
        let uri = MentionUri::GitDiff {
            base_ref: base_ref.to_string(),
        };
        let crease_text: SharedString = format!("Branch Diff (vs {})", base_ref).into();
        let display_text = format!("@{}", crease_text);
        let new_text = format!("[{}]({}) ", display_text, uri.to_uri());
        let new_text_len = new_text.len();
        let icon_path = uri.icon_path(cx);

        Completion {
            replace_range: source_range.clone(),
            new_text,
            label: CodeLabel::plain(crease_text.to_string(), None),
            documentation: None,
            source: project::CompletionSource::Custom,
            icon_path: Some(icon_path),
            icon_color: None,
            match_start: None,
            snippet_deduplication_key: None,
            insert_text_mode: None,
            confirm: Some(MessageEditor::confirm_completion_callback(
                message_editor,
                crease_text,
                source_range.start,
                new_text_len - 1,
                uri,
            )),
            group: None,
        }
    }

    fn completion_for_slash_candidate(
        candidate: SlashCompletionCandidate,
        source_range: Range<Anchor>,
        message_editor: WeakEntity<MessageEditor>,
        argument: Option<&str>,
        cx: &mut App,
    ) -> Completion {
        // Group the results while the user is completing a command name.
        let show_section_headers = argument.is_none();
        match candidate {
            SlashCompletionCandidate::Skill(skill) => Completion {
                group: show_section_headers.then(|| CompletionGroup {
                    key: "skills".into(),
                    label: Some(ui::t("Skills").into()),
                }),
                ..Self::completion_for_skill(skill, source_range, message_editor, cx)
            },
            SlashCompletionCandidate::Command(command) => {
                let label = CodeLabel::plain(command.name.to_string(), None);
                let new_text = format!("/{} {}", command.name, argument.unwrap_or_default());

                let is_missing_argument = command.requires_argument && argument.is_none();
                let group = show_section_headers.then(|| command.group());

                let icon_path = (command.category == Some(acp_thread::CommandCategory::Native)
                    && command.name.as_ref() == "compact")
                    .then(|| IconName::Compact.path().into());

                Completion {
                    replace_range: source_range,
                    new_text,
                    label,
                    documentation: if icon_path.is_some() {
                        Some(CompletionDocumentation::MultiLinePlainText(
                            ui::t("Summarize earlier messages to free up context.").into(),
                        ))
                    } else {
                        Some(command.documentation)
                    },
                    source: project::CompletionSource::Custom,
                    icon_path,
                    icon_color: None,
                    match_start: None,
                    snippet_deduplication_key: None,
                    insert_text_mode: None,
                    confirm: Some(Arc::new(move |intent, _window, cx| {
                        if let Some(editor) = message_editor.upgrade() {
                            let name = command.name.clone();
                            cx.defer(move |cx| {
                                editor.update(cx, |editor, cx| {
                                    editor.confirm_agent_command(
                                        name,
                                        !is_missing_argument && !intent.is_compose(),
                                        cx,
                                    );
                                })
                            });
                        }
                        false
                    })),
                    group,
                }
            }
            SlashCompletionCandidate::LocalCommand(command) => {
                let group = show_section_headers.then(|| CompletionGroup {
                    key: "local-commands".into(),
                    label: Some(ui::t("IDE actions").into()),
                });

                Completion {
                    replace_range: source_range,
                    // Local commands aren't part of the prompt;
                    // confirming one clears the typed text
                    // rather than leaving `/keyword` behind.
                    new_text: String::new(),
                    label: CodeLabel::plain(command.menu_label(), None),
                    documentation: Some(CompletionDocumentation::MultiLinePlainText(
                        command.description().into(),
                    )),
                    source: project::CompletionSource::Custom,
                    icon_path: Some(command.icon().path().into()),
                    icon_color: None,
                    match_start: None,
                    snippet_deduplication_key: None,
                    insert_text_mode: None,
                    confirm: Some(Arc::new(move |intent, _window, cx| {
                        if !intent.is_compose()
                            && let Some(editor) = message_editor.upgrade()
                        {
                            cx.defer(move |cx| {
                                editor.update(cx, |editor, cx| {
                                    if !editor.is_composing(cx)
                                        && !editor.editor().read(cx).read_only(cx)
                                    {
                                        cx.emit(MessageEditorEvent::LocalCommandInvoked(command))
                                    }
                                })
                            });
                        }
                        false
                    })),
                    group,
                }
            }
        }
    }

    fn search_slash_commands(
        &self,
        query: String,
        cx: &mut App,
    ) -> Task<Vec<SlashCompletionCandidate>> {
        // A paste can trigger completions from inside a message-editor update.
        // Defer the event that starts the skill scan until that update finishes.
        if let Some(editor) = self.message_editor.upgrade() {
            cx.defer(move |cx| {
                editor.update(cx, |_, cx| {
                    cx.emit(MessageEditorEvent::SlashAutocompleteOpened)
                });
            });
        }
        let capabilities = self.session_capabilities.read();
        let candidates: Vec<_> = capabilities
            .completion_commands()
            .into_iter()
            .map(SlashCompletionCandidate::Command)
            .chain(
                capabilities
                    .available_skills()
                    .iter()
                    .cloned()
                    .map(SlashCompletionCandidate::Skill),
            )
            .chain(
                self.local_commands
                    .borrow()
                    .iter()
                    .copied()
                    .map(SlashCompletionCandidate::LocalCommand),
            )
            .collect();
        if candidates.is_empty() {
            return Task::ready(Vec::new());
        }

        cx.spawn(async move |cx| {
            let string_match_candidates = candidates
                .iter()
                .enumerate()
                .map(|(id, candidate)| StringMatchCandidate::new(id, candidate.name()))
                .collect::<Vec<_>>();

            let matches = fuzzy::match_strings(
                &string_match_candidates,
                &query,
                false,
                true,
                100,
                &Arc::new(AtomicBool::default()),
                cx.background_executor().clone(),
            )
            .await;

            matches
                .into_iter()
                .map(|mat| candidates[mat.candidate_id].clone())
                .collect()
        })
    }

    fn fetch_branch_diff_match(
        &self,
        workspace: &Entity<Workspace>,
        cx: &mut App,
    ) -> Option<Task<Option<BranchDiffMatch>>> {
        let project = workspace.read(cx).project().clone();
        let repo = project.read(cx).active_repository(cx)?;

        let default_branch_receiver = repo.update(cx, |repo, _| repo.default_branch(true));

        Some(cx.spawn(async move |_cx| {
            let base_ref = default_branch_receiver
                .await
                .ok()
                .and_then(|r| r.ok())
                .flatten()?;

            Some(BranchDiffMatch { base_ref })
        }))
    }

    fn search_mentions(
        &self,
        mode: Option<PromptContextType>,
        query: String,
        cancellation_flag: Arc<AtomicBool>,
        cx: &mut App,
    ) -> Task<Vec<Match>> {
        let Some(workspace) = self.workspace.upgrade() else {
            return Task::ready(Vec::default());
        };
        match mode {
            Some(PromptContextType::File) => {
                let search_files_task = search_files(query, cancellation_flag, &workspace, cx);
                cx.background_spawn(async move {
                    search_files_task
                        .await
                        .into_iter()
                        .map(Match::File)
                        .collect()
                })
            }

            Some(PromptContextType::Symbol) => {
                let search_symbols_task = search_symbols(query, cancellation_flag, &workspace, cx);
                cx.background_spawn(async move {
                    search_symbols_task
                        .await
                        .into_iter()
                        .map(Match::Symbol)
                        .collect()
                })
            }

            Some(PromptContextType::Thread) => {
                let project = workspace.read(cx).project().clone();
                let sessions = collect_session_matches(&project, cx);
                if !sessions.is_empty() {
                    let search_task =
                        filter_sessions_by_query(query, cancellation_flag, sessions, cx);
                    cx.spawn(async move |_cx| {
                        search_task.await.into_iter().map(Match::Thread).collect()
                    })
                } else {
                    Task::ready(Vec::new())
                }
            }

            Some(PromptContextType::Fetch) => {
                if !query.is_empty() {
                    Task::ready(vec![Match::Fetch(query.into())])
                } else {
                    Task::ready(Vec::new())
                }
            }

            Some(PromptContextType::Skill) => {
                let skills = self.session_capabilities.read().available_skills().to_vec();
                let search_skills_task = search_skills(query, cancellation_flag, skills, cx);
                cx.background_spawn(async move {
                    search_skills_task
                        .await
                        .into_iter()
                        .map(Match::Skill)
                        .collect::<Vec<_>>()
                })
            }

            Some(PromptContextType::Diagnostics) => Task::ready(Vec::new()),

            Some(PromptContextType::BranchDiff) => Task::ready(Vec::new()),

            None if query.is_empty() => {
                let recent_task = self.recent_context_picker_entries(&workspace, cx);
                let entries = self
                    .available_context_picker_entries(&workspace, cx)
                    .into_iter()
                    .map(|mode| {
                        Match::Entry(EntryMatch {
                            entry: mode,
                            mat: None,
                        })
                    })
                    .collect::<Vec<_>>();

                let branch_diff_task = if self.supports_context(PromptContextType::BranchDiff, cx) {
                    self.fetch_branch_diff_match(&workspace, cx)
                } else {
                    None
                };

                cx.spawn(async move |_cx| {
                    let mut matches = recent_task.await;
                    matches.extend(entries);

                    if let Some(branch_diff_task) = branch_diff_task {
                        if let Some(branch_diff_match) = branch_diff_task.await {
                            matches.push(Match::BranchDiff(branch_diff_match));
                        }
                    }

                    matches
                })
            }
            None => {
                let executor = cx.background_executor().clone();

                let search_files_task =
                    search_files(query.clone(), cancellation_flag, &workspace, cx);

                let entries = self.available_context_picker_entries(&workspace, cx);
                let entry_candidates = entries
                    .iter()
                    .enumerate()
                    .map(|(ix, entry)| StringMatchCandidate::new(ix, entry.keyword()))
                    .collect::<Vec<_>>();

                let branch_diff_task = if self.supports_context(PromptContextType::BranchDiff, cx) {
                    self.fetch_branch_diff_match(&workspace, cx)
                } else {
                    None
                };

                cx.spawn(async move |cx| {
                    let mut matches = search_files_task
                        .await
                        .into_iter()
                        .map(Match::File)
                        .collect::<Vec<_>>();

                    let entry_matches = fuzzy::match_strings(
                        &entry_candidates,
                        &query,
                        false,
                        true,
                        100,
                        &Arc::new(AtomicBool::default()),
                        executor,
                    )
                    .await;

                    matches.extend(entry_matches.into_iter().map(|mat| {
                        Match::Entry(EntryMatch {
                            entry: entries[mat.candidate_id],
                            mat: Some(mat),
                        })
                    }));

                    if let Some(branch_diff_task) = branch_diff_task {
                        let branch_diff_keyword = PromptContextType::BranchDiff.keyword();
                        let branch_diff_matches = fuzzy::match_strings(
                            &[StringMatchCandidate::new(0, branch_diff_keyword)],
                            &query,
                            false,
                            true,
                            1,
                            &Arc::new(AtomicBool::default()),
                            cx.background_executor().clone(),
                        )
                        .await;

                        if !branch_diff_matches.is_empty() {
                            if let Some(branch_diff_match) = branch_diff_task.await {
                                matches.push(Match::BranchDiff(branch_diff_match));
                            }
                        }
                    }

                    matches.sort_by(|a, b| {
                        b.score()
                            .partial_cmp(&a.score())
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });

                    matches
                })
            }
        }
    }

    fn recent_context_picker_entries(
        &self,
        workspace: &Entity<Workspace>,
        cx: &mut App,
    ) -> Task<Vec<Match>> {
        let mut recent = Vec::with_capacity(6);

        let mut mentions = self
            .mention_set
            .read_with(cx, |store, _cx| store.mentions());
        let workspace = workspace.read(cx);
        let project = workspace.project().read(cx);
        let include_root_name = workspace.visible_worktrees(cx).count() > 1;

        if let Some(agent_panel) = workspace.panel::<AgentPanel>(cx)
            && let Some(thread) = agent_panel.read(cx).active_agent_thread(cx)
            && let Some(title) = thread.read(cx).title()
        {
            mentions.insert(MentionUri::Thread {
                id: thread.read(cx).session_id().clone(),
                name: title.to_string(),
            });
        }

        recent.extend(
            workspace
                .recent_navigation_history_iter(cx)
                .filter(|(_, abs_path)| {
                    abs_path.as_ref().is_none_or(|path| {
                        !mentions.contains(&MentionUri::File {
                            abs_path: path.clone(),
                        })
                    })
                })
                .take(4)
                .filter_map(|(project_path, _)| {
                    project
                        .worktree_for_id(project_path.worktree_id, cx)
                        .map(|worktree| {
                            let path_prefix = if include_root_name {
                                worktree.read(cx).root_name().into()
                            } else {
                                RelPath::empty_arc()
                            };
                            Match::File(FileMatch {
                                mat: fuzzy::PathMatch {
                                    score: 1.,
                                    positions: Vec::new(),
                                    worktree_id: project_path.worktree_id.to_usize(),
                                    path: project_path.path,
                                    path_prefix,
                                    is_dir: false,
                                    distance_to_relative_ancestor: 0,
                                },
                                is_recent: true,
                            })
                        })
                }),
        );

        if !self.supports_context(PromptContextType::Thread, cx) {
            return Task::ready(recent);
        }

        let project = workspace.project().clone();
        let sessions = collect_session_matches(&project, cx);
        const RECENT_COUNT: usize = 2;
        recent.extend(
            sessions
                .into_iter()
                .filter(|session| {
                    let uri = MentionUri::Thread {
                        id: session.session_id.clone(),
                        name: session.title.to_string(),
                    };
                    !mentions.contains(&uri)
                })
                .take(RECENT_COUNT)
                .map(Match::RecentThread),
        );

        Task::ready(recent)
    }

    fn available_context_picker_entries(
        &self,
        workspace: &Entity<Workspace>,
        cx: &mut App,
    ) -> Vec<PromptContextEntry> {
        let mut entries = vec![
            PromptContextEntry::Mode(PromptContextType::File),
            PromptContextEntry::Mode(PromptContextType::Symbol),
        ];

        if self.supports_context(PromptContextType::Thread, cx) {
            entries.push(PromptContextEntry::Mode(PromptContextType::Thread));
        }

        let has_active_selection = workspace.update(cx, |workspace, cx| {
            AgentContextSource::from_active(workspace, cx)
                .and_then(|source| source.read_selection(workspace, false, cx))
                .is_some()
        });
        if has_active_selection {
            entries.push(PromptContextEntry::Selection);
        }

        if self.supports_context(PromptContextType::Skill, cx)
            && !self
                .session_capabilities
                .read()
                .available_skills()
                .is_empty()
        {
            entries.push(PromptContextEntry::Mode(PromptContextType::Skill));
        }

        if self.supports_context(PromptContextType::Fetch, cx) {
            entries.push(PromptContextEntry::Mode(PromptContextType::Fetch));
        }

        if self.supports_context(PromptContextType::Diagnostics, cx) {
            let summary = workspace
                .read(cx)
                .project()
                .read(cx)
                .diagnostic_summary(false, cx);
            if summary.error_count > 0 || summary.warning_count > 0 {
                entries.push(PromptContextEntry::Mode(PromptContextType::Diagnostics));
            }
        }

        entries
    }
}

impl CompletionProvider for PromptCompletionProvider {
    fn completions(
        &self,
        buffer: &Entity<Buffer>,
        buffer_position: Anchor,
        _trigger: CompletionContext,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Task<Result<Vec<CompletionResponse>>> {
        let buffer = buffer.read(cx);
        let position = buffer_position.to_point(buffer);
        let line_start = Point::new(position.row, 0);
        let offset_to_line = buffer.point_to_offset(line_start);
        let state = buffer
            .text_for_range(line_start..position)
            .lines()
            .next()
            .and_then(|line| {
                PromptCompletion::try_parse(line, offset_to_line, |mode| {
                    self.supports_context(mode, cx)
                })
            });
        let Some(state) = state else {
            return Task::ready(Ok(Vec::new()));
        };

        let Some(workspace) = self.workspace.upgrade() else {
            return Task::ready(Ok(Vec::new()));
        };

        let project = workspace.read(cx).project().clone();
        let snapshot = buffer.snapshot();
        let source_range = snapshot.anchor_before(state.source_range().start)
            ..snapshot.anchor_after(state.source_range().end);

        let message_editor = self.message_editor.clone();
        let original = matches!(
            &state,
            PromptCompletion::Mention(MentionCompletion {
                mode: Some(PromptContextType::Symbol),
                ..
            })
        )
        .then(|| {
            buffer
                .text_for_range(state.source_range())
                .collect::<String>()
        });
        match state {
            PromptCompletion::SlashCommand(SlashCommandCompletion {
                command, argument, ..
            }) => {
                let search_task = self.search_slash_commands(command.unwrap_or_default(), cx);
                cx.spawn(async move |_editor, cx| {
                    let mut slash_candidates = search_task.await;
                    // Rank the groups by their best fuzzy match so that the first item
                    // stays selected when the menu adds section headers.
                    group_by_relevance(&mut slash_candidates, slash_completion_group_key);
                    let completions = cx.update(|cx| {
                        if message_editor
                            .upgrade()
                            .is_none_or(|editor| editor.read(cx).is_composing(cx))
                        {
                            return Vec::new();
                        }
                        slash_candidates
                            .into_iter()
                            .map(|candidate| {
                                Self::completion_for_slash_candidate(
                                    candidate,
                                    source_range.clone(),
                                    message_editor.clone(),
                                    argument.as_deref(),
                                    cx,
                                )
                            })
                            .collect()
                    });

                    Ok(vec![CompletionResponse {
                        completions,
                        display_options: CompletionDisplayOptions {
                            dynamic_width: true,
                        },
                        is_incomplete: true,
                    }])
                })
            }
            PromptCompletion::Mention(MentionCompletion { mode, argument, .. }) => {
                if let Some(PromptContextType::Diagnostics) = mode {
                    if argument.is_some() {
                        return Task::ready(Ok(Vec::new()));
                    }

                    let completions = Self::completion_for_diagnostics(
                        source_range.clone(),
                        message_editor.clone(),
                        &project,
                        cx,
                    );
                    if !completions.is_empty() {
                        return Task::ready(Ok(vec![CompletionResponse {
                            completions,
                            display_options: CompletionDisplayOptions::default(),
                            is_incomplete: false,
                        }]));
                    }
                }

                let show_section_headers = mode.is_none() && argument.is_none();
                let query = argument.unwrap_or_default();
                let search_task =
                    self.search_mentions(mode, query, Arc::<AtomicBool>::default(), cx);

                // Calculate maximum characters available for the full label (file_name + space + directory)
                // based on maximum menu width after accounting for padding, spacing, and icon width
                let label_max_chars = {
                    // Base06 left padding + Base06 gap + Base06 right padding + icon width
                    let used_pixels = DynamicSpacing::Base06.px(cx) * 3.0
                        + IconSize::XSmall.rems() * window.rem_size();

                    let style = window.text_style();
                    let font_id = window.text_system().resolve_font(&style.font());
                    let font_size = TextSize::Small.rems(cx).to_pixels(window.rem_size());

                    // Fallback em_width of 10px matches file_finder.rs fallback for TextSize::Small
                    let em_width = cx
                        .text_system()
                        .em_width(font_id, font_size)
                        .unwrap_or(px(10.0));

                    // Calculate available pixels for text (file_name + directory)
                    // Using max width since dynamic_width allows the menu to expand up to this
                    let available_pixels = COMPLETION_MENU_MAX_WIDTH - used_pixels;

                    // Convert to character count (total available for file_name + directory)
                    (f32::from(available_pixels) / f32::from(em_width)) as usize
                };

                cx.spawn(async move |_, cx| {
                    let mut matches = search_task.await;
                    if show_section_headers {
                        matches.sort_by_key(|mat| match mat {
                            Match::File(FileMatch {
                                is_recent: true, ..
                            })
                            | Match::RecentThread(_) => 0,
                            Match::Entry(_) | Match::BranchDiff(_) => 1,
                            _ => 2,
                        });
                    }

                    let completions = cx.update(|cx| {
                        // Local settings cannot change during this synchronous update.
                        // Resolve them once for the whole menu, only for symbol rows.
                        let mut scope = None;
                        matches
                            .into_iter()
                            .filter_map(|mat| {
                                let group = if show_section_headers {
                                    match &mat {
                                        Match::File(FileMatch {
                                            is_recent: true, ..
                                        })
                                        | Match::RecentThread(_) => Some(CompletionGroup {
                                            key: "recent".into(),
                                            label: None,
                                        }),
                                        Match::Entry(_) | Match::BranchDiff(_) => {
                                            Some(CompletionGroup {
                                                key: "context".into(),
                                                label: None,
                                            })
                                        }
                                        _ => None,
                                    }
                                } else {
                                    None
                                };
                                let mut completion = match mat {
                                    Match::File(FileMatch { mat, is_recent }) => {
                                        let project_path = ProjectPath {
                                            worktree_id: WorktreeId::from_usize(mat.worktree_id),
                                            path: mat.path.clone(),
                                        };

                                        // If path is empty, this means we're matching with the root directory itself
                                        // so we use the path_prefix as the name
                                        let path_prefix = if mat.path.is_empty() {
                                            project
                                                .read(cx)
                                                .worktree_for_id(project_path.worktree_id, cx)
                                                .map(|wt| wt.read(cx).root_name().into())
                                                .unwrap_or_else(|| mat.path_prefix.clone())
                                        } else {
                                            mat.path_prefix.clone()
                                        };

                                        Self::completion_for_path(
                                            project_path,
                                            &path_prefix,
                                            is_recent,
                                            mat.is_dir,
                                            source_range.clone(),
                                            message_editor.clone(),
                                            &project,
                                            label_max_chars,
                                            cx,
                                        )
                                    }
                                    Match::Symbol(symbol) => {
                                        let allowed = scope
                                            .get_or_insert_with(|| {
                                                crate::message_editor::context::symbol_scope(
                                                    project.read(cx),
                                                    cx,
                                                )
                                            })
                                            .as_ref()?;
                                        if !allowed(symbol.path()) {
                                            return None;
                                        }
                                        Self::completion_for_symbol(
                                            symbol,
                                            original.as_deref()?,
                                            source_range.clone(),
                                            message_editor.clone(),
                                            &project,
                                            label_max_chars,
                                            cx,
                                        )
                                    }
                                    Match::Thread(thread) => Some(Self::completion_for_thread(
                                        thread.session_id,
                                        Some(thread.title),
                                        source_range.clone(),
                                        false,
                                        message_editor.clone(),
                                        cx,
                                    )),
                                    Match::RecentThread(thread) => {
                                        Some(Self::completion_for_thread(
                                            thread.session_id,
                                            Some(thread.title),
                                            source_range.clone(),
                                            true,
                                            message_editor.clone(),
                                            cx,
                                        ))
                                    }
                                    Match::Skill(skill) => Some(Self::completion_for_skill(
                                        skill,
                                        source_range.clone(),
                                        message_editor.clone(),
                                        cx,
                                    )),
                                    Match::Fetch(url) => Self::completion_for_fetch(
                                        source_range.clone(),
                                        url,
                                        message_editor.clone(),
                                        cx,
                                    ),
                                    Match::Entry(EntryMatch { entry, .. }) => {
                                        Self::completion_for_entry(
                                            entry,
                                            source_range.clone(),
                                            &message_editor,
                                            &workspace,
                                            cx,
                                        )
                                    }
                                    Match::BranchDiff(branch_diff) => {
                                        Some(Self::build_branch_diff_completion(
                                            branch_diff.base_ref,
                                            source_range.clone(),
                                            message_editor.clone(),
                                            cx,
                                        ))
                                    }
                                };
                                if let Some(completion) = &mut completion {
                                    completion.group = group;
                                }
                                completion
                            })
                            .collect::<Vec<_>>()
                    });

                    Ok(vec![CompletionResponse {
                        completions,
                        display_options: CompletionDisplayOptions {
                            dynamic_width: true,
                        },
                        // Since this does its own filtering (see `filter_completions()` returns false),
                        // there is no benefit to computing whether this set of completions is incomplete.
                        is_incomplete: true,
                    }])
                })
            }
        }
    }

    fn is_completion_trigger(
        &self,
        buffer: &Entity<language::Buffer>,
        position: language::Anchor,
        _text: &str,
        _trigger_in_words: bool,
        cx: &mut Context<Editor>,
    ) -> bool {
        let buffer = buffer.read(cx);
        let position = position.to_point(buffer);
        let line_start = Point::new(position.row, 0);
        let offset_to_line = buffer.point_to_offset(line_start);
        let mut lines = buffer.text_for_range(line_start..position).lines();
        if let Some(line) = lines.next() {
            PromptCompletion::try_parse(line, offset_to_line, |mode| {
                self.supports_context(mode, cx)
            })
            .filter(|completion| {
                // Right now we don't support completing arguments of slash commands
                let is_slash_command_with_argument = matches!(
                    completion,
                    PromptCompletion::SlashCommand(SlashCommandCompletion {
                        argument: Some(_),
                        ..
                    })
                );
                !is_slash_command_with_argument
            })
            .map(|completion| {
                completion.source_range().start <= offset_to_line + position.column as usize
                    && completion.source_range().end >= offset_to_line + position.column as usize
            })
            .unwrap_or(false)
        } else {
            false
        }
    }

    fn sort_completions(&self) -> bool {
        false
    }

    fn filter_completions(&self) -> bool {
        false
    }
}

#[derive(Debug, PartialEq)]
enum PromptCompletion {
    SlashCommand(SlashCommandCompletion),
    Mention(MentionCompletion),
}

impl PromptCompletion {
    fn source_range(&self) -> Range<usize> {
        match self {
            Self::SlashCommand(completion) => completion.source_range.clone(),
            Self::Mention(completion) => completion.source_range.clone(),
        }
    }

    fn try_parse(
        line: &str,
        offset_to_line: usize,
        supports_context: impl FnOnce(PromptContextType) -> bool,
    ) -> Option<Self> {
        if line.contains('@') {
            if let Some(mention) =
                MentionCompletion::try_parse(line, offset_to_line, supports_context)
            {
                return Some(Self::Mention(mention));
            }
        }
        SlashCommandCompletion::try_parse(line, offset_to_line).map(Self::SlashCommand)
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct SlashCommandCompletion {
    pub source_range: Range<usize>,
    pub command: Option<String>,
    pub argument: Option<String>,
}

impl SlashCommandCompletion {
    pub fn try_parse(line: &str, offset_to_line: usize) -> Option<Self> {
        let mut last_command_start = None;
        for (idx, _) in line.rmatch_indices('/') {
            if line[idx + 1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_whitespace())
            {
                continue;
            }

            if idx > 0
                && line[..idx]
                    .chars()
                    .last()
                    .is_some_and(|c| !c.is_whitespace())
            {
                continue;
            }

            last_command_start = Some(idx);
            break;
        }

        let last_command_start = last_command_start?;
        let last_command = &line[last_command_start + 1..];

        let mut argument = None;
        let mut command = None;
        if let Some((command_text, args)) = last_command.split_once(char::is_whitespace) {
            if !args.is_empty() {
                argument = Some(args.trim_end().to_string());
            }
            command = Some(command_text.to_string());
        } else if !last_command.is_empty() {
            command = Some(last_command.to_string());
        };

        Some(Self {
            source_range: last_command_start + offset_to_line
                ..line
                    .rfind(|c: char| !c.is_whitespace())
                    .unwrap_or_else(|| line.len())
                    + 1
                    + offset_to_line,
            command,
            argument,
        })
    }
}

#[derive(Debug, Default, PartialEq)]
struct MentionCompletion {
    source_range: Range<usize>,
    mode: Option<PromptContextType>,
    argument: Option<String>,
}

impl MentionCompletion {
    fn try_parse(
        line: &str,
        offset_to_line: usize,
        supports_context: impl FnOnce(PromptContextType) -> bool,
    ) -> Option<Self> {
        // Find the rightmost '@' that has a boundary before it and no whitespace immediately after.
        // A boundary is the start of the line, whitespace, or an opening bracket.
        let mut last_mention_start = None;
        for (idx, _) in line.rmatch_indices('@') {
            // No whitespace immediately after '@'.
            if line[idx + 1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_whitespace())
            {
                continue;
            }

            if idx > 0
                && line[..idx]
                    .chars()
                    .last()
                    .is_some_and(|c| !c.is_whitespace() && !matches!(c, '(' | '[' | '{'))
            {
                continue;
            }

            last_mention_start = Some(idx);
            break;
        }

        let last_mention_start = last_mention_start?;

        let rest_of_line = &line[last_mention_start + 1..];

        let mut mode = None;
        let mut argument = None;

        let mut parts = rest_of_line.split_whitespace();
        let mut end = last_mention_start + 1;

        if let Some(mode_text) = parts.next() {
            // Safe since we check no leading whitespace above
            end += mode_text.len();

            if let Some(parsed_mode) = PromptContextType::try_from(mode_text).ok()
                && supports_context(parsed_mode)
            {
                mode = Some(parsed_mode);
            } else {
                argument = Some(mode_text.to_string());
            }
            match rest_of_line[mode_text.len()..].find(|c: char| !c.is_whitespace()) {
                Some(whitespace_count) => {
                    if let Some(argument_text) = parts.next() {
                        // If mode wasn't recognized but we have an argument, don't suggest completions
                        // (e.g. '@something word')
                        if mode.is_none() && !argument_text.is_empty() {
                            return None;
                        }

                        argument = Some(argument_text.to_string());
                        end += whitespace_count + argument_text.len();
                    }
                }
                None => {
                    // Rest of line is entirely whitespace
                    end += rest_of_line.len() - mode_text.len();
                }
            }
        }

        Some(Self {
            source_range: last_mention_start + offset_to_line..end + offset_to_line,
            mode,
            argument,
        })
    }
}

fn diagnostics_label(
    summary: DiagnosticSummary,
    include_errors: bool,
    include_warnings: bool,
) -> String {
    let mut parts = Vec::new();

    if include_errors && summary.error_count > 0 {
        parts.push(format!(
            "{} {}",
            summary.error_count,
            pluralize("error", summary.error_count)
        ));
    }

    if include_warnings && summary.warning_count > 0 {
        parts.push(format!(
            "{} {}",
            summary.warning_count,
            pluralize("warning", summary.warning_count)
        ));
    }

    if parts.is_empty() {
        return ui::t("Diagnostics").into();
    }

    let body = if parts.len() == 2 {
        format!("{} and {}", parts[0], parts[1])
    } else {
        parts
            .pop()
            .expect("at least one part present after non-empty check")
    };

    format!("Diagnostics: {body}")
}

fn diagnostics_submenu_label(
    summary: DiagnosticSummary,
    include_errors: bool,
    include_warnings: bool,
) -> String {
    match (include_errors, include_warnings) {
        (true, true) => format!(
            "{} {} & {} {}",
            summary.error_count,
            pluralize("error", summary.error_count),
            summary.warning_count,
            pluralize("warning", summary.warning_count)
        ),
        (true, _) => format!(
            "{} {}",
            summary.error_count,
            pluralize("error", summary.error_count)
        ),
        (_, true) => format!(
            "{} {}",
            summary.warning_count,
            pluralize("warning", summary.warning_count)
        ),
        _ => ui::t("Diagnostics").into(),
    }
}

fn diagnostics_crease_label(
    summary: DiagnosticSummary,
    include_errors: bool,
    include_warnings: bool,
) -> SharedString {
    diagnostics_label(summary, include_errors, include_warnings).into()
}

pub(crate) fn pluralize(noun: &str, count: usize) -> String {
    if count == 1 {
        noun.to_string()
    } else {
        format!("{noun}s")
    }
}

pub(crate) fn search_files(
    query: String,
    cancellation_flag: Arc<AtomicBool>,
    workspace: &Entity<Workspace>,
    cx: &App,
) -> Task<Vec<FileMatch>> {
    if query.is_empty() {
        let workspace = workspace.read(cx);
        let project = workspace.project().read(cx);
        let visible_worktrees = workspace.visible_worktrees(cx).collect::<Vec<_>>();
        let include_root_name = visible_worktrees.len() > 1;

        let recent_matches = workspace
            .recent_navigation_history(Some(10), cx)
            .into_iter()
            .map(|(project_path, _)| {
                let path_prefix = if include_root_name {
                    project
                        .worktree_for_id(project_path.worktree_id, cx)
                        .map(|wt| wt.read(cx).root_name().into())
                        .unwrap_or_else(|| RelPath::empty_arc())
                } else {
                    RelPath::empty_arc()
                };

                FileMatch {
                    mat: PathMatch {
                        score: 0.,
                        positions: Vec::new(),
                        worktree_id: project_path.worktree_id.to_usize(),
                        path: project_path.path,
                        path_prefix,
                        distance_to_relative_ancestor: 0,
                        is_dir: false,
                    },
                    is_recent: true,
                }
            });

        let file_matches = visible_worktrees.into_iter().flat_map(|worktree| {
            let worktree = worktree.read(cx);
            let path_prefix: Arc<RelPath> = if include_root_name {
                worktree.root_name().into()
            } else {
                RelPath::empty_arc()
            };
            worktree.entries(false, 0).map(move |entry| FileMatch {
                mat: PathMatch {
                    score: 0.,
                    positions: Vec::new(),
                    worktree_id: worktree.id().to_usize(),
                    path: entry.path.clone(),
                    path_prefix: path_prefix.clone(),
                    distance_to_relative_ancestor: 0,
                    is_dir: entry.is_dir(),
                },
                is_recent: false,
            })
        });

        Task::ready(recent_matches.chain(file_matches).collect())
    } else {
        let workspace = workspace.read(cx);
        let relative_to = workspace
            .recent_navigation_history_iter(cx)
            .next()
            .map(|(path, _)| path.path);
        let worktrees = workspace
            .project()
            .read(cx)
            .worktree_store()
            .read(cx)
            .visible_worktrees_and_single_files(cx)
            .collect::<Vec<_>>();
        let include_root_name = worktrees.len() > 1;
        let candidate_sets = worktrees
            .into_iter()
            .map(|worktree| {
                let worktree = worktree.read(cx);

                PathMatchCandidateSet {
                    snapshot: worktree.snapshot(),
                    include_ignored: worktree.root_entry().is_some_and(|entry| entry.is_ignored),
                    include_root_name,
                    candidates: project::Candidates::Entries,
                }
            })
            .collect::<Vec<_>>();

        let executor = cx.background_executor().clone();
        cx.foreground_executor().spawn(async move {
            fuzzy::match_path_sets(
                candidate_sets.as_slice(),
                query.as_str(),
                &relative_to,
                false,
                100,
                &cancellation_flag,
                executor,
            )
            .await
            .into_iter()
            .map(|mat| FileMatch {
                mat,
                is_recent: false,
            })
            .collect::<Vec<_>>()
        })
    }
}

fn collect_session_matches(project: &Entity<project::Project>, cx: &mut App) -> Vec<SessionMatch> {
    let (Ok(folder), Some(index), Some(history)) = (
        crate::message_editor::context::trusted_folder(project, cx),
        ThreadMetadataStore::try_global(cx),
        ide_ai::ThreadStore::try_global(cx),
    ) else {
        return Vec::new();
    };
    let root = folder.read(cx).abs_path();
    let history = history.read(cx);
    if history.read_failed() {
        return Vec::new();
    }
    let mut entries = history
        .entries()
        .filter(
            |source| matches!(source.folder_paths.paths(),[path] if path.as_path()==root.as_ref()),
        )
        .filter_map(|source| {
            index
                .read(cx)
                .history_for_mention(&source.id, root.as_ref())
        })
        .collect::<Vec<_>>();
    entries.sort_by_key(|metadata| Reverse(metadata.updated_at));
    entries
        .into_iter()
        .map(|metadata| {
            let info = acp_thread::AgentSessionInfo::from(metadata);
            SessionMatch {
                session_id: info.session_id,
                title: session_title(info.title),
            }
        })
        .collect()
}

fn filter_sessions_by_query(
    query: String,
    cancellation_flag: Arc<AtomicBool>,
    sessions: Vec<SessionMatch>,
    cx: &mut App,
) -> Task<Vec<SessionMatch>> {
    if query.is_empty() {
        return Task::ready(sessions);
    }
    let executor = cx.background_executor().clone();
    cx.background_spawn(async move {
        filter_sessions(query, cancellation_flag, sessions, executor).await
    })
}

async fn filter_sessions(
    query: String,
    cancellation_flag: Arc<AtomicBool>,
    sessions: Vec<SessionMatch>,
    executor: BackgroundExecutor,
) -> Vec<SessionMatch> {
    let titles = sessions
        .iter()
        .map(|session| session.title.clone())
        .collect::<Vec<_>>();
    let candidates = titles
        .iter()
        .enumerate()
        .map(|(id, title)| StringMatchCandidate::new(id, title.as_ref()))
        .collect::<Vec<_>>();
    let matches = fuzzy::match_strings(
        &candidates,
        &query,
        false,
        true,
        100,
        &cancellation_flag,
        executor,
    )
    .await;

    matches
        .into_iter()
        .map(|mat| sessions[mat.candidate_id].clone())
        .collect()
}

pub(crate) fn search_skills(
    query: String,
    cancellation_flag: Arc<AtomicBool>,
    skills: Vec<AvailableSkill>,
    cx: &mut App,
) -> Task<Vec<AvailableSkill>> {
    if skills.is_empty() {
        return Task::ready(Vec::new());
    }
    let executor = cx.background_executor().clone();
    cx.background_spawn(async move {
        let candidates = skills
            .iter()
            .enumerate()
            .map(|(id, skill)| StringMatchCandidate::new(id, &skill.name))
            .collect::<Vec<_>>();
        let matches = fuzzy::match_strings(
            &candidates,
            &query,
            false,
            true,
            100,
            &cancellation_flag,
            executor,
        )
        .await;
        matches
            .into_iter()
            .map(|mat| skills[mat.candidate_id].clone())
            .collect()
    })
}

pub struct FileMatch {
    pub mat: PathMatch,
    pub is_recent: bool,
}

pub fn extract_file_name_and_directory(
    path: &RelPath,
    path_prefix: &RelPath,
    path_style: PathStyle,
) -> (SharedString, Option<SharedString>) {
    // If path is empty, this means we're matching with the root directory itself
    // so we use the path_prefix as the name
    if path.is_empty() && !path_prefix.is_empty() {
        return (path_prefix.display(path_style).to_string().into(), None);
    }

    let full_path = path_prefix.join(path);
    let file_name = full_path.file_name().unwrap_or_default();
    let display_path = full_path.display(path_style);
    let (directory, file_name) = display_path.split_at(display_path.len() - file_name.len());
    (
        file_name.to_string().into(),
        Some(SharedString::new(directory)).filter(|dir| !dir.is_empty()),
    )
}

/// Build the autocomplete-popup label for a slash menu item, appending
/// the item origin after the name when one is present and non-empty.
/// The suffix is styled with the muted `variable` highlight and excluded
/// from the fuzzy filter range so typing the source doesn't match the entry.
fn build_skill_label(
    skill: &AvailableSkill,
    source_highlight_id: Option<HighlightId>,
) -> CodeLabel {
    let name = &skill.name;
    let source = &skill.source;
    if source.is_empty() {
        return CodeLabel::plain(name.to_string(), None);
    }
    let mut builder = CodeLabelBuilder::default();
    builder.push_str(name, None);
    builder.push_str(" ", None);
    builder.push_str(source, source_highlight_id);
    // The filter range defaults to the entire label after `build()`,
    // which would let the source text participate in fuzzy filtering.
    // Slash commands are matched up-front in `search_slash_commands`
    // against the command name, and the editor doesn't re-filter
    // (`filter_completions()` is false), so this is mostly defensive
    // — but it keeps the displayed filter consistent with what we
    // actually matched against.
    builder.respan_filter_range(Some(name));
    builder.build()
}

fn build_code_label_for_path(
    file: &str,
    directory: Option<&str>,
    line_number: Option<u32>,
    label_max_chars: usize,
    cx: &App,
) -> CodeLabel {
    let variable_highlight_id = cx
        .theme()
        .syntax()
        .highlight_id("variable")
        .map(HighlightId::new);
    let mut label = CodeLabelBuilder::default();

    label.push_str(file, None);
    label.push_str(" ", None);

    if let Some(directory) = directory {
        let file_name_chars = file.chars().count();
        // Account for: file_name + space (ellipsis is handled by truncate_and_remove_front)
        let directory_max_chars = label_max_chars
            .saturating_sub(file_name_chars)
            .saturating_sub(1);
        let truncated_directory = truncate_and_remove_front(directory, directory_max_chars.max(5));
        label.push_str(&truncated_directory, variable_highlight_id);
    }
    if let Some(line_number) = line_number {
        label.push_str(&format!(" L{}", line_number), variable_highlight_id);
    }
    label.build()
}

fn terminal_view_selection(terminal_view: &Entity<TerminalView>, cx: &App) -> Option<String> {
    terminal_view
        .read(cx)
        .terminal()
        .read(cx)
        .selection_text()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn editor_selection_ranges(
    editor: &Entity<Editor>,
    include_current_line: bool,
    cx: &mut App,
) -> Vec<(Entity<Buffer>, Range<text::Anchor>)> {
    editor.update(cx, |editor, cx| {
        let selections = editor.selections.all_adjusted(&editor.display_snapshot(cx));

        let multi_buffer = editor.buffer().read(cx);
        let multi_buffer_snapshot = multi_buffer.snapshot(cx);

        let non_empty_rows: collections::HashSet<u32> = selections
            .iter()
            .filter(|s| !s.is_empty())
            .flat_map(|s| s.start.row..=s.end.row)
            .collect();

        let mut seen_current_line_rows = collections::HashSet::default();
        let mut results = Vec::new();

        for s in selections {
            if s.is_empty() {
                if !include_current_line
                    || non_empty_rows.contains(&s.start.row)
                    || !seen_current_line_rows.insert(s.start.row)
                {
                    continue;
                }
                let Some((buffer, anchor)) = multi_buffer.text_anchor_for_position(s.start, cx)
                else {
                    continue;
                };
                let buffer_snapshot = buffer.read(cx).snapshot();
                let row = anchor.to_point(&buffer_snapshot).row;
                let line_start = text::Point::new(row, 0);
                let line_end = text::Point::new(row, buffer_snapshot.line_len(row));
                let start = buffer_snapshot.anchor_after(line_start);
                let end = buffer_snapshot.anchor_before(line_end);
                if start.to_offset(&buffer_snapshot) == end.to_offset(&buffer_snapshot) {
                    continue;
                }
                results.push((buffer, start..end));
            } else {
                let mb_start = multi_buffer_snapshot.anchor_after(s.start);
                let mb_end = multi_buffer_snapshot.anchor_before(s.end);
                let Some((start_buffer, start)) =
                    multi_buffer.text_anchor_for_position(mb_start, cx)
                else {
                    continue;
                };
                let Some((end_buffer, end)) = multi_buffer.text_anchor_for_position(mb_end, cx)
                else {
                    continue;
                };
                if start_buffer != end_buffer {
                    continue;
                }
                let buffer_snapshot = start_buffer.read(cx).snapshot();
                if start.to_offset(&buffer_snapshot) == end.to_offset(&buffer_snapshot) {
                    continue;
                }
                results.push((start_buffer, start..end));
            }
        }

        results
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[test]
    fn test_prompt_completion_parse() {
        let supports_context =
            |mode| matches!(mode, PromptContextType::File | PromptContextType::Symbol);

        assert_eq!(
            PromptCompletion::try_parse("/", 0, supports_context),
            Some(PromptCompletion::SlashCommand(SlashCommandCompletion {
                source_range: 0..1,
                command: None,
                argument: None,
            }))
        );

        assert_eq!(
            PromptCompletion::try_parse("@", 0, supports_context),
            Some(PromptCompletion::Mention(MentionCompletion {
                source_range: 0..1,
                mode: None,
                argument: None,
            }))
        );

        assert_eq!(
            PromptCompletion::try_parse("/test @file", 0, supports_context),
            Some(PromptCompletion::Mention(MentionCompletion {
                source_range: 6..11,
                mode: Some(PromptContextType::File),
                argument: None,
            }))
        );
    }

    #[test]
    fn test_slash_command_completion_parse() {
        assert_eq!(
            SlashCommandCompletion::try_parse("/", 0),
            Some(SlashCommandCompletion {
                source_range: 0..1,
                command: None,
                argument: None,
            })
        );

        assert_eq!(
            SlashCommandCompletion::try_parse("/help", 0),
            Some(SlashCommandCompletion {
                source_range: 0..5,
                command: Some("help".to_string()),
                argument: None,
            })
        );

        assert_eq!(
            SlashCommandCompletion::try_parse("/help ", 0),
            Some(SlashCommandCompletion {
                source_range: 0..5,
                command: Some("help".to_string()),
                argument: None,
            })
        );

        assert_eq!(
            SlashCommandCompletion::try_parse("/help arg1", 0),
            Some(SlashCommandCompletion {
                source_range: 0..10,
                command: Some("help".to_string()),
                argument: Some("arg1".to_string()),
            })
        );

        assert_eq!(
            SlashCommandCompletion::try_parse("/help arg1 arg2", 0),
            Some(SlashCommandCompletion {
                source_range: 0..15,
                command: Some("help".to_string()),
                argument: Some("arg1 arg2".to_string()),
            })
        );

        assert_eq!(
            SlashCommandCompletion::try_parse("/拿不到命令 拿不到命令 ", 0),
            Some(SlashCommandCompletion {
                source_range: 0..30,
                command: Some("拿不到命令".to_string()),
                argument: Some("拿不到命令".to_string()),
            })
        );

        assert_eq!(SlashCommandCompletion::try_parse("Lorem Ipsum", 0), None);

        assert_eq!(
            SlashCommandCompletion::try_parse("Lorem /", 0),
            Some(SlashCommandCompletion {
                source_range: 6..7,
                command: None,
                argument: None,
            })
        );

        assert_eq!(
            SlashCommandCompletion::try_parse("Lorem /help", 0),
            Some(SlashCommandCompletion {
                source_range: 6..11,
                command: Some("help".to_string()),
                argument: None,
            })
        );

        assert_eq!(
            SlashCommandCompletion::try_parse("Lorem /help /test", 0),
            Some(SlashCommandCompletion {
                source_range: 12..17,
                command: Some("test".to_string()),
                argument: None,
            })
        );

        assert_eq!(
            SlashCommandCompletion::try_parse("/help", 10),
            Some(SlashCommandCompletion {
                source_range: 10..15,
                command: Some("help".to_string()),
                argument: None,
            })
        );

        assert_eq!(SlashCommandCompletion::try_parse("Lorem/", 0), None);

        assert_eq!(SlashCommandCompletion::try_parse("/ ", 0), None);
    }

    #[test]
    fn workspace_context_native_skills_keep_their_source_and_invocation() {
        let capabilities = crate::message_editor::SessionCapabilities::from_acp_commands(
            Default::default(),
            vec![
                acp::AvailableCommand::Command(acp::Command::new("review", "Review")),
                acp::AvailableCommand::Command(acp::Command::new("quality", "Check quality").meta(
                    acp::Meta::from_iter([(
                        "luma.dev/commandSource".to_string(),
                        serde_json::json!("skill"),
                    )]),
                )),
            ],
        );
        let commands = capabilities.completion_commands();
        let [agent, skill] = commands.as_slice() else {
            panic!("expected agent command and skill");
        };
        assert_eq!(agent.group().key.as_ref(), "acp-commands");
        assert_eq!(skill.group().key.as_ref(), "skills");
        let candidate = super::SlashCompletionCandidate::Command(skill.clone());
        assert_eq!(super::slash_completion_group_key(&candidate), 0);
        assert_eq!(candidate.name(), "quality");
        assert!(
            capabilities.available_skills().is_empty(),
            "the runtime owns the skill file"
        );
    }

    #[test]
    fn test_section_headers_visible_until_argument() {
        // Section headers stay visible while the user narrows the command name
        // (`/`, `/comp`, `/compact `) and only disappear once they start typing
        // the command's argument, where category grouping no longer applies.
        let show_section_headers = |input: &str| {
            SlashCommandCompletion::try_parse(input, 0)
                .unwrap()
                .argument
                .is_none()
        };

        assert!(show_section_headers("/"));
        assert!(show_section_headers("/comp"));
        assert!(show_section_headers("/compact"));
        assert!(show_section_headers("/compact "));
        assert!(!show_section_headers("/compact now"));
    }

    #[test]
    fn test_group_by_relevance_floats_best_group_and_keeps_groups_contiguous() {
        // Items arrive in fuzzy-score order (best first). The group containing
        // the best match floats to the top, groups stay contiguous, and the
        // within-group order is preserved.
        let mut items = [
            ("compact", 1u32),  // best match, group 1
            ("skill-a", 0u32),  // group 0
            ("deploy", 2u32),   // group 2
            ("skill-b", 0u32),  // group 0 (after skill-a in score order)
            ("native-b", 1u32), // group 1 (after compact)
        ];
        group_by_relevance(&mut items, |(_, key)| *key);
        let order: Vec<&str> = items.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            order,
            vec!["compact", "native-b", "skill-a", "skill-b", "deploy"]
        );

        // When the best match is a skill, the skill group leads instead.
        let mut items = [("skill-a", 0u32), ("compact", 1u32)];
        group_by_relevance(&mut items, |(_, key)| *key);
        let order: Vec<&str> = items.iter().map(|(name, _)| *name).collect();
        assert_eq!(order, vec!["skill-a", "compact"]);
    }

    #[test]
    fn test_mention_completion_parse() {
        let supports_context =
            |mode| matches!(mode, PromptContextType::File | PromptContextType::Symbol);
        let supports_diagnostics =
            |mode| supports_context(mode) || mode == PromptContextType::Diagnostics;

        assert_eq!(
            MentionCompletion::try_parse("Lorem Ipsum", 0, supports_context),
            None
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..7,
                mode: None,
                argument: None,
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @file", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..11,
                mode: Some(PromptContextType::File),
                argument: None,
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @file ", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..12,
                mode: Some(PromptContextType::File),
                argument: None,
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @file main.rs", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..19,
                mode: Some(PromptContextType::File),
                argument: Some("main.rs".to_string()),
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @file main.rs ", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..19,
                mode: Some(PromptContextType::File),
                argument: Some("main.rs".to_string()),
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @file main.rs Ipsum", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..19,
                mode: Some(PromptContextType::File),
                argument: Some("main.rs".to_string()),
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @main", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..11,
                mode: None,
                argument: Some("main".to_string()),
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @main ", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..12,
                mode: None,
                argument: Some("main".to_string()),
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @main m", 0, supports_context),
            None
        );

        assert_eq!(
            MentionCompletion::try_parse("test@", 0, supports_context),
            None
        );

        // Allowed non-file mentions

        assert_eq!(
            MentionCompletion::try_parse("Lorem @symbol main", 0, supports_context),
            Some(MentionCompletion {
                source_range: 6..18,
                mode: Some(PromptContextType::Symbol),
                argument: Some("main".to_string()),
            })
        );

        assert_eq!(
            MentionCompletion::try_parse(
                "Lorem @symbol agent_ui::completion_provider",
                0,
                supports_context
            ),
            Some(MentionCompletion {
                source_range: 6..43,
                mode: Some(PromptContextType::Symbol),
                argument: Some("agent_ui::completion_provider".to_string()),
            })
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @diagnostics", 0, supports_diagnostics),
            Some(MentionCompletion {
                source_range: 6..18,
                mode: Some(PromptContextType::Diagnostics),
                argument: None,
            })
        );

        // Disallowed non-file mentions
        assert_eq!(
            MentionCompletion::try_parse("Lorem @symbol main", 0, |mode| mode
                == PromptContextType::File),
            None
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem@symbol", 0, supports_context),
            None,
            "Should not parse mention inside word"
        );

        assert_eq!(
            MentionCompletion::try_parse("Lorem @ file", 0, supports_context),
            None,
            "Should not parse with a space after @"
        );

        assert_eq!(
            MentionCompletion::try_parse("@ file", 0, supports_context),
            None,
            "Should not parse with a space after @ at the start of the line"
        );

        assert_eq!(
            MentionCompletion::try_parse(
                "@fetch https://www.npmjs.com/package/@matterport/sdk",
                0,
                |mode| mode == PromptContextType::Fetch
            ),
            Some(MentionCompletion {
                source_range: 0..52,
                mode: Some(PromptContextType::Fetch),
                argument: Some("https://www.npmjs.com/package/@matterport/sdk".to_string()),
            }),
            "Should handle URLs with @ in the path"
        );

        assert_eq!(
            MentionCompletion::try_parse("@fetch https://example.com/@org/@repo/file", 0, |mode| {
                mode == PromptContextType::Fetch
            }),
            Some(MentionCompletion {
                source_range: 0..42,
                mode: Some(PromptContextType::Fetch),
                argument: Some("https://example.com/@org/@repo/file".to_string()),
            }),
            "Should handle URLs with multiple @ characters"
        );

        assert_eq!(
            MentionCompletion::try_parse("@fetch https://example.com/@", 0, |mode| mode
                == PromptContextType::Fetch),
            Some(MentionCompletion {
                source_range: 0..28,
                mode: Some(PromptContextType::Fetch),
                argument: Some("https://example.com/@".to_string()),
            }),
            "Should parse URL ending with @ (even if URL is incomplete)"
        );

        // Bracketed mentions: opening brackets count as a boundary before '@' so
        // typing `(@`, `[@`, or `{@` still opens the completion menu.

        assert_eq!(
            MentionCompletion::try_parse("(@", 0, supports_context),
            Some(MentionCompletion {
                source_range: 1..2,
                mode: None,
                argument: None,
            }),
            "Should parse mention immediately after '('"
        );

        assert_eq!(
            MentionCompletion::try_parse("[@", 0, supports_context),
            Some(MentionCompletion {
                source_range: 1..2,
                mode: None,
                argument: None,
            }),
            "Should parse mention immediately after '['"
        );

        assert_eq!(
            MentionCompletion::try_parse("{@", 0, supports_context),
            Some(MentionCompletion {
                source_range: 1..2,
                mode: None,
                argument: None,
            }),
            "Should parse mention immediately after '{{'"
        );
    }

    #[gpui::test]
    async fn test_filter_sessions_by_query(cx: &mut TestAppContext) {
        let alpha = SessionMatch {
            session_id: acp::SessionId::new("session-alpha"),
            title: "Alpha Session".into(),
        };
        let beta = SessionMatch {
            session_id: acp::SessionId::new("session-beta"),
            title: "Beta Session".into(),
        };

        let sessions = vec![alpha.clone(), beta];

        let task = {
            let mut app = cx.app.borrow_mut();
            filter_sessions_by_query(
                "Alpha".into(),
                Arc::new(AtomicBool::default()),
                sessions,
                &mut app,
            )
        };

        let results = task.await;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].session_id, alpha.session_id);
    }

    async fn agent_symbol_workspace(
        cx: &mut TestAppContext,
        files: serde_json::Value,
    ) -> (
        Entity<Project>,
        Entity<Workspace>,
        Entity<project::symbol_index::SymbolIndex>,
        &mut gpui::VisualTestContext,
    ) {
        use project::symbol_index::SymbolIndex;
        use util::path;
        use workspace::{AppState, MultiWorkspace};
        let state = cx.update(|cx| {
            let state = AppState::test(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            state
        });
        let fs = state.fs.as_fake();
        fs.insert_tree(path!("/root"), files).await;
        let project = Project::test(state.fs.clone(), [path!("/root").as_ref()], cx).await;
        crate::message_editor::context::trust_for_test(&project, cx);
        project.read_with(cx, |project, _| {
            project.languages().add(language::rust_lang())
        });
        let index = cx.update(|cx| SymbolIndex::shared(project.clone(), cx));
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        settle_symbol_query(cx);
        (project, workspace, index, cx)
    }

    fn settle_symbol_query(cx: &mut gpui::VisualTestContext) {
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(400));
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn agent_symbols_share_unopened_declarations_and_mask_dirty_files(
        cx: &mut TestAppContext,
    ) {
        use serde_json::json;
        use std::sync::atomic::Ordering;
        use util::{path, rel_path::rel_path};

        let (project, workspace, index, cx) = agent_symbol_workspace(
            cx,
            json!({
                ".git":{},
                ".gitignore":"ignored.rs",
                "src":{"queue.rs":"pub struct DeliveryQueue;\n"},
                "ignored.rs":"pub struct IgnoredQueue;\n",
                ".hidden":{"queue.rs":"pub struct HiddenQueue;\n"}
            }),
        )
        .await;
        let fs = project.read_with(cx, |project, _| project.fs().as_fake());
        let initial = index.read_with(cx, |index, _| index.roots());
        let root = initial.first().expect("root");
        assert_eq!(root.state, project::symbol_index::RootIndexState::Ready);
        let read = Arc::new(AtomicBool::new(false));
        fs.before_load_bytes(
            path!("/root/src/queue.rs"),
            Box::pin({
                let read = read.clone();
                async move {
                    read.store(true, Ordering::Release);
                }
            }),
        );
        let query = |name: &str, cancelled: bool, cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| {
                search_symbols(
                    name.to_owned(),
                    Arc::new(AtomicBool::new(cancelled)),
                    &workspace,
                    cx,
                )
            })
        };
        let matches = query("Queue", false, cx).await;
        assert_eq!(matches.len(), 1, "only the shareable offline declaration");
        assert_eq!(matches.first().expect("queue").name(), "DeliveryQueue");
        settle_symbol_query(cx);
        assert!(!read.load(Ordering::Acquire), "agent started another scan");
        assert!(project.read_with(cx, |project, cx| project.opened_buffers(cx).is_empty()));
        assert_eq!(index.read_with(cx, |index, _| index.roots()), initial);
        let path = ProjectPath {
            worktree_id: root.worktree_id,
            path: rel_path("src/queue.rs").into(),
        };
        let buffer = project
            .update(cx, |project, cx| project.open_buffer(path, cx))
            .await
            .expect("open");
        settle_symbol_query(cx);
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..buffer.len(), "pub struct DraftQueue;\n")], None, cx);
        });
        settle_symbol_query(cx);
        assert!(query("DeliveryQueue", false, cx).await.is_empty());
        assert!(query("DraftQueue", true, cx).await.is_empty());
        let renamed = query("DraftQueue", false, cx).await;
        assert_eq!(renamed.first().expect("renamed").name(), "DraftQueue");
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..buffer.len(), "")], None, cx);
        });
        settle_symbol_query(cx);
        assert!(
            query("Queue", false, cx).await.is_empty(),
            "empty live document revived the on-disk declaration"
        );
    }

    #[gpui::test]
    async fn agent_symbols_distinguish_adjacent_overloads_and_reject_stale_text(
        cx: &mut TestAppContext,
    ) {
        let (project, workspace, _index, cx) = agent_symbol_workspace(
            cx,
            serde_json::json!({
                "Queue.java":"class Queue { void push(int count) { } void push(String name) { } }"
            }),
        )
        .await;
        let matches = cx
            .update(|_, cx| {
                search_symbols("Queue::push".into(), Default::default(), &workspace, cx)
            })
            .await;
        assert_eq!(matches.len(), 2, "two declarations on one line");
        assert!(matches.iter().all(|found| found.show_column));
        let first = matches.first().expect("first");
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer(first.path().clone(), cx)
            })
            .await
            .expect("queue");
        settle_symbol_query(cx);
        let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
        let mut bodies = matches
            .iter()
            .map(|found| {
                let range = found.excerpt_range(&snapshot).expect("exact declaration");
                snapshot.text_for_range(range).collect::<String>()
            })
            .collect::<Vec<_>>();
        bodies.sort();
        assert_eq!(
            bodies,
            ["void push(String name) { }", "void push(int count) { }"]
        );
        let positions = matches
            .iter()
            .map(SymbolMatch::position)
            .collect::<Vec<_>>();
        assert!(positions.is_sorted());
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(buffer.len()..buffer.len(), " ")], None, cx)
        });
        settle_symbol_query(cx);
        let open = cx
            .update(|_, cx| {
                search_symbols("Queue::push".into(), Default::default(), &workspace, cx)
            })
            .await;
        assert_eq!(
            open.iter().map(SymbolMatch::position).collect::<Vec<_>>(),
            positions,
            "opening the file must not reorder overloads"
        );
        buffer.update(cx, |buffer, cx| {
            buffer.set_text("class Queue { void push(String name) { } }", cx)
        });
        settle_symbol_query(cx);
        project.read_with(cx, |project, cx| {
            assert!(matches.iter().all(|found| !found.is_current(project, cx)))
        });
        let live = cx
            .update(|_, cx| {
                search_symbols("Queue::push".into(), Default::default(), &workspace, cx)
            })
            .await;
        assert_eq!(live.len(), 1);
        let found = live.first().expect("surviving method");
        let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
        let range = found.excerpt_range(&snapshot).expect("live method");
        assert_eq!(
            snapshot.text_for_range(range).collect::<String>(),
            "void push(String name) { }"
        );
    }

    #[gpui::test]
    async fn agent_symbols_limit_only_extractable_items_while_navigation_keeps_headers(
        cx: &mut TestAppContext,
    ) {
        use project::symbol_index::SymbolQuery;
        use util::path;

        let mut files = serde_json::Map::new();
        for ordinal in 0..125 {
            files.insert(format!("a{ordinal:03}.java"), "class Needle {".into());
        }
        files.insert("z.java".into(), "class Needle {}".into());
        let (project, workspace, index, cx) = agent_symbol_workspace(cx, files.into()).await;
        let query = |cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| search_symbols("Needle".into(), Default::default(), &workspace, cx))
        };
        let headers = index.read_with(cx, |index, _| {
            index.snapshot().search(
                SymbolQuery {
                    text: "Needle",
                    types: true,
                    members: false,
                    include_ignored: false,
                    limit: 200,
                    excluded: &Default::default(),
                },
                &AtomicBool::new(false),
            )
        });
        assert_eq!(headers.len(), 126);
        let matches = query(cx).await;
        assert_eq!(matches.len(), 1);
        assert_eq!(
            matches.first().expect("complete").path().path.as_unix_str(),
            "z.java"
        );

        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/root/a000.java"), cx)
            })
            .await
            .expect("open partial item");
        buffer.update(cx, |buffer, cx| buffer.set_text("class Needle {\n", cx));
        settle_symbol_query(cx);
        assert_eq!(query(cx).await.len(), 1);
        buffer.update(cx, |buffer, cx| buffer.set_text("class Needle {\n}", cx));
        settle_symbol_query(cx);
        let matches = query(cx).await;
        assert_eq!(matches.len(), 2);
        let restored = matches.first().expect("completed in editor");
        assert_eq!(restored.path().path.as_unix_str(), "a000.java");
        assert_eq!(restored.line_range(), 0..=1);
    }

    #[gpui::test]
    async fn agent_symbols_check_approval_and_nested_ai_before_limiting(cx: &mut TestAppContext) {
        use project::trusted_worktrees::{PathTrust, TrustedWorktrees};
        use settings::{LocalSettingsKind, LocalSettingsPath, SettingsStore};
        use util::{path, rel_path::rel_path};
        let hidden = (0..140)
            .map(|number| format!("mod scope{number} {{ pub struct MatchPoint; }}\n"))
            .collect::<String>();
        let (project, workspace, index, cx) = agent_symbol_workspace(
            cx,
            serde_json::json!({
                "aaa":{"blocked.rs":hidden},
                "public.rs":"pub struct MatchPoint;"
            }),
        )
        .await;
        let root = index.read_with(cx, |index, _| {
            index.roots().first().expect("root").worktree_id
        });
        let query = |cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| {
                search_symbols("MatchPoint".into(), Default::default(), &workspace, cx)
            })
        };
        cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|settings, cx| {
                settings
                    .set_local_settings(
                        root,
                        LocalSettingsPath::InWorktree(rel_path("aaa").into()),
                        LocalSettingsKind::Settings,
                        Some(r#"{"disable_ai":true}"#),
                        cx,
                    )
                    .expect("nested opt out");
            })
        });
        settle_symbol_query(cx);
        assert!(cx.read(|cx| project::DisableAiSettings::get_global(cx).disable_ai));
        assert!(
            query(cx).await.is_empty(),
            "a project-wide opt-out blocks all candidates"
        );
        // Local opt-outs are ORed into the global switch. Test the nested
        // filter independently, with the project-level policy still present.
        cx.update(|_, cx| {
            project::DisableAiSettings::override_global(
                project::DisableAiSettings { disable_ai: false },
                cx,
            )
        });
        let matches = query(cx).await;
        assert_eq!(matches.len(), 1);
        assert_eq!(
            matches.first().expect("visible").path().path.as_unix_str(),
            "public.rs"
        );
        let (trust, store) = project.read_with(cx, |project, cx| {
            (
                TrustedWorktrees::try_get_global(cx).expect("trust"),
                project.worktree_store(),
            )
        });
        let change = |cx: &mut gpui::VisualTestContext, approve: bool| {
            trust.update(cx, |trust, cx| {
                let paths = [PathTrust::Worktree(root)].into_iter().collect();
                if approve {
                    trust.trust(&store, paths, cx);
                } else {
                    trust.restrict(store.downgrade(), paths, cx);
                }
            })
        };
        change(cx, false);
        settle_symbol_query(cx);
        assert!(query(cx).await.is_empty());
        change(cx, true);
        settle_symbol_query(cx);
        project.read_with(cx, |project, cx| {
            assert!(!matches.first().expect("prior").is_current(project, cx))
        });
        assert_eq!(query(cx).await.len(), 1);
        let fs = project.read_with(cx, |project, _| project.fs().as_fake());
        fs.insert_tree(
            path!("/second"),
            serde_json::json!({"public.rs":"struct MatchPoint;"}),
        )
        .await;
        let _other = project
            .update(cx, |project, cx| {
                project.create_worktree(path!("/second"), true, cx)
            })
            .await
            .expect("second");
        settle_symbol_query(cx);
        assert!(query(cx).await.is_empty());
    }

    #[gpui::test]
    async fn agent_symbols_wait_for_a_missing_declaration_without_blocking_available_results(
        cx: &mut TestAppContext,
    ) {
        use util::path;
        let (project, workspace, index, cx) = agent_symbol_workspace(
            cx,
            serde_json::json!({
                "quick.rs":"pub struct AlreadyVisible;"
            }),
        )
        .await;
        let fs = project.read_with(cx, |project, _| project.fs().as_fake());
        let (release, gate) = futures::channel::oneshot::channel();
        fs.before_load_bytes(
            path!("/root/late.rs"),
            Box::pin(async move {
                gate.await.expect("resume pending read");
            }),
        );
        fs.insert_file(
            path!("/root/late.rs"),
            b"pub struct DeferredDeclaration;".to_vec(),
        )
        .await;
        settle_symbol_query(cx);
        assert!(index.read_with(cx, |index, _| index.progress().building));
        let query = |name: &str, cancelled: Arc<AtomicBool>, cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| search_symbols(name.into(), cancelled, &workspace, cx))
        };
        let waiting = query("DeferredDeclaration", Default::default(), cx);
        let cancel = Arc::new(AtomicBool::new(false));
        let obsolete = query("DeferredDeclaration", cancel.clone(), cx);
        let ready = query("AlreadyVisible", Default::default(), cx).await;
        assert_eq!(
            ready.first().expect("ordinary match").name(),
            "AlreadyVisible"
        );
        cancel.store(true, std::sync::atomic::Ordering::Release);
        settle_symbol_query(cx);
        settle_symbol_query(cx);
        release.send(()).expect("blocked scan");
        settle_symbol_query(cx);
        assert!(obsolete.await.is_empty());
        let found = waiting.await;
        assert_eq!(
            found
                .first()
                .expect("declaration that arrived during the query")
                .name(),
            "DeferredDeclaration"
        );
    }

    #[gpui::test]
    async fn agent_symbols_refuse_mismatched_and_overflowing_service_ranges(
        cx: &mut TestAppContext,
    ) {
        use futures::StreamExt as _;
        use util::path;
        let (project, workspace, _index, cx) = agent_symbol_workspace(
            cx,
            serde_json::json!({
                "queue.rs":"pub struct Adjacent;"
            }),
        )
        .await;
        let languages = project.read_with(cx, |project, _| project.languages().clone());
        let mut servers = languages.register_fake_lsp(
            "Rust",
            language::FakeLspAdapter {
                capabilities: lsp::ServerCapabilities {
                    workspace_symbol_provider: Some(lsp::OneOf::Left(true)),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/root/queue.rs"), cx)
            })
            .await
            .expect("source");
        let _registration = project.update(cx, |project, cx| {
            project.register_buffer_with_language_servers(&buffer, cx)
        });
        settle_symbol_query(cx);
        let server = servers.next().await.expect("local server");
        server.set_request_handler::<lsp::WorkspaceSymbolRequest, _, _>(|_, _| async move {
            Ok(Some(lsp::WorkspaceSymbolResponse::Flat(
                [
                    ("DeliveryQueue", lsp::Position::new(0, 20)),
                    ("OverflowQueue", lsp::Position::new(u32::MAX, 1)),
                ]
                .into_iter()
                .map(|(name, end)| {
                    #[allow(deprecated)]
                    lsp::SymbolInformation {
                        name: name.into(),
                        kind: lsp::SymbolKind::STRUCT,
                        location: lsp::Location {
                            uri: lsp::Uri::from_file_path(path!("/root/queue.rs")).expect("uri"),
                            range: lsp::Range::new(lsp::Position::new(0, 0), end),
                        },
                        tags: None,
                        container_name: None,
                        deprecated: None,
                    }
                })
                .collect(),
            )))
        });
        let matches = cx
            .update(|_, cx| search_symbols("Queue".into(), Default::default(), &workspace, cx))
            .await;
        let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
        let old = matches
            .iter()
            .find(|found| found.name() == "DeliveryQueue")
            .expect("late server result needs validation");
        assert!(
            old.excerpt_range(&snapshot).is_err(),
            "a stale service result must not attach Adjacent"
        );
        assert!(
            matches.iter().all(|found| found.name() != "OverflowQueue"),
            "invalid coordinates must be removed before forming a one-based link"
        );
        assert!(project.read_with(cx, |project, cx| old.is_current(project, cx)));
        buffer.update(cx, |buffer, cx| buffer.set_language(None, cx));
        let plain = buffer.read_with(cx, |buffer, _| buffer.snapshot());
        assert!(!language::supports_declarations(
            plain.language().map(AsRef::as_ref),
            std::path::Path::new("queue.rs")
        ));
        assert!(
            old.excerpt_range(&plain).is_err(),
            "changing language must not bypass the declaration check"
        );
        assert!(!project.read_with(cx, |project, cx| old.is_current(project, cx)));
    }

    #[gpui::test]
    async fn agent_symbols_keep_a_later_exact_service_result_alongside_local_prefixes(
        cx: &mut TestAppContext,
    ) {
        use futures::{FutureExt as _, StreamExt as _};
        use util::path;
        let names = (0..140)
            .map(|number| format!("Abacus{number}"))
            .chain(std::iter::once("AccountBalance".to_owned()))
            .collect::<Vec<_>>();
        let (project, workspace, _index, cx) = agent_symbol_workspace(
            cx,
            serde_json::json!({
                "queue.rs":"pub struct QueueEntry;",
                "info.txt":format!("Queue\n{}",names.join("\n")),
            }),
        )
        .await;
        let languages = project.read_with(cx, |project, _| project.languages().clone());
        let mut servers = languages.register_fake_lsp(
            "Rust",
            language::FakeLspAdapter {
                capabilities: lsp::ServerCapabilities {
                    workspace_symbol_provider: Some(lsp::OneOf::Left(true)),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/root/queue.rs"), cx)
            })
            .await
            .expect("source");
        let _registration = project.update(cx, |project, cx| {
            project.register_buffer_with_language_servers(&buffer, cx)
        });
        settle_symbol_query(cx);
        let server = servers.next().await.expect("local server");
        let (send, release) = futures::channel::oneshot::channel::<()>();
        let release = release.shared();
        server.set_request_handler::<lsp::WorkspaceSymbolRequest, _, _>(move |params, _| {
            let release = release.clone();
            let names = names.clone();
            async move {
                release.await.expect("resume service");
                if params.query == "AB" {
                    let rows = names
                        .into_iter()
                        .enumerate()
                        .map(|(position, name)| {
                            let row = u32::try_from(position + 1).expect("row");
                            let end = u32::try_from(name.len()).expect("ASCII length");
                            #[allow(deprecated)]
                            lsp::SymbolInformation {
                                name,
                                kind: lsp::SymbolKind::CONSTANT,
                                location: lsp::Location {
                                    uri: lsp::Uri::from_file_path(path!("/root/info.txt"))
                                        .expect("uri"),
                                    range: lsp::Range::new(
                                        lsp::Position::new(row, 0),
                                        lsp::Position::new(row, end),
                                    ),
                                },
                                tags: None,
                                container_name: None,
                                deprecated: None,
                            }
                        })
                        .collect();
                    return Ok(Some(lsp::WorkspaceSymbolResponse::Flat(rows)));
                }
                Ok(Some(lsp::WorkspaceSymbolResponse::Flat(vec![
                    #[allow(deprecated)]
                    lsp::SymbolInformation {
                        name: "Queue".into(),
                        kind: lsp::SymbolKind::CONSTANT,
                        location: lsp::Location {
                            uri: lsp::Uri::from_file_path(path!("/root/info.txt")).expect("uri"),
                            range: lsp::Range::new(
                                lsp::Position::new(0, 0),
                                lsp::Position::new(0, 5),
                            ),
                        },
                        tags: None,
                        container_name: None,
                        deprecated: None,
                    },
                ])))
            }
        });
        let query =
            cx.update(|_, cx| search_symbols("Queue".into(), Default::default(), &workspace, cx));
        cx.run_until_parked();
        send.send(()).expect("waiting server");
        cx.run_until_parked();
        let matches = query.await;
        assert_eq!(
            matches.iter().map(SymbolMatch::name).collect::<Vec<_>>(),
            ["Queue", "QueueEntry"]
        );
        let matches = cx
            .update(|_, cx| search_symbols("AB".into(), Default::default(), &workspace, cx))
            .await;
        assert_eq!(matches.len(), 100);
        assert_eq!(
            matches.first().expect("best result").name(),
            "AccountBalance"
        );
    }

    #[gpui::test]
    #[ignore = "requires an isolated Luma and IntelliJ source snapshot"]
    async fn benchmark_agent_workspace_symbols(cx: &mut TestAppContext) {
        use language::{Language, LanguageConfig, LanguageMatcher, tree_sitter_typescript};
        use project::symbol_index::{RootIndexState, SymbolIndex};
        use settings::SettingsStore;
        use std::time::Instant;
        use workspace::{AppState, MultiWorkspace};
        let root =
            PathBuf::from(std::env::var_os("LUMA_SYMBOL_BENCH_ROOT").expect("isolated fixture"));
        assert!(
            root.is_absolute()
                && root
                    .join("crates/project_panel/src/project_panel.rs")
                    .is_file()
                && root
                    .join(
                        "intellij-community/platform/core-api/src/com/intellij/psi/PsiElement.java"
                    )
                    .is_file()
                && !root.join(".git").exists()
        );
        cx.update(|cx| {
            let _state = AppState::test(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        cx.background_executor.allow_parking();
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.file_scan_depth = Some(0)
            });
        });
        let fs = project::RealFs::new(None, cx.background_executor.clone());
        let started = Instant::now();
        let project = Project::test(fs, [root.as_path()], cx).await;
        crate::message_editor::context::trust_for_test(&project, cx);
        project.read_with(cx, |project, cx| {
            project.languages().add(language::rust_lang());
            for (name, suffix, grammar, outline) in [
                (
                    "TypeScript",
                    "ts",
                    tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
                    include_str!("../../grammars/src/typescript/outline.scm"),
                ),
                (
                    "TSX",
                    "tsx",
                    tree_sitter_typescript::LANGUAGE_TSX,
                    include_str!("../../grammars/src/tsx/outline.scm"),
                ),
            ] {
                project.languages().add(Arc::new(
                    Language::new(
                        LanguageConfig {
                            name: name.into(),
                            matcher: Arc::new(LanguageMatcher {
                                path_suffixes: vec![suffix.into()],
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        Some(grammar.into()),
                    )
                    .with_outline_query(outline)
                    .expect("grammar"),
                ));
            }
            let count: usize = project
                .visible_worktrees(cx)
                .map(|tree| tree.read(cx).snapshot().files(false, 0).count())
                .sum();
            assert!(count > 10_000);
            eprintln!(
                "SYMBOL scan={:.2}ms files={count}",
                started.elapsed().as_secs_f64() * 1000.
            );
        });
        let index = cx.update(|cx| SymbolIndex::shared(project.clone(), cx));
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        let query = |name: &str, cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| search_symbols(name.to_owned(), Default::default(), &workspace, cx))
        };
        settle_symbol_query(cx);
        let initial = index.read_with(cx, |index, _| index.roots());
        let [status] = initial.as_slice() else {
            panic!("single root")
        };
        assert_eq!(status.state, RootIndexState::Ready);
        let progress = status.progress;
        assert_eq!(progress.skipped, 0);
        assert!(progress.declarations > 100_000);
        eprintln!("SYMBOL index={progress:?}");
        for (name, path) in [
            ("ProjectPanel", "crates/project_panel/src/project_panel.rs"),
            ("BufferSearchBar", "crates/search/src/buffer_search.rs"),
            (
                "com.intellij.psi.PsiElement",
                "intellij-community/platform/core-api/src/com/intellij/psi/PsiElement.java",
            ),
        ] {
            for round in 0..5 {
                let start = Instant::now();
                let hits = query(name, cx).await;
                let elapsed = start.elapsed().as_secs_f64() * 1000.;
                let first = hits.first().expect("authorized exact result");
                assert_eq!(first.path().path.as_unix_str(), path);
                assert!(
                    project.read_with(cx, |project, cx| project.opened_buffers(cx).is_empty()
                        && project.language_server_statuses(cx).next().is_none())
                );
                eprintln!(
                    "SYMBOL agent_query={name} round={round} wall_ms={elapsed:.3} result_count={} first={path} buffers=0",
                    hits.len()
                );
            }
        }
        let hits = query("BufferSearchBar", cx).await;
        let chosen = hits.first().expect("exact hit");
        let progress_before = index.read_with(cx, |index, _| index.roots());
        assert_eq!(progress_before, initial);
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer(chosen.path().clone(), cx)
            })
            .await
            .expect("open target");
        settle_symbol_query(cx);
        let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
        let extent = chosen
            .excerpt_range(&snapshot)
            .expect("exact declaration range");
        let target = snapshot.text_for_range(extent.clone()).collect::<String>();
        assert!(target.contains("struct BufferSearchBar"));
        let position = extent.start + target.find("BufferSearchBar").expect("declaration name");
        buffer.update(cx, |buffer, cx| {
            buffer.edit(
                [(
                    position..position + "BufferSearchBar".len(),
                    "LumaTemporarySearchDeclaration",
                )],
                None,
                cx,
            );
        });
        settle_symbol_query(cx);
        let start = Instant::now();
        let fresh = query("LumaTemporarySearchDeclaration", cx).await;
        let elapsed = start.elapsed().as_secs_f64() * 1000.;
        let hit = fresh.first().expect("unsaved declaration");
        assert_eq!(hit.path(), chosen.path());
        assert!(!project.read_with(cx, |project, cx| chosen.is_current(project, cx)));
        assert!(
            query("BufferSearchBar", cx)
                .await
                .iter()
                .all(|hit| hit.path() != chosen.path() || hit.name() != "BufferSearchBar")
        );
        let current = buffer.read_with(cx, |buffer, _| buffer.snapshot());
        let range = hit
            .excerpt_range(&current)
            .expect("validated live declaration");
        assert!(
            current
                .text_for_range(range)
                .collect::<String>()
                .contains("struct LumaTemporarySearchDeclaration")
        );
        buffer.update(cx, |buffer, cx| buffer.set_text("", cx));
        settle_symbol_query(cx);
        for name in ["LumaTemporarySearchDeclaration", "BufferSearchBar"] {
            assert!(
                query(name, cx)
                    .await
                    .iter()
                    .all(|hit| hit.path() != chosen.path())
            );
        }
        buffer.update(cx, |buffer, cx| buffer.set_text(snapshot.text(), cx));
        settle_symbol_query(cx);
        let restored = query("BufferSearchBar", cx).await;
        assert_eq!(
            restored.first().expect("restored name").path(),
            chosen.path()
        );
        assert_eq!(index.read_with(cx, |index, _| index.roots()), initial);
        assert_eq!(
            cx.update(|_, cx| SymbolIndex::shared(project.clone(), cx)),
            index
        );
        eprintln!("SYMBOL agent_overlay_ms={elapsed:.3} restored=true extra_scans=0 servers=0");
    }

    #[gpui::test]
    async fn test_search_files_path_distance_ordering(cx: &mut TestAppContext) {
        use project::Project;
        use serde_json::json;
        use util::{path, rel_path::rel_path};
        use workspace::{AppState, MultiWorkspace};

        let app_state = cx.update(|cx| {
            let state = AppState::test(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            state
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({
                    "dir1": { "a.txt": "" },
                    "dir2": {
                        "a.txt": "",
                        "b.txt": ""
                    }
                }),
            )
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let worktree_id = cx.read(|cx| {
            let worktrees = workspace.read(cx).worktrees(cx).collect::<Vec<_>>();
            assert_eq!(worktrees.len(), 1);
            worktrees[0].read(cx).id()
        });

        // Open a file in dir2 to create navigation history.
        // When searching for "a.txt", dir2/a.txt should be sorted first because
        // it is closer to the most recently opened file (dir2/b.txt).
        let b_path = ProjectPath {
            worktree_id,
            path: rel_path("dir2/b.txt").into(),
        };
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(b_path, None, true, window, cx)
            })
            .await
            .unwrap();

        let results = cx
            .update(|_window, cx| {
                search_files(
                    "a.txt".into(),
                    Arc::new(AtomicBool::default()),
                    &workspace,
                    cx,
                )
            })
            .await;

        assert_eq!(results.len(), 2, "expected 2 matching files");
        assert_eq!(
            results[0].mat.path.as_ref(),
            rel_path("dir2/a.txt"),
            "dir2/a.txt should be first because it's closer to the recently opened dir2/b.txt"
        );
        assert_eq!(
            results[1].mat.path.as_ref(),
            rel_path("dir1/a.txt"),
            "dir1/a.txt should be second"
        );
    }

    #[gpui::test]
    async fn test_search_files_excludes_hidden_directory_worktrees(cx: &mut TestAppContext) {
        use project::Project;
        use serde_json::json;
        use util::path;
        use workspace::{AppState, MultiWorkspace, OpenOptions, OpenVisible};

        let app_state = cx.update(|cx| {
            let state = AppState::test(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            state
        });

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/root"), json!({ "match.txt": "" }))
            .await;
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/hidden"), json!({ "match.txt": "" }))
            .await;
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/external"), json!({ "match.txt": "" }))
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
        let hidden_worktree = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path!("/hidden"), false, cx)
            })
            .await
            .unwrap()
            .0;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_paths(
                    vec![path!("/external/match.txt").into()],
                    OpenOptions {
                        visible: Some(OpenVisible::None),
                        ..Default::default()
                    },
                    None,
                    window,
                    cx,
                )
            })
            .await;

        assert!(!hidden_worktree.read_with(cx, |worktree, _| worktree.is_visible()));

        let expected_worktree_ids = cx.read(|cx| {
            workspace
                .read(cx)
                .project()
                .read(cx)
                .worktree_store()
                .read(cx)
                .visible_worktrees_and_single_files(cx)
                .map(|worktree| worktree.read(cx).id().to_usize())
                .collect::<std::collections::HashSet<_>>()
        });

        let results = cx
            .update(|_window, cx| {
                search_files(
                    "match.txt".into(),
                    Arc::new(AtomicBool::default()),
                    &workspace,
                    cx,
                )
            })
            .await;

        let result_worktree_ids = results
            .iter()
            .map(|result| result.mat.worktree_id)
            .collect::<Vec<_>>();
        assert_eq!(result_worktree_ids.len(), 2);
        assert_eq!(
            result_worktree_ids
                .into_iter()
                .collect::<std::collections::HashSet<_>>(),
            expected_worktree_ids,
            "visible project and opened single-file matches should appear, but hidden directory matches should not"
        );
    }

    #[gpui::test]
    async fn test_source_read_selection_editor_whole_line(cx: &mut TestAppContext) {
        use editor::Editor;
        use project::Project;
        use serde_json::json;
        use text::ToOffset as _;
        use util::path;
        use workspace::{AppState, MultiWorkspace};

        crate::conversation_view::tests::init_test(cx);

        let app_state = cx.update(AppState::test);

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/root"), json!({ "a.txt": "" }))
            .await;

        let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let buffer = cx.new(|cx| language::Buffer::local("abc\ndef\nghi", cx));
        let editor =
            cx.new_window_entity(|window, cx| Editor::for_buffer(buffer.clone(), None, window, cx));

        editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([text::Point::new(1, 1)..text::Point::new(1, 1)]);
            });
        });

        let source = AgentContextSource::Editor(editor.downgrade());

        workspace.update(cx, |workspace, cx| {
            let selection = source
                .read_selection(workspace, true, cx)
                .expect("editor source with cursor on a line should yield a selection");
            assert!(
                matches!(selection, AgentContextSelection::Editor(_)),
                "expected Editor variant"
            );
            if let AgentContextSelection::Editor(ranges) = selection {
                assert_eq!(
                    ranges.len(),
                    1,
                    "expected exactly one range for whole-line fallback"
                );
                let (range_buffer, range) = &ranges[0];
                let snapshot = range_buffer.read(cx).snapshot();
                let start_offset = range.start.to_offset(&snapshot);
                let end_offset = range.end.to_offset(&snapshot);
                assert_eq!(
                    &snapshot.text()[start_offset..end_offset],
                    "def",
                    "whole-line fallback should capture the current row"
                );
            }

            // With include_current_line = false and no non-empty selection, the
            // fallback is suppressed and read_selection should return None.
            assert!(source.read_selection(workspace, false, cx).is_none());
        });
    }
}
