use crate::{TERMINAL_PERMISSION, ToolPermissionDecision};
use agent_settings::{AgentSettings, ToolPermissions};
use gpui::App;
use serde::{Deserialize, Serialize};
use settings::{Settings, ToolPermissionMode};
use shell_command_parser::extract_commands;
use util::shell::ShellKind;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SshAction {
    List,
    Browse,
    Read,
    Execute,
    Upload,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshInput {
    pub action: SshAction,
    /// Exact ID returned by list. Required for every action except list.
    pub server_id: Option<String>,
    /// Absolute remote directory (defaults to the shared starting directory), or file for read.
    pub path: Option<String>,
    /// Complete POSIX shell command for execute. No interactive input or TTY.
    pub command: Option<String>,
    /// For upload, a local path prefixed by the worktree name, e.g. my-project/dist.
    /// Copies the named file or folder itself, skipping existing files by default.
    pub local_path: Option<String>,
    /// Request replacement of conflicting files in this upload, subject to approval.
    pub replace: Option<bool>,
}

impl SshInput {
    pub fn is_valid(&self) -> bool {
        if self.action == SshAction::List {
            if self.server_id.is_some() || self.path.is_some() {
                return false;
            }
        } else if !self
            .server_id
            .as_deref()
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
        {
            return false;
        }
        let valid =
            |field: &str| !field.trim().is_empty() && field.len() <= 4096 && !field.contains('\0');
        self.path.as_deref().is_none_or(valid)
            && (self.action != SshAction::Read || self.path.is_some())
            && self.command.is_some() == (self.action == SshAction::Execute)
            && self.command.as_deref().is_none_or(|command| {
                !command.trim().is_empty() && command.len() <= 32 * 1024 && !command.contains('\0')
            })
            && self.local_path.is_some() == (self.action == SshAction::Upload)
            && self.local_path.as_deref().is_none_or(valid)
            && (self.action == SshAction::Upload || self.replace.is_none())
    }
}

/// The explicit grant replaces only the global confirm fallback. This decision can increase
/// the level of review, never lower the server's own pre-execution risk assessment.
pub fn ssh_permission(paths: &[String], command: Option<&str>, cx: &App) -> ToolPermissionDecision {
    use ToolPermissionDecision::{Allow, Confirm, Deny};

    let settings = &AgentSettings::get_global(cx).tool_permissions;
    let mut inputs = paths.to_vec();
    let mut decision = Allow;
    if let Some(command) = command {
        let mut commands = vec![command.to_owned()];
        commands.extend(extract_commands(command).unwrap_or_default());

        // Use the terminal's non-overridable checks for POSIX even on Windows. SSH scripts
        // get a separate full-text review, independent of local terminal shell restrictions.
        let hard_rules = ToolPermissions {
            default: ToolPermissionMode::Allow,
            ..Default::default()
        };
        if let denial @ Deny(_) = ToolPermissionDecision::from_input(
            TERMINAL_PERMISSION,
            &commands,
            &hard_rules,
            ShellKind::Posix,
        ) {
            return denial;
        }
        inputs.extend(commands);
    }
    let mut policy = settings.clone();
    if policy.default == ToolPermissionMode::Confirm {
        policy.default = ToolPermissionMode::Allow;
    }
    if command.is_some()
        && let Some(terminal) = settings.tools.get(TERMINAL_PERMISSION)
    {
        let mut restrictions = ToolPermissions {
            default: policy.default,
            ..Default::default()
        };
        restrictions.tools.insert("ssh".into(), terminal.clone());
        match ToolPermissionDecision::from_input("ssh", &inputs, &restrictions, ShellKind::Posix) {
            denial @ Deny(_) => return denial,
            Confirm => decision = Confirm,
            Allow => {}
        }
    }
    match ToolPermissionDecision::from_input("ssh", &inputs, &policy, ShellKind::Posix) {
        Allow => decision,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ToolPermissionDecision::*;
    use agent_settings::{CompiledRegex, InvalidRegexPattern, ToolRules};
    use gpui::TestAppContext;
    use settings::SettingsStore;

    #[gpui::test]
    fn ssh_permissions_check_real_commands_paths_and_built_in_denials(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            let mut settings = AgentSettings::get_global(cx).clone();
            let mut check = |default, rules: ToolRules, tool: &str, command| {
                settings.tool_permissions = ToolPermissions {
                    default,
                    ..Default::default()
                };
                settings.tool_permissions.tools.insert(tool.into(), rules);
                AgentSettings::override_global(settings.clone(), cx);
                ssh_permission(&["/tmp/app/public".into()], Some(command), cx)
            };
            assert_eq!(
                check(
                    ToolPermissionMode::Confirm,
                    ToolRules::default(),
                    "ssh",
                    "uptime"
                ),
                Allow
            );
            assert!(matches!(
                check(
                    ToolPermissionMode::Allow,
                    ToolRules::default(),
                    "ssh",
                    "true && rm -rf '/'"
                ),
                Deny(_)
            ));
            assert!(matches!(
                check(
                    ToolPermissionMode::Deny,
                    ToolRules::default(),
                    "ssh",
                    "uptime"
                ),
                Deny(_)
            ));
            for tool in ["ssh", "terminal"] {
                let mut rules = ToolRules::default();
                rules
                    .always_allow
                    .push(CompiledRegex::new(".*", false).expect("regex"));
                rules
                    .always_confirm
                    .push(CompiledRegex::new("^id$", false).expect("regex"));
                assert_eq!(
                    check(
                        ToolPermissionMode::Allow,
                        rules.clone(),
                        tool,
                        "uptime && id"
                    ),
                    Confirm
                );
                rules
                    .always_deny
                    .push(CompiledRegex::new("^whoami$", false).expect("regex"));
                assert!(matches!(
                    check(
                        ToolPermissionMode::Allow,
                        rules.clone(),
                        tool,
                        "id; 'whoami'"
                    ),
                    Deny(_)
                ));
                rules
                    .always_deny
                    .push(CompiledRegex::new("/public$", false).expect("regex"));
                assert!(matches!(
                    check(ToolPermissionMode::Allow, rules, tool, "uptime"),
                    Deny(_)
                ));
                let mut invalid = ToolRules::default();
                invalid.invalid_patterns.push(InvalidRegexPattern {
                    pattern: "[".into(),
                    rule_type: "always_deny".into(),
                    error: "invalid".into(),
                });
                assert!(matches!(
                    check(ToolPermissionMode::Allow, invalid, tool, "uptime"),
                    Deny(_)
                ));
            }
        });
    }

    #[test]
    fn ssh_request_cannot_grant_access_or_claim_approval() {
        for value in [
            r#"{"action":"execute","approved":true}"#,
            r#"{"action":"upload","include_sensitive":true}"#,
            r#"{"action":"list","risk":"safe"}"#,
        ] {
            assert!(serde_json::from_str::<SshInput>(value).is_err());
        }
        for value in [
            r#"{"action":"read","path":"/var/log/app.log"}"#,
            r#"{"action":"list","command":"id"}"#,
            r#"{"action":"execute","server_id":"host"}"#,
        ] {
            assert!(
                !serde_json::from_str::<SshInput>(value)
                    .expect("input")
                    .is_valid()
            );
        }
    }

    #[test]
    fn ssh_command_and_upload_parameters_cannot_be_combined() {
        let mut input = SshInput {
            action: SshAction::Execute,
            server_id: Some(uuid::Uuid::new_v4().to_string()),
            command: Some("printf ok".into()),
            path: Some("/tmp".into()),
            local_path: None,
            replace: None,
        };
        assert!(input.is_valid());
        input.replace = Some(true);
        assert!(!input.is_valid());
        input.action = SshAction::Upload;
        input.local_path = Some("project/artifact".into());
        assert!(!input.is_valid());
        input.command = None;
        assert!(input.is_valid());
        input.path = Some("/tmp\0other".into());
        assert!(!input.is_valid());
        input.path = Some("x".repeat(4097));
        assert!(!input.is_valid());
    }
}
