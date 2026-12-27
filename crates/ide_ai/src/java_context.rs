use crate::ToolPermissionDecision;
#[cfg(any(unix, test))]
use anyhow::{Result, ensure};
#[cfg(any(unix, test))]
use gpui::Entity;
#[cfg(any(unix, test))]
use project::{Project, WorktreeId, java_context::Session};

use agent_settings::AgentSettings;
use gpui::App;
use project::java_context::{Operation, Page, Query};
use settings::Settings as _;
use std::collections::BTreeSet;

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

#[cfg(any(unix, test))]
fn java_context_extra_confirmation(query: &Query, page: &Page, cx: &App) -> bool {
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

#[cfg(any(unix, test))]
/// A client cannot change projects by choosing a different root in a tool call.
pub struct Grant {
    pub root: String,
    tree: WorktreeId,
    session: Session,
}

#[cfg(any(unix, test))]
impl Grant {
    pub fn new(project: &Entity<Project>, root: String, cx: &mut App) -> Result<Self> {
        let session = Session::new(project);
        ensure!(!root.contains('/'), "Invalid root");
        let tree = session.authorized_tree(&root, cx)?;
        Ok(Self {
            root,
            tree,
            session,
        })
    }

    pub fn current(&self, cx: &mut App) -> bool {
        self.session
            .authorized_tree(&self.root, cx)
            .is_ok_and(|tree| tree == self.tree)
    }

    pub fn policy(&self, query: &Query, cx: &mut App) -> Result<ToolPermissionDecision> {
        ensure!(
            query.path.split('/').next() == Some(self.root.as_str()) && self.current(cx),
            "Unshared Java worktree"
        );
        Ok(java_context_permission(query, None, cx))
    }

    pub async fn lookup(
        &self,
        query: Query,
        confirmed: bool,
        cx: &mut gpui::AsyncApp,
    ) -> Result<Page> {
        let allowed = |cx: &mut App| match self.policy(&query, cx) {
            Ok(ToolPermissionDecision::Allow) => true,
            Ok(ToolPermissionDecision::Confirm) => confirmed,
            _ => false,
        };
        ensure!(cx.update(allowed), "java_context_permission_denied");
        let page = cx
            .update(|cx| self.session.query(query.clone(), cx))
            .await?;
        ensure!(
            cx.update(|cx| allowed(cx)
                && self.session.current(&page, cx)
                && match java_context_permission(&query, Some(&page), cx) {
                    ToolPermissionDecision::Allow => true,
                    ToolPermissionDecision::Confirm =>
                        confirmed && !java_context_extra_confirmation(&query, &page, cx),
                    ToolPermissionDecision::Deny(_) => false,
                }),
            "java_context_permission_denied"
        );
        Ok(page)
    }
}

#[cfg(test)]
mod unused;

#[cfg(all(test, target_os = "macos"))]
mod live;
