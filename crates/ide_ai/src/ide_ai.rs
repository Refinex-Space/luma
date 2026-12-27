pub mod browser;
pub mod global_skills;
pub mod history;
mod java_context;
#[cfg(unix)]
pub mod java_mcp;
pub mod outline;
pub mod pattern_extraction;
mod project_memory;
pub mod prompt_enhancer;
pub mod prompt_prediction;
mod ssh;
pub mod tool_permissions;

pub use global_skills::{
    create_remote_global_skill, global_skills_are_remote, load_remote_global_skills,
    observe_skills, refresh_skills, trash_remote_global_skill,
};
pub use history::{DbThread, DbThreadMetadata, LEGACY_AGENT_ID, LEGACY_AGENT_NAME, ThreadStore};
pub use java_context::java_context_permission;
pub use project_memory::project_memory_path;
pub use ssh::{SshAction, SshInput, ssh_permission};
pub use tool_permissions::{
    IDE_TOOL_PERMISSION_NAMES, TERMINAL_PERMISSION, ToolPermissionDecision,
    decide_permission_from_settings,
};
