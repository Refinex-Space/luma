use crate::ToolPermissionDecision;
use crate::{AgentTool, ToolCallEventStream, ToolInput, ToolPermissionContext};
use agent_client_protocol::v2::schema as acp;
use agent_settings::AgentSettings;
use futures::FutureExt as _;
use gpui::{App, Entity, SharedString, Task, WeakEntity};
use project::java_context::{Operation, Page};
use project::{
    Project,
    java_context::{Query, Session},
};
use settings::Settings as _;
use std::{collections::BTreeSet, sync::Arc};

fn targets(query: &Query, page: Option<&Page>) -> Vec<String> {
    let mut paths = BTreeSet::from([query.path.as_str()]);
    if matches!(
        query.operation,
        Operation::Project
            | Operation::Modules
            | Operation::ModuleDependencies
            | Operation::Sdk
            | Operation::MavenModel
            | Operation::DependencyTree
            | Operation::ModuleImpact
            | Operation::DependencyImpact
    ) && let Some((root, _)) = query.path.split_once('/')
    {
        paths.insert(root);
    }
    if let Some(page) = page {
        for record in &page.records {
            paths.insert(&record.site.path);
            if let Some(target) = &record.related {
                paths.insert(&target.path);
            }
        }
    }
    paths
        .into_iter()
        .map(|path| format!("{} {path}", query.operation.key()))
        .collect()
}

/// A cross-module lookup can discover locations with stricter rules than
/// the input. Apply the same policy to both sides before releasing evidence.
pub fn java_context_permission(
    query: &Query,
    page: Option<&Page>,
    cx: &App,
) -> ToolPermissionDecision {
    // A confirm match on the input must not mask a default deny on an
    // unrelated target in a different module.
    let settings = AgentSettings::get_global(cx);
    let mut decision = ToolPermissionDecision::Allow;
    for path in targets(query, page) {
        match crate::decide_permission_from_settings("java_context", &[path], settings) {
            denied @ ToolPermissionDecision::Deny(_) => return denied,
            ToolPermissionDecision::Confirm => decision = ToolPermissionDecision::Confirm,
            ToolPermissionDecision::Allow => {}
        }
    }
    decision
}

pub(crate) fn java_context_extra_confirmation(query: &Query, page: &Page, cx: &App) -> bool {
    let Some(rules) = AgentSettings::get_global(cx)
        .tool_permissions
        .tools
        .get("java_context")
    else {
        return false;
    };
    let initial = targets(query, None);
    targets(query, Some(page)).iter().any(|target| {
        !initial.contains(target)
            && rules
                .always_confirm
                .iter()
                .any(|rule| rule.is_match(target))
    })
}

async fn authorize(
    events: &ToolCallEventStream,
    query: &Query,
    page: Option<&Page>,
    cx: &mut gpui::AsyncApp,
) -> Result<(), String> {
    let inputs = targets(query, page);
    let mut title = format!(
        "{} · {} · {}",
        ui::t("Java Project Context"),
        query.operation.key(),
        util::markdown::MarkdownInlineCode(&query.path)
    );
    if page.is_some() || inputs.len() > 1 {
        for target in &inputs {
            title.push('\n');
            title.push_str(&util::markdown::MarkdownInlineCode(target).to_string());
        }
    }
    let permission = cx.update(|cx| {
        events.authorize(
            title,
            ToolPermissionContext::new("java_context", inputs),
            cx,
        )
    });
    futures::select_biased! {
        _=events.cancelled_by_user().fuse()=>Err("java_context_cancelled".into()),
        decision=permission.fuse()=>decision.map_err(|_|"java_context_permission_denied".to_owned()),
    }
}

pub struct JavaContextTool {
    project: WeakEntity<Project>,
    session: Session,
}

impl JavaContextTool {
    pub fn new(project: &Entity<Project>) -> Self {
        Self {
            project: project.downgrade(),
            session: Session::new(project),
        }
    }
}

impl AgentTool for JavaContextTool {
    type Input = Query;
    type Output = String;
    const NAME: &'static str = "java_context";

    fn allow_in_restricted_mode() -> bool {
        false
    }
    fn kind() -> acp::ToolKind {
        acp::ToolKind::Search
    }
    fn initial_title(&self, input: Result<Query, serde_json::Value>, _: &mut App) -> SharedString {
        let title = ui::t("Java Project Context");
        match input {
            Ok(input) => format!("{title} · {}", input.operation.key()).into(),
            Err(_) => title.into(),
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Query>,
        events: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<String, String>> {
        cx.spawn(async move |cx| {
            let input = input
                .recv()
                .await
                .map_err(|_| "java_context_invalid_request".to_owned())?;
            input.validate().map_err(|e| e.to_string())?;
            let requested = cx.update(|cx| java_context_permission(&input, None, cx));
            if matches!(requested, ToolPermissionDecision::Deny(_)) {
                return Err("java_context_permission_denied".into());
            }
            let root = input
                .path
                .split('/')
                .next()
                .ok_or("java_context_invalid_request")?;
            let tree = cx
                .update(|cx| self.session.authorized_tree(root, cx))
                .map_err(|error| error.to_string())?;
            authorize(&events, &input, None, cx).await?;
            if !cx.update(|cx| {
                self.session
                    .authorized_tree(root, cx)
                    .is_ok_and(|current| current == tree)
            }) {
                return Err("java_context_stale".into());
            }
            let task = cx.update(|cx| self.session.query(input.clone(), cx));
            let page = futures::select_biased! {
                _=events.cancelled_by_user().fuse()=>return Err("java_context_cancelled".into()),
                result=task.fuse()=>result.map_err(|e|e.to_string())?,
            };
            let stricter = cx.update(|cx| {
                java_context_permission(&input, Some(&page), cx) == ToolPermissionDecision::Confirm
                    && (requested != ToolPermissionDecision::Confirm
                        || java_context_extra_confirmation(&input, &page, cx))
            });
            if stricter {
                authorize(&events, &input, Some(&page), cx).await?;
            }
            cx.update(|cx| {
                if matches!(
                    java_context_permission(&input, Some(&page), cx),
                    ToolPermissionDecision::Deny(_)
                ) {
                    return Err("java_context_permission_denied".into());
                }
                if events.was_cancelled_by_user()
                    || !self.session.current(&page, cx)
                    || self.session.authorized_tree(root, cx).ok() != Some(tree)
                {
                    return Err("java_context_stale".to_owned());
                }
                let project = self.project.upgrade().ok_or("java_context_stale")?;
                let project = project.read(cx);
                let locations = page
                    .records
                    .iter()
                    .flat_map(|record| std::iter::once(&record.site).chain(&record.related))
                    .filter_map(|site| {
                        let range = site.range?;
                        let path = project.find_project_path(&site.path, cx)?;
                        let absolute = project.absolute_path(&path, cx)?;
                        Some(
                            acp::ToolCallLocation::new(absolute)
                                .line(Some(range.start.line.saturating_add(1))),
                        )
                    })
                    .take(20)
                    .collect::<Vec<_>>();
                // Absolute locations stay in the editor. Only relative paths enter model context.
                events.update_fields(|update| update.locations(locations));
                serde_json::to_string(&page).map_err(|_| "java_context_unavailable".to_owned())
            })
        })
    }
}

#[cfg(test)]
mod unused;

#[cfg(test)]
mod tests {
    use super::*;
    use agent_settings::AgentSettings;
    use gpui::TestAppContext;
    use project::java_context::Operation;
    use settings::{Settings, ToolPermissionMode};

    #[gpui::test]
    async fn java_context_enforces_policy_before_project_access(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);
        let project = Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let tool = Arc::new(JavaContextTool::new(&project));
        assert!(!JavaContextTool::allow_in_restricted_mode());
        assert!(crate::ALL_TOOL_NAMES.contains(&JavaContextTool::NAME));
        for (mode, expected) in [
            (ToolPermissionMode::Deny, "java_context_permission_denied"),
            (ToolPermissionMode::Allow, "java_context_access_denied"),
        ] {
            let request = Query::new(Operation::Modules, "missing".into());
            let result = cx
                .update(|cx| {
                    let mut settings = AgentSettings::get_global(cx).clone();
                    settings.tool_permissions.default = mode;
                    AgentSettings::override_global(settings, cx);
                    tool.clone().run(
                        ToolInput::resolved(request),
                        ToolCallEventStream::test().0,
                        cx,
                    )
                })
                .await;
            assert_eq!(result.as_deref().expect_err("no worktree"), expected);
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod live;
