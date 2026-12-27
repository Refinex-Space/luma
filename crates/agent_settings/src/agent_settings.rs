mod git_prompt;
mod user_agents_md;

use std::sync::Arc;

use collections::HashSet;
use fs::Fs;
use futures::channel::oneshot;
use gpui::{App, Pixels, SharedString, px};
use language_model::LanguageModel;
use project::DisableAiSettings;
use settings::{
    DockPosition, DockSide, IntoGpui, LanguageModelParameters, LanguageModelSelection,
    NotifyWhenAgentWaiting, PlaySoundWhenAgentDone, RegisterSetting, Settings, SettingsContent,
    SettingsStore, SidebarDockPosition, SidebarSide, ThinkingBlockDisplay, ToolPermissionMode,
    update_settings_file, update_settings_file_with_completion,
};

pub use crate::git_prompt::{GitGenerationSettings, GitPromptKind};
pub use crate::user_agents_md::{UserAgentsMd, UserAgentsMdState, init as init_user_agents_md};

pub const CHAT_APPEARANCE_SETTINGS_PATH: &str = "agent.chat_appearance";

/// Bounds on the width of the threads list. They constrain the configured
/// default as well as the width the user drags to, so that no width the sidebar
/// can hold is able to crowd out the editor or collapse the list.
pub const THREADS_LIST_MIN_WIDTH: Pixels = px(200.0);
pub const THREADS_LIST_MAX_WIDTH: Pixels = px(800.0);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PanelLayout {
    pub(crate) agent_dock: Option<DockPosition>,
    threads_sidebar_position: Option<SidebarDockPosition>,
    pub(crate) project_panel_dock: Option<DockSide>,
    pub(crate) outline_panel_dock: Option<DockSide>,
    pub(crate) collaboration_panel_dock: Option<DockPosition>,
    pub(crate) git_panel_dock: Option<DockPosition>,
}

impl PanelLayout {
    const AGENT: Self = Self {
        agent_dock: Some(DockPosition::Left),
        threads_sidebar_position: Some(SidebarDockPosition::Left),
        project_panel_dock: Some(DockSide::Right),
        outline_panel_dock: Some(DockSide::Right),
        collaboration_panel_dock: Some(DockPosition::Right),
        git_panel_dock: Some(DockPosition::Right),
    };

    const EDITOR: Self = Self {
        agent_dock: Some(DockPosition::Right),
        threads_sidebar_position: Some(SidebarDockPosition::Right),
        project_panel_dock: Some(DockSide::Left),
        outline_panel_dock: Some(DockSide::Left),
        collaboration_panel_dock: Some(DockPosition::Left),
        git_panel_dock: Some(DockPosition::Left),
    };

    pub fn is_agent_layout(&self) -> bool {
        *self == Self::AGENT
    }

    pub fn is_editor_layout(&self) -> bool {
        *self == Self::EDITOR
    }

    fn read_from(content: &SettingsContent) -> Self {
        Self {
            agent_dock: content.agent.as_ref().and_then(|a| a.dock),
            threads_sidebar_position: content
                .agent
                .as_ref()
                .and_then(|agent| agent.threads_sidebar.as_ref())
                .and_then(|sidebar| sidebar.position),
            project_panel_dock: content.project_panel.as_ref().and_then(|p| p.dock),
            outline_panel_dock: content.outline_panel.as_ref().and_then(|p| p.dock),
            collaboration_panel_dock: content.collaboration_panel.as_ref().and_then(|p| p.dock),
            git_panel_dock: content.git_panel.as_ref().and_then(|p| p.dock),
        }
    }

    fn write_to(&self, settings: &mut SettingsContent) {
        let agent = settings.agent.get_or_insert_default();
        agent.dock = self.agent_dock;
        agent.set_threads_sidebar_position(self.threads_sidebar_position);
        settings.project_panel.get_or_insert_default().dock = self.project_panel_dock;
        settings.outline_panel.get_or_insert_default().dock = self.outline_panel_dock;
        settings.collaboration_panel.get_or_insert_default().dock = self.collaboration_panel_dock;
        settings.git_panel.get_or_insert_default().dock = self.git_panel_dock;
    }

    fn write_diff_to(&self, current_merged: &PanelLayout, settings: &mut SettingsContent) {
        if self.agent_dock != current_merged.agent_dock {
            settings.agent.get_or_insert_default().dock = self.agent_dock;
        }
        if self.threads_sidebar_position != current_merged.threads_sidebar_position {
            settings
                .agent
                .get_or_insert_default()
                .set_threads_sidebar_position(self.threads_sidebar_position);
        }
        if self.project_panel_dock != current_merged.project_panel_dock {
            settings.project_panel.get_or_insert_default().dock = self.project_panel_dock;
        }
        if self.outline_panel_dock != current_merged.outline_panel_dock {
            settings.outline_panel.get_or_insert_default().dock = self.outline_panel_dock;
        }
        if self.collaboration_panel_dock != current_merged.collaboration_panel_dock {
            settings.collaboration_panel.get_or_insert_default().dock =
                self.collaboration_panel_dock;
        }
        if self.git_panel_dock != current_merged.git_panel_dock {
            settings.git_panel.get_or_insert_default().dock = self.git_panel_dock;
        }
    }

    fn backfill_to(&self, user_layout: &PanelLayout, settings: &mut SettingsContent) {
        if user_layout.agent_dock.is_none() {
            settings.agent.get_or_insert_default().dock = self.agent_dock;
        }
        if user_layout.project_panel_dock.is_none() {
            settings.project_panel.get_or_insert_default().dock = self.project_panel_dock;
        }
        if user_layout.outline_panel_dock.is_none() {
            settings.outline_panel.get_or_insert_default().dock = self.outline_panel_dock;
        }
        if user_layout.collaboration_panel_dock.is_none() {
            settings.collaboration_panel.get_or_insert_default().dock =
                self.collaboration_panel_dock;
        }
        if user_layout.git_panel_dock.is_none() {
            settings.git_panel.get_or_insert_default().dock = self.git_panel_dock;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowLayout {
    Editor(Option<PanelLayout>),
    Agent(Option<PanelLayout>),
    Custom(PanelLayout),
}

impl WindowLayout {
    pub fn agent() -> Self {
        Self::Agent(None)
    }

    pub fn editor() -> Self {
        Self::Editor(None)
    }
}

#[derive(Clone, Debug, RegisterSetting)]
pub struct AgentSettings {
    pub enabled: bool,
    pub button: bool,
    pub dock: DockPosition,
    pub flexible: bool,
    pub max_idle_retained_threads: usize,
    pub threads_sidebar: ThreadsSidebarSettings,
    pub default_width: Pixels,
    pub default_height: Pixels,
    pub max_content_width: Option<Pixels>,
    pub workspace_content_width: Pixels,
    pub default_model: Option<LanguageModelSelection>,
    pub prompt_enhancer_model: Option<LanguageModelSelection>,
    pub prompt_enhancer_context: bool,
    pub prompt_predictions: settings::PromptPredictionSettings,
    pub commit_message_model: Option<LanguageModelSelection>,
    pub commit_message_include_project_rules: bool,
    pub commit_message_instructions: Option<String>,
    pub thread_summary_model: Option<LanguageModelSelection>,
    pub favorite_models: Vec<LanguageModelSelection>,

    pub notify_when_agent_waiting: NotifyWhenAgentWaiting,
    pub play_sound_when_agent_done: PlaySoundWhenAgentDone,
    pub prevent_idle_sleep: bool,
    pub single_file_review: bool,
    pub model_parameters: Vec<LanguageModelParameters>,
    pub enable_feedback: bool,
    pub expand_edit_card: bool,
    pub expand_terminal_card: bool,
    pub terminal_init_command: Option<String>,
    pub thinking_display: ThinkingBlockDisplay,
    pub cancel_generation_on_terminal_stop: bool,
    pub use_modifier_to_send: bool,
    pub message_editor_min_lines: usize,
    pub show_turn_stats: bool,
    pub auto_load_images: bool,
    pub show_merge_conflict_indicator: bool,
    pub tool_permissions: ToolPermissions,
    pub sandbox_permissions: SandboxPermissions,
}

#[derive(Clone, Copy, Debug)]
pub struct ThreadsSidebarSettings {
    pub auto_open: bool,
    pub position: SidebarDockPosition,
    pub default_width: Pixels,
}

impl AgentSettings {
    pub fn enabled(&self, cx: &App) -> bool {
        self.enabled && !DisableAiSettings::get_global(cx).disable_ai
    }

    pub fn temperature_for_model(model: &LanguageModel, cx: &App) -> Option<f32> {
        let settings = Self::get_global(cx);
        for setting in settings.model_parameters.iter().rev() {
            if let Some(provider) = &setting.provider
                && provider.0 != model.provider_id().0
            {
                continue;
            }
            if let Some(setting_model) = &setting.model
                && *setting_model != model.id().0
            {
                continue;
            }
            return setting.temperature;
        }
        return None;
    }

    pub fn sidebar_side(&self) -> SidebarSide {
        match self.threads_sidebar.position {
            SidebarDockPosition::Left => SidebarSide::Left,
            SidebarDockPosition::Right => SidebarSide::Right,
        }
    }

    pub fn set_message_editor_max_lines(&self) -> usize {
        // A compact empty draft should still have room for a multi-line paste.
        self.message_editor_min_lines.saturating_mul(2).max(8)
    }

    pub fn favorite_model_ids(&self) -> HashSet<SharedString> {
        self.favorite_models
            .iter()
            .map(|sel| SharedString::from(format!("{}/{}", sel.provider.0, sel.model)))
            .collect()
    }
}

pub fn language_model_to_selection(
    model: &LanguageModel,
    override_selection: Option<&LanguageModelSelection>,
) -> LanguageModelSelection {
    let provider = model.provider_id().0.to_string().into();
    let model_name = model.id().0.to_string();
    match override_selection {
        Some(current) => LanguageModelSelection {
            provider,
            model: model_name,
            enable_thinking: current.enable_thinking && model.supports_thinking(),
            effort: current
                .effort
                .clone()
                .filter(|value| {
                    model
                        .supported_effort_levels()
                        .iter()
                        .any(|level| level.value.as_ref() == value.as_str())
                })
                .or_else(|| {
                    model
                        .default_effort_level()
                        .map(|effort| effort.value.to_string())
                }),
            speed: current.speed.filter(|speed| model.supports_speed(*speed)),
        },
        None => LanguageModelSelection {
            provider,
            model: model_name,
            enable_thinking: model.supports_thinking(),
            effort: model
                .default_effort_level()
                .map(|effort| effort.value.to_string()),
            speed: None,
        },
    }
}

impl AgentSettings {
    pub fn content_width(&self, agent_workspace: bool) -> Option<Pixels> {
        self.max_content_width.map(|panel| {
            if agent_workspace {
                self.workspace_content_width
            } else {
                panel
            }
        })
    }

    pub fn get_layout(cx: &App) -> WindowLayout {
        let store = cx.global::<SettingsStore>();
        let merged = store.merged_settings();
        let user_layout = store
            .raw_user_settings()
            .map(|u| PanelLayout::read_from(u.content.as_ref()))
            .unwrap_or_default();
        let merged_layout = PanelLayout::read_from(merged);

        if merged_layout.is_agent_layout() {
            return WindowLayout::Agent(Some(user_layout));
        }

        if merged_layout.is_editor_layout() {
            return WindowLayout::Editor(Some(user_layout));
        }

        WindowLayout::Custom(user_layout)
    }

    pub fn backfill_editor_layout(fs: Arc<dyn Fs>, cx: &App) {
        let user_layout = cx
            .global::<SettingsStore>()
            .raw_user_settings()
            .map(|u| PanelLayout::read_from(u.content.as_ref()))
            .unwrap_or_default();

        update_settings_file(fs, cx, move |settings, _cx| {
            PanelLayout::EDITOR.backfill_to(&user_layout, settings);
        });
    }

    pub fn set_layout(
        layout: WindowLayout,
        fs: Arc<dyn Fs>,
        cx: &App,
    ) -> oneshot::Receiver<anyhow::Result<()>> {
        let merged = PanelLayout::read_from(cx.global::<SettingsStore>().merged_settings());

        match layout {
            WindowLayout::Agent(None) => {
                update_settings_file_with_completion(fs, cx, move |settings, _cx| {
                    PanelLayout::AGENT.write_diff_to(&merged, settings);
                })
            }
            WindowLayout::Editor(None) => {
                update_settings_file_with_completion(fs, cx, move |settings, _cx| {
                    PanelLayout::EDITOR.write_diff_to(&merged, settings);
                })
            }
            WindowLayout::Agent(Some(saved))
            | WindowLayout::Editor(Some(saved))
            | WindowLayout::Custom(saved) => {
                update_settings_file_with_completion(fs, cx, move |settings, _cx| {
                    saved.write_to(settings);
                })
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxPermissions {
    /// Warn before approving domains and paths with confusable characters.
    pub warn_confusable_unicode: bool,
}

impl Default for SandboxPermissions {
    fn default() -> Self {
        Self {
            warn_confusable_unicode: true,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ToolPermissions {
    /// Global default permission when no tool-specific rules or patterns match.
    pub default: ToolPermissionMode,
    pub tools: collections::HashMap<Arc<str>, ToolRules>,
}

impl ToolPermissions {
    /// Returns all invalid regex patterns across all tools.
    pub fn invalid_patterns(&self) -> Vec<&InvalidRegexPattern> {
        self.tools
            .values()
            .flat_map(|rules| rules.invalid_patterns.iter())
            .collect()
    }

    /// Returns true if any tool has invalid regex patterns.
    pub fn has_invalid_patterns(&self) -> bool {
        self.tools
            .values()
            .any(|rules| !rules.invalid_patterns.is_empty())
    }
}

/// Represents a regex pattern that failed to compile.
#[derive(Clone, Debug)]
pub struct InvalidRegexPattern {
    /// The pattern string that failed to compile.
    pub pattern: String,
    /// Which rule list this pattern was in (e.g., "always_deny", "always_allow", "always_confirm").
    pub rule_type: String,
    /// The error message from the regex compiler.
    pub error: String,
}

#[derive(Clone, Debug, Default)]
pub struct ToolRules {
    pub default: Option<ToolPermissionMode>,
    pub always_allow: Vec<CompiledRegex>,
    pub always_deny: Vec<CompiledRegex>,
    pub always_confirm: Vec<CompiledRegex>,
    /// Patterns that failed to compile. If non-empty, tool calls should be blocked.
    pub invalid_patterns: Vec<InvalidRegexPattern>,
}

#[derive(Clone)]
pub struct CompiledRegex {
    pub pattern: String,
    pub case_sensitive: bool,
    pub regex: regex::Regex,
}

impl std::fmt::Debug for CompiledRegex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledRegex")
            .field("pattern", &self.pattern)
            .field("case_sensitive", &self.case_sensitive)
            .finish()
    }
}

impl CompiledRegex {
    pub fn new(pattern: &str, case_sensitive: bool) -> Option<Self> {
        Self::try_new(pattern, case_sensitive).ok()
    }

    pub fn try_new(pattern: &str, case_sensitive: bool) -> Result<Self, regex::Error> {
        let regex = regex::RegexBuilder::new(pattern)
            .case_insensitive(!case_sensitive)
            .build()?;
        Ok(Self {
            pattern: pattern.to_string(),
            case_sensitive,
            regex,
        })
    }

    pub fn is_match(&self, input: &str) -> bool {
        self.regex.is_match(input)
    }
}

impl Settings for AgentSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let mut agent = content.agent.clone().unwrap();
        let mut tool_permissions = compile_tool_permissions(agent.tool_permissions.take());
        for tool in agent.disabled_ide_tools_from_legacy_profile() {
            // Both allow and confirm patterns outrank the per-tool default.
            // A disabled tool must stay denied even with a matching pattern.
            let rules = tool_permissions.tools.entry(Arc::from(tool)).or_default();
            rules.default = Some(ToolPermissionMode::Deny);
            rules.always_allow.clear();
            rules.always_confirm.clear();
        }
        let threads_sidebar = agent.threads_sidebar.unwrap();
        Self {
            enabled: agent.enabled.unwrap(),
            button: agent.button.unwrap(),
            dock: agent.dock.unwrap(),
            max_idle_retained_threads: agent.max_idle_retained_threads.unwrap(),
            threads_sidebar: ThreadsSidebarSettings {
                auto_open: threads_sidebar.auto_open.unwrap(),
                position: threads_sidebar.position.unwrap(),
                // Clamped once here so that every reader gets a width the sidebar can
                // actually hold, rather than each call site having to remember to.
                default_width: threads_sidebar
                    .default_width
                    .unwrap()
                    .into_gpui()
                    .clamp(THREADS_LIST_MIN_WIDTH, THREADS_LIST_MAX_WIDTH),
            },
            default_width: agent.default_width.unwrap().into_gpui(),
            default_height: agent.default_height.unwrap().into_gpui(),
            max_content_width: agent
                .limit_content_width
                .unwrap()
                .then(|| agent.max_content_width.unwrap().into_gpui().max(px(320.))),
            workspace_content_width: agent
                .workspace_content_width
                .unwrap()
                .into_gpui()
                .max(px(320.)),
            flexible: agent.flexible.unwrap(),
            default_model: agent.default_model,
            prompt_enhancer_model: agent.prompt_enhancer_model,
            prompt_predictions: agent.prompt_predictions.unwrap_or_default(),
            prompt_enhancer_context: agent.prompt_enhancer_context.unwrap_or(true),
            commit_message_include_project_rules: agent
                .commit_message_include_project_rules
                .unwrap(),
            commit_message_model: agent.commit_message_model,
            commit_message_instructions: agent.commit_message_instructions,
            thread_summary_model: agent.thread_summary_model,
            favorite_models: agent.favorite_models,
            notify_when_agent_waiting: agent.notify_when_agent_waiting.unwrap(),
            play_sound_when_agent_done: agent.play_sound_when_agent_done.unwrap_or_default(),
            prevent_idle_sleep: agent.prevent_idle_sleep.unwrap(),
            single_file_review: agent.single_file_review.unwrap(),
            model_parameters: agent.model_parameters,
            enable_feedback: agent.enable_feedback.unwrap(),
            expand_edit_card: agent.expand_edit_card.unwrap(),
            expand_terminal_card: agent.expand_terminal_card.unwrap(),
            terminal_init_command: agent
                .terminal_init_command
                .filter(|command| !command.trim().is_empty()),
            thinking_display: agent.thinking_display.unwrap(),
            cancel_generation_on_terminal_stop: agent.cancel_generation_on_terminal_stop.unwrap(),
            use_modifier_to_send: agent.use_modifier_to_send.unwrap(),
            message_editor_min_lines: agent.message_editor_min_lines.unwrap(),
            show_turn_stats: agent.show_turn_stats.unwrap(),
            auto_load_images: agent.auto_load_images.unwrap_or(true),
            show_merge_conflict_indicator: agent.show_merge_conflict_indicator.unwrap(),
            tool_permissions,
            sandbox_permissions: compile_sandbox_permissions(agent.sandbox_permissions),
        }
    }
}

fn compile_sandbox_permissions(
    content: Option<settings::SandboxPermissionsContent>,
) -> SandboxPermissions {
    SandboxPermissions {
        warn_confusable_unicode: content
            .and_then(|settings| settings.warn_confusable_unicode)
            .unwrap_or(true),
    }
}

fn compile_tool_permissions(content: Option<settings::ToolPermissionsContent>) -> ToolPermissions {
    let Some(content) = content else {
        return ToolPermissions::default();
    };

    let tools = content
        .tools
        .into_iter()
        .map(|(tool_name, rules_content)| {
            let mut invalid_patterns = Vec::new();

            let (always_allow, allow_errors) = compile_regex_rules(
                rules_content.always_allow.map(|v| v.0).unwrap_or_default(),
                "always_allow",
            );
            invalid_patterns.extend(allow_errors);

            let (always_deny, deny_errors) = compile_regex_rules(
                rules_content.always_deny.map(|v| v.0).unwrap_or_default(),
                "always_deny",
            );
            invalid_patterns.extend(deny_errors);

            let (always_confirm, confirm_errors) = compile_regex_rules(
                rules_content
                    .always_confirm
                    .map(|v| v.0)
                    .unwrap_or_default(),
                "always_confirm",
            );
            invalid_patterns.extend(confirm_errors);

            // Log invalid patterns for debugging. Users will see an error when they
            // attempt to use a tool with invalid patterns in their settings.
            for invalid in &invalid_patterns {
                log::error!(
                    "Invalid regex pattern in tool_permissions for '{}' tool ({}): '{}' - {}",
                    tool_name,
                    invalid.rule_type,
                    invalid.pattern,
                    invalid.error,
                );
            }

            let rules = ToolRules {
                // Preserve tool-specific default; None means fall back to global default at decision time
                default: rules_content.default,
                always_allow,
                always_deny,
                always_confirm,
                invalid_patterns,
            };
            (tool_name, rules)
        })
        .collect();

    ToolPermissions {
        default: content.default.unwrap_or_default(),
        tools,
    }
}

fn compile_regex_rules(
    rules: Vec<settings::ToolRegexRule>,
    rule_type: &str,
) -> (Vec<CompiledRegex>, Vec<InvalidRegexPattern>) {
    let mut compiled = Vec::new();
    let mut errors = Vec::new();

    for rule in rules {
        if rule.pattern.is_empty() {
            errors.push(InvalidRegexPattern {
                pattern: rule.pattern,
                rule_type: rule_type.to_string(),
                error: "empty regex patterns are not allowed".to_string(),
            });
            continue;
        }
        let case_sensitive = rule.case_sensitive.unwrap_or(false);
        match CompiledRegex::try_new(&rule.pattern, case_sensitive) {
            Ok(regex) => compiled.push(regex),
            Err(error) => {
                errors.push(InvalidRegexPattern {
                    pattern: rule.pattern,
                    rule_type: rule_type.to_string(),
                    error: error.to_string(),
                });
            }
        }
    }

    (compiled, errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, UpdateGlobal, px};
    use serde_json::json;
    use settings::{ToolPermissionMode, ToolPermissionsContent};

    #[gpui::test]
    fn auxiliary_models_require_an_explicit_selection(cx: &mut App) {
        let mut store = SettingsStore::test(cx);
        let defaults = store.get::<AgentSettings>(None);
        assert!(defaults.default_model.is_none());
        assert!(defaults.prompt_enhancer_model.is_none());
        assert!(defaults.commit_message_model.is_none());
        assert!(defaults.thread_summary_model.is_none());
        assert!(defaults.prompt_predictions.model.is_none());
        store
            .set_user_settings(
                r#"{"agent":{
            "default_model":{"provider":"ollama","model":"local-default"},
            "thread_summary_model":{"provider":"ollama","model":"summary"},
            "commit_message_model":{"provider":"ollama","model":"commit"}
        }}"#,
                cx,
            )
            .expect("independent model choices");
        let configured = store.get::<AgentSettings>(None);
        assert_eq!(
            configured.default_model.as_ref().expect("default").model,
            "local-default"
        );
        assert_eq!(
            configured
                .thread_summary_model
                .as_ref()
                .expect("summary")
                .model,
            "summary"
        );
        assert_eq!(
            configured
                .commit_message_model
                .as_ref()
                .expect("commit")
                .model,
            "commit"
        );
        assert!(configured.prompt_enhancer_model.is_none());
        store
            .set_user_settings("{}", cx)
            .expect("clear user selection");
        assert!(store.get::<AgentSettings>(None).default_model.is_none());
    }

    #[gpui::test]
    fn legacy_profile_only_contributes_restrictions_without_rewriting_user_data(cx: &mut App) {
        let mut store = SettingsStore::test(cx);
        let original = json!({"agent":{
            "default_profile":"personal",
            "profiles":{
                "personal":{
                    "name":"Personal",
                    "default_model":{"provider":"ollama","model":"old-profile"},
                    "tools":{"browser":false,"ssh":true,"unused_tool":false},
                    "tool_permissions":{"default":"allow","tools":{
                        "java_context":{"default_mode":"deny"},
                        "ssh":{"always_allow":[{"pattern":".*"}]}
                    }},
                    "enable_all_context_servers":true
                },
                "write":{"tools":{"database":false}}
            },
            "sandbox_permissions":{"allow_unsandboxed":true,"allow_all_hosts":true},
            "auto_compact":{"enabled":true},
            "subagent_model":{"provider":"ollama","model":"old-child"}
        }});
        for _ in 0..2 {
            store
                .set_user_settings(&original.to_string(), cx)
                .expect("legacy settings");
            let settings = store.get::<AgentSettings>(None);
            assert!(settings.default_model.is_none());
            assert!(settings.sandbox_permissions.warn_confusable_unicode);
            let permissions = &settings.tool_permissions;
            assert_eq!(permissions.default, ToolPermissionMode::Confirm);
            assert_eq!(permissions.tools.len(), 2);
            for tool in ["browser", "java_context"] {
                let rules = permissions.tools.get(tool).expect("explicit restriction");
                assert_eq!(rules.default, Some(ToolPermissionMode::Deny));
                assert!(rules.always_allow.is_empty());
            }
        }
        let updated = store
            .new_text_for_update(original.to_string(), |settings| {
                settings.agent.get_or_insert_default().button = Some(false);
            })
            .expect("unrelated settings edit");
        let updated: serde_json::Value =
            settings::parse_json_with_comments(&updated).expect("settings");
        let mut expected = original;
        expected["agent"]["button"] = json!(false);
        assert_eq!(updated, expected);
    }

    #[test]
    fn test_compiled_regex_case_insensitive() {
        let regex = CompiledRegex::new("rm\\s+-rf", false).unwrap();
        assert!(regex.is_match("rm -rf /"));
        assert!(regex.is_match("RM -RF /"));
        assert!(regex.is_match("Rm -Rf /"));
    }

    #[test]
    fn test_compiled_regex_case_sensitive() {
        let regex = CompiledRegex::new("DROP\\s+TABLE", true).unwrap();
        assert!(regex.is_match("DROP TABLE users"));
        assert!(!regex.is_match("drop table users"));
    }

    #[test]
    fn test_invalid_regex_returns_none() {
        let result = CompiledRegex::new("[invalid(regex", false);
        assert!(result.is_none());
    }

    #[gpui::test]
    fn test_tool_details_are_opt_in_independently(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);
        for (content, edit, terminal) in [
            (r#"{"agent": {}}"#, false, false),
            (r#"{"agent": {"expand_edit_card": true}}"#, true, false),
            (r#"{"agent": {"expand_terminal_card": true}}"#, false, true),
        ] {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(content, cx)
                    .expect("load display preferences");
            });
            let settings = AgentSettings::get_global(cx);
            assert_eq!(settings.expand_edit_card, edit);
            assert_eq!(settings.expand_terminal_card, terminal);
        }
    }

    #[gpui::test]
    fn test_prevent_idle_sleep_defaults_to_true_and_follows_user_settings(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);
        assert!(AgentSettings::get_global(cx).prevent_idle_sleep);

        for (content, expected) in [
            (r#"{"agent": {"prevent_idle_sleep": false}}"#, false),
            (r#"{"agent": {"prevent_idle_sleep": true}}"#, true),
            (r#"{"agent": {"prevent_idle_sleep": null}}"#, true),
            (r#"{"agent": {}}"#, true),
        ] {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(content, cx)
                    .expect("user settings should load");
            });
            assert_eq!(
                AgentSettings::get_global(cx).prevent_idle_sleep,
                expected,
                "{content}"
            );
        }
    }

    #[gpui::test]
    fn test_load_settings_from_inline_assistant_users(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        AgentSettings::register(cx);

        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{"agent":{
                        "default_model": {"provider": "anthropic", "model": "chosen-model"},
                        "inline_assistant_model": {"provider": "openai", "model": "old-model"},
                        "inline_alternatives": [{"provider": "openai", "model": "old-model"}],
                        "inline_assistant_use_streaming_tools": true
                    }}"#,
                    cx,
                )
                .expect("legacy agent settings should load");
        });
        let model = AgentSettings::get_global(cx)
            .default_model
            .as_ref()
            .expect("default model");
        assert_eq!(model.model, "chosen-model");
    }

    #[gpui::test]
    fn chat_width_limits_follow_the_active_surface(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);
        for (content, panel, workspace) in [
            ("{}", Some(px(850.)), Some(px(788.))),
            (
                r#"{"agent":{"max_content_width":640,"workspace_content_width":1152}}"#,
                Some(px(640.)),
                Some(px(1152.)),
            ),
            (
                r#"{"agent":{"max_content_width":5,"workspace_content_width":0}}"#,
                Some(px(320.)),
                Some(px(320.)),
            ),
            (
                r#"{"agent":{"limit_content_width":false,"workspace_content_width":480}}"#,
                None,
                None,
            ),
        ] {
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(content, cx).expect("user settings");
            });
            let settings = AgentSettings::get_global(cx);
            assert_eq!(settings.content_width(false), panel);
            assert_eq!(settings.content_width(true), workspace);
        }
    }

    #[gpui::test]
    fn test_threads_sidebar_settings(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        for (content, expected_position, expected_width) in [
            (r#"{}"#, SidebarDockPosition::Right, px(300.)),
            (
                r#"{ "agent": { "threads_sidebar": { "position": "right", "default_width": 360 } } }"#,
                SidebarDockPosition::Right,
                px(360.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "position": "left" } } }"#,
                SidebarDockPosition::Left,
                px(300.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "default_width": 360 } } }"#,
                SidebarDockPosition::Right,
                px(360.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "position": null, "default_width": null } } }"#,
                SidebarDockPosition::Right,
                px(300.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": null } }"#,
                SidebarDockPosition::Right,
                px(300.),
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "default_width": 5 } } }"#,
                SidebarDockPosition::Right,
                THREADS_LIST_MIN_WIDTH,
            ),
            (
                r#"{ "agent": { "threads_sidebar": { "default_width": 5000 } } }"#,
                SidebarDockPosition::Right,
                THREADS_LIST_MAX_WIDTH,
            ),
        ] {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(content, cx)
                    .expect("user settings load");
            });
            let settings = AgentSettings::get_global(cx);
            assert_eq!(
                settings.threads_sidebar.position, expected_position,
                "{content}"
            );
            assert_eq!(
                settings.threads_sidebar.default_width, expected_width,
                "{content}"
            );
            assert_eq!(
                settings.sidebar_side(),
                match expected_position {
                    SidebarDockPosition::Left => SidebarSide::Left,
                    SidebarDockPosition::Right => SidebarSide::Right,
                },
                "{content}"
            );
            assert_eq!(settings.default_width, px(640.), "{content}");
            assert!(settings.threads_sidebar.auto_open, "{content}");
        }

        for (value, expected) in [("false", false), ("true", true), ("null", true)] {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(
                        &format!(r#"{{"agent":{{"threads_sidebar":{{"auto_open":{value}}}}}}}"#),
                        cx,
                    )
                    .expect("user settings load");
            });
            assert_eq!(
                AgentSettings::get_global(cx).threads_sidebar.auto_open,
                expected
            );
        }
    }

    #[gpui::test]
    fn test_threads_sidebar_settings_edit_and_reset_clears_legacy_keys(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        #[derive(Clone, Copy)]
        enum Field {
            Position,
            DefaultWidth,
            AutoOpen,
        }

        let cases = [
            (Field::Position, "sidebar_side"),
            (Field::DefaultWidth, "threads_sidebar_default_width"),
            (Field::AutoOpen, "threads_sidebar_auto_open"),
        ];

        let content = r#"
            {
                // This comment and the unrelated setting should survive edits.
                "agent": {
                    "sidebar_side": "right",
                    "threads_sidebar_default_width": 420,
                    "threads_sidebar_auto_open": true,
                    "threads_sidebar": {
                        "position": "left",
                        "default_width": 360,
                        "auto_open": false
                    }
                },
                "unrelated": { "keep": true }
            }
        "#;

        for (field, legacy_key) in cases {
            let mut rewrite = |old_text: String, set_value: bool| {
                SettingsStore::update_global(cx, |store, _| {
                    store
                        .new_text_for_update(old_text, |settings| {
                            let agent = settings.agent.get_or_insert_default();
                            match field {
                                Field::Position => agent.set_threads_sidebar_position(
                                    set_value.then_some(SidebarDockPosition::Right),
                                ),
                                Field::DefaultWidth => agent.set_threads_sidebar_default_width(
                                    set_value.then_some(500.0.into()),
                                ),
                                Field::AutoOpen => {
                                    agent.set_threads_sidebar_auto_open(set_value.then_some(true))
                                }
                            }
                        })
                        .expect("settings update should succeed")
                })
            };
            let assert_legacy_edit = |text: &str| {
                let value: serde_json_lenient::Value =
                    serde_json_lenient::from_str(text).expect("rewritten settings are valid");
                let agent = value
                    .get("agent")
                    .and_then(serde_json_lenient::Value::as_object)
                    .expect("agent settings should remain an object");
                assert!(
                    !agent.contains_key(legacy_key),
                    "{legacy_key} was not removed"
                );
                for sibling in [
                    "sidebar_side",
                    "threads_sidebar_default_width",
                    "threads_sidebar_auto_open",
                ] {
                    if sibling != legacy_key {
                        assert!(agent.contains_key(sibling), "{sibling} was not preserved");
                    }
                }
                assert_eq!(
                    value
                        .get("unrelated")
                        .and_then(serde_json_lenient::Value::as_object)
                        .and_then(|object| object.get("keep"))
                        .and_then(serde_json_lenient::Value::as_bool),
                    Some(true)
                );
                assert!(text.contains("This comment and the unrelated setting"));
            };

            let reset_text = rewrite(content.to_string(), false);
            assert_legacy_edit(&reset_text);
            let set_text = rewrite(content.to_string(), true);
            assert_legacy_edit(&set_text);
            let reset_after_set_text = rewrite(set_text, false);
            assert_legacy_edit(&reset_after_set_text);

            let expected_width = match field {
                Field::DefaultWidth => px(300.),
                Field::Position | Field::AutoOpen => px(360.),
            };
            let expected_position = match field {
                Field::Position => SidebarDockPosition::Right,
                Field::DefaultWidth | Field::AutoOpen => SidebarDockPosition::Left,
            };
            let expected_auto_open = matches!(field, Field::AutoOpen);
            for rewritten in [reset_text, reset_after_set_text] {
                SettingsStore::update_global(cx, |store, cx| {
                    let result = store.set_user_settings(&rewritten, cx);
                    assert!(result.parse_error().is_none(), "settings should parse");
                });
                let settings = AgentSettings::get_global(cx);
                assert_eq!(settings.threads_sidebar.position, expected_position);
                assert_eq!(settings.threads_sidebar.default_width, expected_width);
                assert_eq!(settings.threads_sidebar.auto_open, expected_auto_open);
            }
        }
    }

    #[gpui::test]
    fn test_max_idle_retained_threads_defaults_to_five_and_follows_user_settings(
        cx: &mut gpui::App,
    ) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        assert_eq!(
            AgentSettings::get_global(cx).max_idle_retained_threads,
            5,
            "default.json supplies the retained thread limit"
        );

        for (content, expected) in [
            (r#"{ "agent": { "max_idle_retained_threads": 0 } }"#, 0),
            (r#"{ "agent": { "max_idle_retained_threads": 12 } }"#, 12),
            (r#"{ "agent": { "max_idle_retained_threads": null } }"#, 5),
            (r#"{ "agent": {} }"#, 5),
        ] {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(content, cx)
                    .expect("user settings should load");
            });
            assert_eq!(
                AgentSettings::get_global(cx).max_idle_retained_threads,
                expected,
                "{content}"
            );
        }
    }

    #[gpui::test]
    fn test_terminal_init_command_filters_empty_without_trimming(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        SettingsStore::update_global(cx, |store, cx| {
            let new_text = store
                .new_text_for_update("{}".to_string(), |settings| {
                    settings.agent.get_or_insert_default().terminal_init_command =
                        Some(" claude --resume ".to_string());
                })
                .unwrap();
            assert!(
                new_text.contains(r#""terminal_init_command": " claude --resume ""#),
                "updated settings JSON should include terminal_init_command, got {new_text}"
            );
            store.set_user_settings(&new_text, cx).unwrap();
        });
        assert_eq!(
            AgentSettings::get_global(cx)
                .terminal_init_command
                .as_deref(),
            Some(" claude --resume ")
        );

        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{ "agent": { "terminal_init_command": "   " } }"#, cx)
                .unwrap();
        });
        assert!(
            AgentSettings::get_global(cx)
                .terminal_init_command
                .is_none()
        );

        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{ "agent": { "terminal_init_command": null } }"#, cx)
                .unwrap();
        });
        assert!(
            AgentSettings::get_global(cx)
                .terminal_init_command
                .is_none()
        );
    }

    #[test]
    fn test_tool_permissions_parsing() {
        let json = json!({
            "tools": {
                "terminal": {
                    "default": "allow",
                    "always_deny": [
                        { "pattern": "rm\\s+-rf" }
                    ],
                    "always_allow": [
                        { "pattern": "^git\\s" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal_rules = permissions.tools.get("terminal").unwrap();
        assert_eq!(terminal_rules.default, Some(ToolPermissionMode::Allow));
        assert_eq!(terminal_rules.always_deny.len(), 1);
        assert_eq!(terminal_rules.always_allow.len(), 1);
        assert!(terminal_rules.always_deny[0].is_match("rm -rf /"));
        assert!(terminal_rules.always_allow[0].is_match("git status"));
    }

    #[test]
    fn test_tool_rules_default() {
        let json = json!({
            "tools": {
                "edit_file": {
                    "default": "deny"
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let rules = permissions.tools.get("edit_file").unwrap();
        assert_eq!(rules.default, Some(ToolPermissionMode::Deny));
    }

    #[test]
    fn test_tool_permissions_empty() {
        let permissions = compile_tool_permissions(None);
        assert!(permissions.tools.is_empty());
        assert_eq!(permissions.default, ToolPermissionMode::Confirm);
    }

    #[test]
    fn test_sandbox_permissions_empty() {
        let permissions = compile_sandbox_permissions(None);
        assert_eq!(permissions, SandboxPermissions::default());
        // The confusable-Unicode warning is a safety net, so it's on by default.
        assert!(permissions.warn_confusable_unicode);
    }

    #[test]
    fn test_sandbox_permissions_warn_confusable_unicode_can_be_disabled() {
        let content: settings::SandboxPermissionsContent =
            serde_json::from_value(json!({ "warn_confusable_unicode": false })).unwrap();
        let permissions = compile_sandbox_permissions(Some(content));
        assert!(!permissions.warn_confusable_unicode);

        // Omitting the key keeps the warning enabled.
        let content: settings::SandboxPermissionsContent =
            serde_json::from_value(json!({})).unwrap();
        let permissions = compile_sandbox_permissions(Some(content));
        assert!(permissions.warn_confusable_unicode);
    }

    #[test]
    fn test_tool_rules_default_returns_confirm() {
        let default_rules = ToolRules::default();
        assert_eq!(default_rules.default, None);
        assert!(default_rules.always_allow.is_empty());
        assert!(default_rules.always_deny.is_empty());
        assert!(default_rules.always_confirm.is_empty());
    }

    #[test]
    fn test_tool_permissions_with_multiple_tools() {
        let json = json!({
            "tools": {
                "terminal": {
                    "default": "allow",
                    "always_deny": [{ "pattern": "rm\\s+-rf" }]
                },
                "edit_file": {
                    "default": "confirm",
                    "always_deny": [{ "pattern": "\\.env$" }]
                },
                "delete_path": {
                    "default": "deny"
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        assert_eq!(permissions.tools.len(), 3);

        let terminal = permissions.tools.get("terminal").unwrap();
        assert_eq!(terminal.default, Some(ToolPermissionMode::Allow));
        assert_eq!(terminal.always_deny.len(), 1);

        let edit_file = permissions.tools.get("edit_file").unwrap();
        assert_eq!(edit_file.default, Some(ToolPermissionMode::Confirm));
        assert!(edit_file.always_deny[0].is_match("secrets.env"));

        let delete_path = permissions.tools.get("delete_path").unwrap();
        assert_eq!(delete_path.default, Some(ToolPermissionMode::Deny));
    }

    #[test]
    fn test_tool_permissions_with_all_rule_types() {
        let json = json!({
            "tools": {
                "terminal": {
                    "always_deny": [{ "pattern": "rm\\s+-rf" }],
                    "always_confirm": [{ "pattern": "sudo\\s" }],
                    "always_allow": [{ "pattern": "^git\\s+status" }]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal = permissions.tools.get("terminal").unwrap();
        assert_eq!(terminal.always_deny.len(), 1);
        assert_eq!(terminal.always_confirm.len(), 1);
        assert_eq!(terminal.always_allow.len(), 1);

        assert!(terminal.always_deny[0].is_match("rm -rf /"));
        assert!(terminal.always_confirm[0].is_match("sudo apt install"));
        assert!(terminal.always_allow[0].is_match("git status"));
    }

    #[test]
    fn test_invalid_regex_is_tracked_and_valid_ones_still_compile() {
        let json = json!({
            "tools": {
                "terminal": {
                    "always_deny": [
                        { "pattern": "[invalid(regex" },
                        { "pattern": "valid_pattern" }
                    ],
                    "always_allow": [
                        { "pattern": "[another_bad" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal = permissions.tools.get("terminal").unwrap();

        // Valid patterns should still be compiled
        assert_eq!(terminal.always_deny.len(), 1);
        assert!(terminal.always_deny[0].is_match("valid_pattern"));

        // Invalid patterns should be tracked (order depends on processing order)
        assert_eq!(terminal.invalid_patterns.len(), 2);

        let deny_invalid = terminal
            .invalid_patterns
            .iter()
            .find(|p| p.rule_type == "always_deny")
            .expect("should have invalid pattern from always_deny");
        assert_eq!(deny_invalid.pattern, "[invalid(regex");
        assert!(!deny_invalid.error.is_empty());

        let allow_invalid = terminal
            .invalid_patterns
            .iter()
            .find(|p| p.rule_type == "always_allow")
            .expect("should have invalid pattern from always_allow");
        assert_eq!(allow_invalid.pattern, "[another_bad");

        // ToolPermissions helper methods should work
        assert!(permissions.has_invalid_patterns());
        assert_eq!(permissions.invalid_patterns().len(), 2);
    }

    #[test]
    fn test_deny_takes_precedence_over_allow_and_confirm() {
        let json = json!({
            "tools": {
                "terminal": {
                    "default": "allow",
                    "always_deny": [{ "pattern": "dangerous" }],
                    "always_confirm": [{ "pattern": "dangerous" }],
                    "always_allow": [{ "pattern": "dangerous" }]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));
        let terminal = permissions.tools.get("terminal").unwrap();

        assert!(
            terminal.always_deny[0].is_match("run dangerous command"),
            "Deny rule should match"
        );
        assert!(
            terminal.always_allow[0].is_match("run dangerous command"),
            "Allow rule should also match (but deny takes precedence at evaluation time)"
        );
        assert!(
            terminal.always_confirm[0].is_match("run dangerous command"),
            "Confirm rule should also match (but deny takes precedence at evaluation time)"
        );
    }

    #[test]
    fn test_confirm_takes_precedence_over_allow() {
        let json = json!({
            "tools": {
                "terminal": {
                    "default": "allow",
                    "always_confirm": [{ "pattern": "risky" }],
                    "always_allow": [{ "pattern": "risky" }]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));
        let terminal = permissions.tools.get("terminal").unwrap();

        assert!(
            terminal.always_confirm[0].is_match("do risky thing"),
            "Confirm rule should match"
        );
        assert!(
            terminal.always_allow[0].is_match("do risky thing"),
            "Allow rule should also match (but confirm takes precedence at evaluation time)"
        );
    }

    #[test]
    fn test_regex_matches_anywhere_in_string_not_just_anchored() {
        let json = json!({
            "tools": {
                "terminal": {
                    "always_deny": [
                        { "pattern": "rm\\s+-rf" },
                        { "pattern": "/etc/passwd" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));
        let terminal = permissions.tools.get("terminal").unwrap();

        assert!(
            terminal.always_deny[0].is_match("echo hello && rm -rf /"),
            "Should match rm -rf in the middle of a command chain"
        );
        assert!(
            terminal.always_deny[0].is_match("cd /tmp; rm -rf *"),
            "Should match rm -rf after semicolon"
        );
        assert!(
            terminal.always_deny[1].is_match("cat /etc/passwd | grep root"),
            "Should match /etc/passwd in a pipeline"
        );
        assert!(
            terminal.always_deny[1].is_match("vim /etc/passwd"),
            "Should match /etc/passwd as argument"
        );
    }

    #[test]
    fn test_fork_bomb_pattern_matches() {
        let fork_bomb_regex = CompiledRegex::new(r":\(\)\{\s*:\|:&\s*\};:", false).unwrap();
        assert!(
            fork_bomb_regex.is_match(":(){ :|:& };:"),
            "Should match the classic fork bomb"
        );
        assert!(
            fork_bomb_regex.is_match(":(){ :|:&};:"),
            "Should match fork bomb without spaces"
        );
    }

    #[test]
    fn test_compiled_regex_stores_case_sensitivity() {
        let case_sensitive = CompiledRegex::new("test", true).unwrap();
        let case_insensitive = CompiledRegex::new("test", false).unwrap();

        assert!(case_sensitive.case_sensitive);
        assert!(!case_insensitive.case_sensitive);
    }

    #[test]
    fn test_invalid_regex_is_skipped_not_fail() {
        let json = json!({
            "tools": {
                "terminal": {
                    "always_deny": [
                        { "pattern": "[invalid(regex" },
                        { "pattern": "valid_pattern" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal = permissions.tools.get("terminal").unwrap();
        assert_eq!(terminal.always_deny.len(), 1);
        assert!(terminal.always_deny[0].is_match("valid_pattern"));
    }

    #[test]
    fn test_unconfigured_tool_not_in_permissions() {
        let json = json!({
            "tools": {
                "terminal": {
                    "default": "allow"
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        assert!(permissions.tools.contains_key("terminal"));
        assert!(!permissions.tools.contains_key("edit_file"));
        assert!(!permissions.tools.contains_key("fetch"));
    }

    #[test]
    fn test_always_allow_pattern_only_matches_specified_commands() {
        // Reproduces user-reported bug: when always_allow has pattern "^echo\s",
        // only "echo hello" should be allowed, not "git status".
        //
        // User config:
        //   always_allow_tool_actions: false
        //   tool_permissions.tools.terminal.always_allow: [{ pattern: "^echo\\s" }]
        let json = json!({
            "tools": {
                "terminal": {
                    "always_allow": [
                        { "pattern": "^echo\\s" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal = permissions.tools.get("terminal").unwrap();

        // Verify the pattern was compiled
        assert_eq!(
            terminal.always_allow.len(),
            1,
            "Should have one always_allow pattern"
        );

        // Verify the pattern matches "echo hello"
        assert!(
            terminal.always_allow[0].is_match("echo hello"),
            "Pattern ^echo\\s should match 'echo hello'"
        );

        // Verify the pattern does NOT match "git status"
        assert!(
            !terminal.always_allow[0].is_match("git status"),
            "Pattern ^echo\\s should NOT match 'git status'"
        );

        // Verify the pattern does NOT match "echoHello" (no space)
        assert!(
            !terminal.always_allow[0].is_match("echoHello"),
            "Pattern ^echo\\s should NOT match 'echoHello' (requires whitespace)"
        );

        assert_eq!(
            terminal.default, None,
            "default should be None when not specified"
        );
    }

    #[test]
    fn test_empty_regex_pattern_is_invalid() {
        let json = json!({
            "tools": {
                "terminal": {
                    "always_allow": [
                        { "pattern": "" }
                    ],
                    "always_deny": [
                        { "case_sensitive": true }
                    ],
                    "always_confirm": [
                        { "pattern": "" },
                        { "pattern": "valid_pattern" }
                    ]
                }
            }
        });

        let content: ToolPermissionsContent = serde_json::from_value(json).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        let terminal = permissions.tools.get("terminal").unwrap();

        assert_eq!(terminal.always_allow.len(), 0);
        assert_eq!(terminal.always_deny.len(), 0);
        assert_eq!(terminal.always_confirm.len(), 1);
        assert!(terminal.always_confirm[0].is_match("valid_pattern"));

        assert_eq!(terminal.invalid_patterns.len(), 3);
        for invalid in &terminal.invalid_patterns {
            assert_eq!(invalid.pattern, "");
            assert!(invalid.error.contains("empty"));
        }
    }

    #[test]
    fn test_default_json_tool_permissions_parse() {
        let default_json = include_str!("../../../assets/settings/default.json");
        let value: serde_json_lenient::Value = serde_json_lenient::from_str(default_json).unwrap();
        let agent = value
            .get("agent")
            .expect("default.json should have 'agent' key");
        let tool_permissions_value = agent
            .get("tool_permissions")
            .expect("agent should have 'tool_permissions' key");

        let content: ToolPermissionsContent =
            serde_json_lenient::from_value(tool_permissions_value.clone()).unwrap();
        let permissions = compile_tool_permissions(Some(content));

        assert_eq!(permissions.default, ToolPermissionMode::Confirm);

        assert!(
            permissions.tools.is_empty(),
            "default.json should not have any active tool-specific rules, found: {:?}",
            permissions.tools.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_tool_permissions_explicit_global_default() {
        let json_allow = json!({
            "default": "allow"
        });
        let content: ToolPermissionsContent = serde_json::from_value(json_allow).unwrap();
        let permissions = compile_tool_permissions(Some(content));
        assert_eq!(permissions.default, ToolPermissionMode::Allow);

        let json_deny = json!({
            "default": "deny"
        });
        let content: ToolPermissionsContent = serde_json::from_value(json_deny).unwrap();
        let permissions = compile_tool_permissions(Some(content));
        assert_eq!(permissions.default, ToolPermissionMode::Deny);
    }

    #[gpui::test]
    fn test_get_layout(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        let layout = AgentSettings::get_layout(cx);
        let WindowLayout::Editor(Some(user_layout)) = layout else {
            panic!("expected Editor(Some), got {:?}", layout);
        };
        assert_eq!(user_layout, PanelLayout::default());

        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{ "agent": { "dock": "right" } }"#, cx)
                .unwrap();
        });

        let layout = AgentSettings::get_layout(cx);
        let WindowLayout::Editor(Some(user_layout)) = layout else {
            panic!("expected Editor(Some), got {:?}", layout);
        };
        assert_eq!(user_layout.agent_dock, Some(DockPosition::Right));
        assert_eq!(user_layout.threads_sidebar_position, None);
        assert_eq!(user_layout.project_panel_dock, None);
        assert_eq!(user_layout.outline_panel_dock, None);
        assert_eq!(user_layout.collaboration_panel_dock, None);
        assert_eq!(user_layout.git_panel_dock, None);

        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "agent": { "dock": "right" },
                        "project_panel": { "dock": "right" }
                    }"#,
                    cx,
                )
                .unwrap();
        });

        let layout = AgentSettings::get_layout(cx);
        let WindowLayout::Custom(user_layout) = layout else {
            panic!("expected Custom, got {:?}", layout);
        };
        assert_eq!(user_layout.agent_dock, Some(DockPosition::Right));
        assert_eq!(user_layout.project_panel_dock, Some(DockSide::Right));
    }

    #[gpui::test]
    fn test_set_layout_round_trip(cx: &mut gpui::App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        project::DisableAiSettings::register(cx);
        AgentSettings::register(cx);

        // User has a custom layout: agent on the right with project panel
        // also on the right. This doesn't match either preset.
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "agent": { "dock": "right" },
                        "project_panel": { "dock": "right" }
                    }"#,
                    cx,
                )
                .unwrap();
        });

        let original = AgentSettings::get_layout(cx);
        let WindowLayout::Custom(ref original_user_layout) = original else {
            panic!("expected Custom, got {:?}", original);
        };
        assert_eq!(original_user_layout.agent_dock, Some(DockPosition::Right));
        assert_eq!(
            original_user_layout.project_panel_dock,
            Some(DockSide::Right)
        );
        assert_eq!(original_user_layout.outline_panel_dock, None);

        // Switch to the agent layout. This overwrites the user settings.
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                PanelLayout::AGENT.write_to(settings);
            });
        });

        let layout = AgentSettings::get_layout(cx);
        assert!(matches!(layout, WindowLayout::Agent(_)));

        // Restore the original custom layout.
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                original_user_layout.write_to(settings);
            });
        });

        // Should be back to the same custom layout.
        let restored = AgentSettings::get_layout(cx);
        let WindowLayout::Custom(restored_user_layout) = restored else {
            panic!("expected Custom, got {:?}", restored);
        };
        assert_eq!(restored_user_layout.agent_dock, Some(DockPosition::Right));
        assert_eq!(
            restored_user_layout.project_panel_dock,
            Some(DockSide::Right)
        );
        assert_eq!(restored_user_layout.outline_panel_dock, None);
    }

    #[gpui::test]
    async fn test_set_layout_minimal_diff(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        let custom_settings = r#"{
            "agent": { "dock": "left", "threads_sidebar": { "position": "left", "default_width": 360 } },
            "project_panel": { "dock": "right" }
        }"#;
        fs.save(
            paths::settings_file().as_path(),
            &custom_settings.into(),
            Default::default(),
        )
        .await
        .unwrap();

        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            project::DisableAiSettings::register(cx);
            AgentSettings::register(cx);

            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(custom_settings, cx).unwrap();
            });

            let layout = AgentSettings::get_layout(cx);
            assert!(matches!(layout, WindowLayout::Custom(_)));

            AgentSettings::set_layout(WindowLayout::editor(), fs.clone(), cx)
        })
        .await
        .ok();

        cx.run_until_parked();

        let written = fs.load(paths::settings_file().as_path()).await.unwrap();
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(&written, cx).unwrap();
            });

            let store = cx.global::<SettingsStore>();
            let user_layout = store
                .raw_user_settings()
                .map(|u| PanelLayout::read_from(u.content.as_ref()))
                .unwrap_or_default();

            assert_eq!(user_layout.agent_dock, Some(DockPosition::Right));
            assert_eq!(user_layout.project_panel_dock, Some(DockSide::Left));
            assert_eq!(
                user_layout.threads_sidebar_position,
                Some(SidebarDockPosition::Right)
            );
            assert_eq!(
                AgentSettings::get_global(cx).threads_sidebar.default_width,
                px(360.)
            );
            assert_eq!(user_layout.outline_panel_dock, None);
            assert_eq!(user_layout.collaboration_panel_dock, None);
            assert_eq!(user_layout.git_panel_dock, None);

            let layout = AgentSettings::get_layout(cx);
            assert!(matches!(layout, WindowLayout::Editor(_)));
        });
    }

    #[gpui::test]
    async fn test_backfill_editor_layout(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        // User has only customized project_panel to "right".
        fs.save(
            paths::settings_file().as_path(),
            &serde_json::json!({
                "project_panel": { "dock": "right" }
            })
            .to_string()
            .into(),
            Default::default(),
        )
        .await
        .unwrap();

        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            project::DisableAiSettings::register(cx);
            AgentSettings::register(cx);

            // Simulate pre-migration state: editor defaults (the old world).
            SettingsStore::update_global(cx, |store, cx| {
                store.update_default_settings(cx, |defaults| {
                    PanelLayout::EDITOR.write_to(defaults);
                });
            });

            // User has only customized project_panel to "right".
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(r#"{ "project_panel": { "dock": "right" } }"#, cx)
                    .unwrap();
            });

            // Run the one-time backfill while still on old defaults.
            AgentSettings::backfill_editor_layout(fs.clone(), cx);
        });

        cx.run_until_parked();

        // Read back the file and apply it.
        let written = fs.load(paths::settings_file().as_path()).await.unwrap();
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(&written, cx).unwrap();
            });

            // The user's project_panel=right should be preserved (they set it).
            // All other fields should now have the editor preset values
            // written into user settings.
            let store = cx.global::<SettingsStore>();
            let user_layout = store
                .raw_user_settings()
                .map(|u| PanelLayout::read_from(u.content.as_ref()))
                .unwrap_or_default();

            assert_eq!(user_layout.agent_dock, Some(DockPosition::Right));
            assert_eq!(user_layout.project_panel_dock, Some(DockSide::Right));
            assert_eq!(user_layout.outline_panel_dock, Some(DockSide::Left));
            assert_eq!(
                user_layout.collaboration_panel_dock,
                Some(DockPosition::Left)
            );
            assert_eq!(user_layout.git_panel_dock, Some(DockPosition::Left));

            let layout = AgentSettings::get_layout(cx);
            let WindowLayout::Custom(user_layout) = layout else {
                panic!(
                    "expected Custom (editor values override agent defaults), got {:?}",
                    layout
                );
            };
            assert_eq!(user_layout.agent_dock, Some(DockPosition::Right));
            assert_eq!(user_layout.project_panel_dock, Some(DockSide::Right));
        });
    }
}
