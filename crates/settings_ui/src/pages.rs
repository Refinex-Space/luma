mod agent_catalog;
mod audio_input_output_setup;
mod audio_test_window;
mod edit_prediction_provider_setup;
mod external_agents_page;
mod feature_flags;
mod git_prompt;
mod llm_providers_page;
mod mcp_servers_page;
mod native_runtimes_page;
mod skill_creator;
mod skills_setup;
mod tool_permissions_setup;

pub(crate) use agent_catalog::{AgentCatalog, AgentCatalogKind};
pub(crate) use audio_input_output_setup::{
    render_input_audio_device_dropdown, render_output_audio_device_dropdown,
};
pub(crate) use audio_test_window::open_audio_test_window;
pub(crate) use edit_prediction_provider_setup::render_edit_prediction_setup_page;
pub(crate) use external_agents_page::{
    CustomAgentForm, render_add_agent_popover, render_external_agents_page,
};
pub(crate) use feature_flags::render_feature_flags_page;
pub(crate) use git_prompt::GitPromptPages;
pub(crate) use llm_providers_page::{
    LlmProviderForm, render_add_llm_provider_popover, render_llm_providers_page,
};
pub(crate) use mcp_servers_page::{
    McpServerForm, render_add_server_popover, render_mcp_servers_page,
};
pub(crate) use native_runtimes_page::render_native_runtimes_page;
pub use skill_creator::SkillCreatorOpenMode;
pub(crate) use skill_creator::{
    SkillCreatorEvent, SkillCreatorPage, render_skill_creator_page, skill_url_from_clipboard,
};
#[cfg(test)]
pub(crate) use skills_setup::displayed_skills;
pub(crate) use skills_setup::{DeletedSkill, render_skills_setup_page};
#[cfg(test)]
pub(crate) use skills_setup::{copy_skill_share_link, trash_skill};
pub(crate) use tool_permissions_setup::render_tool_permissions_setup_page;

pub use tool_permissions_setup::render_terminal_tool_config;
