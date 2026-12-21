use super::{
    Config, Connection, NativeProvider,
    wire::{Rejection, Wire},
};
use acp_thread::{AcpThread, SubmissionId, ThreadStatus};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, Entity, PromptButton, PromptLevel, Task, WeakEntity, Window};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{cell::Cell, path::Path, rc::Rc};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NativePermissionMode {
    #[default]
    ReadOnly,
    WorkspaceWrite,
    AutoReview,
    FullAccess,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Policy {
    workspace: bool,
    auto_review: bool,
    full_access: bool,
}

pub(super) struct SessionPermissions {
    policy: Policy,
    selected: Cell<NativePermissionMode>,
    revision: Cell<u64>,
}

impl SessionPermissions {
    pub(super) fn new(policy: Policy) -> Self {
        Self {
            policy,
            selected: Cell::default(),
            revision: Cell::default(),
        }
    }

    pub(super) fn mode(&self) -> NativePermissionMode {
        self.selected.get()
    }
}

#[derive(Clone)]
pub struct NativePermissions {
    thread: WeakEntity<AcpThread>,
    policy: Policy,
    selected: NativePermissionMode,
    revision: u64,
    submission: Option<SubmissionId>,
    idle: bool,
}

impl NativePermissions {
    pub fn for_thread(thread: &Entity<AcpThread>, cx: &App) -> Option<Self> {
        let current = thread.read(cx);
        let connection = current.connection().clone().downcast::<Connection>()?;
        let sessions = connection.sessions.borrow();
        let session = sessions.get(current.session_id())?;
        if connection.provider != NativeProvider::Codex
            || connection.closed.get()
            || connection.project != current.project().downgrade()
            || session.thread.entity_id() != thread.entity_id()
        {
            return None;
        }
        let permissions = &session.config.permissions;
        Some(Self {
            thread: thread.downgrade(),
            policy: permissions.policy,
            selected: permissions.mode(),
            revision: permissions.revision.get(),
            submission: current.latest_submission_id(),
            idle: current.status() == ThreadStatus::Idle
                && !current.has_unsettled_submissions()
                && !current.is_waiting_for_confirmation()
                && !current.is_observation_closed()
                && !session.commands.is_closed()
                && !session.trust.revoked.is_closed(),
        })
    }

    pub fn selected(&self) -> NativePermissionMode {
        self.selected
    }

    pub fn is_idle(&self) -> bool {
        self.idle
    }

    pub fn supports(&self, mode: NativePermissionMode) -> bool {
        match mode {
            NativePermissionMode::ReadOnly => true,
            NativePermissionMode::WorkspaceWrite => self.policy.workspace,
            NativePermissionMode::AutoReview => self.policy.auto_review,
            NativePermissionMode::FullAccess => self.policy.full_access,
        }
    }

    fn validate(&self, mode: NativePermissionMode, cx: &mut App) -> Result<Rc<Config>> {
        let message = ui::t("This session changed. Open the permissions menu again.");
        let thread = self.thread.upgrade().context(message)?;
        let current = Self::for_thread(&thread, cx).context(message)?;
        ensure!(
            current.is_idle()
                && current.supports(mode)
                && current.revision == self.revision
                && current.submission == self.submission,
            message
        );
        let thread = thread.read(cx);
        let connection = thread
            .connection()
            .clone()
            .downcast::<Connection>()
            .context(message)?;
        let sessions = connection.sessions.borrow();
        let session = sessions.get(thread.session_id()).context(message)?;
        session.check(cx)?;
        Ok(session.config.clone())
    }

    pub fn request_change(
        mut self,
        mode: NativePermissionMode,
        window: &mut Window,
        cx: &mut App,
        composer_is_idle: impl Fn(&mut App) -> bool + 'static,
    ) -> Task<Result<()>> {
        if self.selected == mode || !self.idle || !composer_is_idle(cx) {
            return Task::ready(Ok(()));
        }
        let config = match self.validate(mode, cx) {
            Ok(config) => config,
            Err(error) => return Task::ready(Err(error)),
        };
        // Invalidate older menus and outstanding confirmations, even if this request is cancelled.
        self.revision = self.revision.wrapping_add(1);
        config.permissions.revision.set(self.revision);
        if mode != NativePermissionMode::FullAccess {
            config.permissions.selected.set(mode);
            cx.notify(self.thread.entity_id());
            return Task::ready(Ok(()));
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            ui::t("Allow full access for this Codex session?"),
            Some(ui::t("Codex can run commands, read, change or delete files outside the workspace, and send data over the internet without asking first. This applies to new turns in this session until you change permissions or close the session.")),
            &[
                PromptButton::cancel(ui::t("Cancel")),
                PromptButton::new(ui::t("Enable Full Access")),
            ],
            cx,
        );
        cx.spawn(async move |cx| {
            if !matches!(answer.await, Ok(1)) {
                return Ok(());
            }
            cx.update(|cx| {
                if composer_is_idle(cx) {
                    let config = self.validate(mode, cx)?;
                    config.permissions.selected.set(mode);
                    config
                        .permissions
                        .revision
                        .set(self.revision.wrapping_add(1));
                    cx.notify(self.thread.entity_id());
                }
                Ok(())
            })
        })
    }
}

pub(super) async fn load(wire: &mut Wire, cwd: &Path, session_id: &str) -> Result<Policy> {
    let policy = async {
        let requirements = wire.call("configRequirements/read", Value::Null).await?;
        let profiles = wire
            .call("permissionProfile/list", json!({"cwd":cwd}))
            .await?;
        let features = match wire
            .call("experimentalFeature/list", json!({"threadId":session_id}))
            .await
        {
            Ok(features) => features,
            Err(error) if error.is::<Rejection>() => Value::Null,
            Err(error) => return Err(error),
        };
        Ok(Policy::from_server(&requirements, &profiles, &features))
    }
    .await;
    match policy {
        Err(error) if error.is::<Rejection>() => Ok(Policy::default()),
        policy => policy,
    }
}

fn full_access_policy() -> Value {
    // "never" also suppresses interactive browser and app prompts.
    json!({"granular": {
        "sandbox_approval":false, "rules":false, "skill_approval":false,
        "request_permissions":false, "mcp_elicitations":true
    }})
}

impl Policy {
    fn from_server(requirements: &Value, profiles: &Value, features: &Value) -> Self {
        let Some(rules) = requirements.get("requirements") else {
            return Self::default();
        };
        let permits = |key: &str, value: Value| {
            rules.is_null()
                || rules.get(key).is_some_and(|allowed| {
                    allowed.is_null()
                        || allowed.as_array().is_some_and(|list| list.contains(&value))
                })
        };
        let profile = |id: &str| {
            let mut matches = profiles["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|item| item["id"] == id);
            matches.next().is_some_and(|item| item["allowed"] == true)
                && matches.next().is_none()
                && (rules.is_null()
                    || rules
                        .get("allowedPermissionProfiles")
                        .is_some_and(|selection| selection.is_null() || selection[id] == true))
        };
        // Older managed servers do not advertise allowed reviewers. The opening
        // handshake proves manual review, but cannot authorize automatic review.
        let manual = rules.get("allowedApprovalsReviewers").is_none()
            || permits("allowedApprovalsReviewers", json!("user"));
        let workspace = manual
            && profile(":workspace")
            && permits("allowedSandboxModes", json!("workspace-write"))
            && permits("allowedApprovalPolicies", json!("on-request"));
        let mut guardian = features["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|feature| feature["name"] == "guardian_approval");
        let auto_review = workspace
            && permits("allowedApprovalsReviewers", json!("auto_review"))
            && ["guardian_approval", "auto_review"].iter().all(|key| {
                rules["featureRequirements"]
                    .get(*key)
                    .is_none_or(|value| value == true)
            })
            && guardian
                .next()
                .is_some_and(|feature| feature["enabled"] == true && feature["stage"] == "stable")
            && guardian.next().is_none();
        let full_access = manual
            && profile(":danger-full-access")
            && permits("allowedSandboxModes", json!("danger-full-access"))
            && permits("allowedApprovalPolicies", full_access_policy());
        Self {
            workspace,
            auto_review,
            full_access,
        }
    }
}

pub(super) fn apply_turn(input: &Value, params: &mut Value) -> Result<()> {
    use NativePermissionMode::*;
    ensure!(
        input.get("workspaceWrite").is_none(),
        "Unexpected Codex permission override"
    );
    let mode = input
        .get("permissionMode")
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()?
        .unwrap_or(ReadOnly);
    params["approvalPolicy"] = if mode == FullAccess {
        full_access_policy()
    } else {
        json!("on-request")
    };
    params["approvalsReviewer"] = if mode == AutoReview {
        "auto_review"
    } else {
        "user"
    }
    .into();
    params["sandboxPolicy"] = match mode {
        ReadOnly => json!({"type":"readOnly","networkAccess":false}),
        WorkspaceWrite | AutoReview => {
            json!({"type":"workspaceWrite","writableRoots":[],"networkAccess":false,"excludeTmpdirEnvVar":true,"excludeSlashTmp":true})
        }
        FullAccess => json!({"type":"dangerFullAccess"}),
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{NativePermissionMode::*, *};
    use crate::native::{
        Input, SessionInfo, codex, launch,
        tests::{open, trusted_fixture_project},
    };
    use acp_thread::{AgentConnection as _, AgentSessionConfigOptions};
    use agent_client_protocol::v2::schema as acp;
    use gpui::{TestAppContext, VisualTestContext};
    use project::trusted_worktrees::TrustedWorktrees;

    #[test]
    fn generic_configuration_cannot_grant_native_permissions() {
        let config = Config::new(NativeProvider::Codex, SessionInfo::default());
        for id in ["sandbox", "permissionMode"] {
            for policy in [
                "workspace-write",
                "auto_review",
                "auto-review",
                "full-access",
                "danger-full-access",
            ] {
                assert!(
                    config
                        .set(id, acp::SessionConfigOptionValue::id(policy))
                        .is_err(),
                    "{id} granted {policy}"
                );
            }
        }
        assert!(config.config_options().is_empty());
    }

    #[test]
    fn turn_and_steer_never_inherit_a_privileged_reviewer_or_sandbox_override() -> Result<()> {
        let mut params = json!({});
        for mode in [AutoReview, WorkspaceWrite, FullAccess, ReadOnly] {
            let input = json!({"permissionMode":mode, "content":[{"type":"text", "text":"hi"}]});
            apply_turn(&input, &mut params)?;
            assert_eq!(
                params["approvalsReviewer"],
                if mode == AutoReview {
                    "auto_review"
                } else {
                    "user"
                }
            );
            assert_eq!(
                params["approvalPolicy"],
                if mode == FullAccess {
                    json!({"granular":{"sandbox_approval":false, "rules":false, "skill_approval":false,
                    "request_permissions":false, "mcp_elicitations":true}})
                } else {
                    json!("on-request")
                }
            );
            assert_eq!(
                params["sandboxPolicy"],
                match mode {
                    ReadOnly => json!({"type":"readOnly", "networkAccess":false}),
                    WorkspaceWrite | AutoReview =>
                        json!({"type":"workspaceWrite", "writableRoots":[],
                    "networkAccess":false,"excludeTmpdirEnvVar":true,"excludeSlashTmp":true}),
                    FullAccess => json!({"type":"dangerFullAccess"}),
                }
            );
            let turn = codex::turn_params("thread", input.clone(), None)?;
            let steer = codex::turn_params("thread", input, Some("turn"))?;
            for key in ["approvalPolicy", "approvalsReviewer", "sandboxPolicy"] {
                assert_eq!(turn[key], params[key]);
                assert!(steer.get(key).is_none());
            }
        }
        for invalid in [
            json!({"permissionMode":true}),
            json!({"permissionMode":"danger-full-access"}),
            json!({"workspaceWrite":true}),
            json!({"permissionMode":"read-only", "workspaceWrite":true}),
        ] {
            assert!(apply_turn(&invalid, &mut params).is_err());
        }
        Ok(())
    }

    #[test]
    fn codex_modes_require_allowed_profiles_policies_and_runtime_features() {
        let profiles = json!({"data":[
            {"id":":workspace","allowed":true},
            {"id":":danger-full-access","allowed":true}
        ]});
        let features =
            json!({"data":[{"name":"guardian_approval","stage":"stable","enabled":true}]});
        let unlimited = json!({"requirements":null});
        let available = Policy::from_server(&unlimited, &profiles, &features);
        assert!(available.workspace && available.auto_review && available.full_access);
        for disabled in [
            Value::Null,
            json!({"data":[{"name":"guardian_approval","stage":"stable","enabled":false}]}),
        ] {
            let policy = Policy::from_server(&unlimited, &profiles, &disabled);
            assert!(policy.workspace && !policy.auto_review);
        }
        let denied = json!({"data":[{"id":":workspace","allowed":false},
            {"id":":danger-full-access","allowed":"true"}]});
        let unavailable = Policy::from_server(&unlimited, &denied, &features);
        assert!(!unavailable.workspace && !unavailable.auto_review && !unavailable.full_access);
        for invalid in [
            Value::Null,
            json!({}),
            json!({"requirements":[]}),
            json!({"requirements":{}}),
        ] {
            let policy = Policy::from_server(&invalid, &profiles, &features);
            assert!(!policy.workspace && !policy.auto_review && !policy.full_access);
        }
        let mut managed = json!({"requirements":{
            "allowedSandboxModes":["read-only","workspace-write","danger-full-access"],
            "allowedApprovalPolicies":["on-request"],"allowedPermissionProfiles":null
        }});
        let policy = Policy::from_server(&managed, &profiles, &features);
        assert!(policy.workspace && !policy.auto_review && !policy.full_access);
        managed["requirements"]["allowedApprovalsReviewers"] = json!(["user", "auto_review"]);
        assert!(Policy::from_server(&managed, &profiles, &features).auto_review);
        managed["requirements"]["featureRequirements"] = json!({"auto_review":false});
        assert!(!Policy::from_server(&managed, &profiles, &features).auto_review);
        managed["requirements"]["allowedPermissionProfiles"] = json!({":workspace":false});
        assert!(!Policy::from_server(&managed, &profiles, &features).workspace);
    }

    #[test]
    fn provider_data_never_selects_an_elevated_mode() -> Result<()> {
        for provider in NativeProvider::ALL {
            let info = serde_json::from_value(json!({
                "sessionId":"untrusted", "version":"test","capabilities":["sandbox"],
                "permissions":{"fullAccess":true}, "permissionMode":"full-access",
                "workspaceWrite":true
            }))?;
            let config = Config::new(provider, info);
            let input = Input::from_blocks(
                &[acp::ContentBlock::Text(acp::TextContent::new("hi"))],
                &config,
            )?;
            let input = serde_json::to_value(input)?;
            assert!(!config.permissions.policy.full_access);
            assert!(input.get("workspaceWrite").is_none());
            if provider == NativeProvider::Codex {
                assert_eq!(input["permissionMode"], "read-only");
            } else {
                assert!(input.get("permissionMode").is_none());
            }
        }
        Ok(())
    }

    #[gpui::test]
    async fn permission_prompts_are_invalidated_by_queue_changes_closure_and_revocation(
        cx: &mut TestAppContext,
    ) {
        let (project, dirs, trust) = trusted_fixture_project(cx).await;
        let connection = Rc::new(Connection {
            provider: NativeProvider::Codex,
            auth: Vec::new(),
            project: project.downgrade(),
            sessions: Default::default(),
            opening: Default::default(),
            closed: Cell::new(false),
        });
        let id = NativeProvider::Codex.session_key("thread-1").expect("id");
        let (driver, info) = open("delayed-stop", false, false).await.expect("fixture");
        let thread = cx
            .update(|cx| {
                connection.attach(
                    project.clone(),
                    dirs.clone(),
                    None,
                    id.clone(),
                    trust,
                    driver,
                    info,
                    cx,
                )
            })
            .expect("attach");
        let cx = cx.add_empty_window();
        let idle = Rc::new(Cell::new(true));
        let change = |thread: &Entity<AcpThread>, mode, cx: &mut VisualTestContext| {
            let idle = idle.clone();
            cx.update(|window, cx| {
                NativePermissions::for_thread(thread, cx)
                    .expect("permissions")
                    .request_change(mode, window, cx, move |_| idle.get())
            })
        };
        let selected = |thread: &Entity<AcpThread>, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                NativePermissions::for_thread(thread, cx)
                    .expect("permissions")
                    .selected()
            })
        };
        assert_eq!(selected(&thread, cx), ReadOnly);
        let request = change(&thread, FullAccess, cx);
        let send = thread.update(cx, |thread, cx| thread.send_raw("question", cx));
        cx.run_until_parked();
        change(&thread, WorkspaceWrite, cx).await.expect("busy");
        assert_eq!(selected(&thread, cx), ReadOnly);
        thread
            .update(cx, |thread, cx| thread.cancel(cx))
            .await
            .expect("stop");
        send.await.expect("prior submission");
        cx.simulate_prompt_answer(ui::t("Enable Full Access"));
        assert!(request.await.is_err());
        assert_eq!(selected(&thread, cx), ReadOnly);

        change(&thread, WorkspaceWrite, cx).await.expect("manual");
        change(&thread, AutoReview, cx).await.expect("automatic");
        assert_eq!(selected(&thread, cx), AutoReview);
        let request = change(&thread, FullAccess, cx);
        assert!(cx.has_pending_prompt());
        assert_eq!(selected(&thread, cx), AutoReview);
        cx.simulate_prompt_answer(ui::t("Cancel"));
        request.await.expect("cancel");
        assert_eq!(selected(&thread, cx), AutoReview);

        let request = change(&thread, FullAccess, cx);
        idle.set(false);
        cx.simulate_prompt_answer(ui::t("Enable Full Access"));
        request.await.expect("queued");
        assert_eq!(selected(&thread, cx), AutoReview);
        idle.set(true);

        let request = change(&thread, FullAccess, cx);
        change(&thread, ReadOnly, cx).await.expect("reset");
        cx.simulate_prompt_answer(ui::t("Enable Full Access"));
        assert!(request.await.is_err());
        assert_eq!(selected(&thread, cx), ReadOnly);

        let request = change(&thread, FullAccess, cx);
        cx.simulate_prompt_answer(ui::t("Enable Full Access"));
        request.await.expect("permit only on the mock session");
        assert_eq!(selected(&thread, cx), FullAccess);
        change(&thread, ReadOnly, cx).await.expect("reset");

        let request = change(&thread, FullAccess, cx);
        cx.update(|_, cx| connection.clone().close_session(&id, cx))
            .await
            .expect("close");
        let (driver, info) = open("history", true, false).await.expect("resume");
        let resumed = cx
            .update(|_, cx| {
                let trust = launch::Trust::new(&project, &dirs, cx)?;
                connection.attach(project, dirs, None, id.clone(), trust, driver, info, cx)
            })
            .expect("attach");
        cx.simulate_prompt_answer(ui::t("Enable Full Access"));
        assert!(request.await.is_err());
        assert_eq!(selected(&resumed, cx), ReadOnly);

        let request = change(&resumed, FullAccess, cx);
        cx.update(|_, cx| {
            TrustedWorktrees::try_get_global(cx)
                .expect("trust store")
                .update(cx, |trusted, cx| trusted.clear_trusted_paths(cx))
        });
        cx.simulate_prompt_answer(ui::t("Enable Full Access"));
        assert!(request.await.is_err());
        assert_eq!(selected(&resumed, cx), ReadOnly);
        cx.update(|_, cx| connection.close_session(&id, cx))
            .await
            .expect("close revoked session");
    }
}
