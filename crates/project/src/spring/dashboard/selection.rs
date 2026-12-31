use super::*;
use crate::{
    debugger::java,
    java_project::{JavaModule, JavaProjectSnapshot, JavaSemanticState},
    task_inventory::TaskSourceKind,
    trusted_worktrees::WorktreeTrustVersion,
};
use std::path::Path;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ServiceRoot {
    pub(super) path: PathBuf,
    pub(super) grant: WorktreeTrustVersion,
}

/// Binds a command to the imported application and its unexpanded definition.
/// A running instance may have different, session-only environment values.
#[derive(Clone, PartialEq, Eq)]
pub struct BootTarget {
    pub key: BootKey,
    pub source: PathBuf,
    module: PathBuf,
    pub(super) owner: ServiceRoot,
    definition: String,
    stored: String,
}

fn stored_definition(
    config: &BootConfig,
    required: Option<&Vec<String>>,
    saved: bool,
) -> Option<String> {
    let portable = config::for_storage(config, required);
    task::configuration_fingerprint((portable, saved)).log_err()
}

impl BootTarget {
    pub fn storage_key(&self) -> Option<String> {
        let digest = task::configuration_fingerprint((
            "spring-boot",
            &self.owner.path,
            &self.module,
            &self.source,
            &self.key.module,
            &self.key.main,
            self.key.origin,
            &self.key.name,
            &self.stored,
        ));
        digest.log_err()
    }

    pub fn root(&self) -> &Path {
        &self.owner.path
    }

    pub fn module_directory(&self) -> &Path {
        &self.module
    }

    pub fn application_name(&self) -> Option<&str> {
        (self.key.origin == BootOrigin::Project).then_some(self.key.name.as_str())
    }
}

impl SpringDashboard {
    pub(super) fn project_configurations(
        &self,
        tree: WorktreeId,
        project: &Project,
        cx: &App,
    ) -> Vec<task::DebugScenario> {
        let Some(inventory) = project.task_store().read(cx).task_inventory() else {
            return Vec::new();
        };
        let mut unique = BTreeMap::new();
        for (source, scenario) in inventory.read(cx).worktree_scenarios_from_settings(tree) {
            if !matches!(source,TaskSourceKind::Worktree { directory_in_worktree, .. }
                if directory_in_worktree.as_unix_str() == paths::local_settings_folder_name())
            {
                continue;
            }
            unique
                .entry(scenario.label.clone())
                .and_modify(|entry| *entry = None)
                .or_insert(Some(scenario));
        }
        unique
            .into_values()
            .flatten()
            .filter(java::is_application)
            .collect()
    }

    pub(super) fn project_configuration(
        &self,
        scenario: &task::DebugScenario,
        snapshot: &JavaProjectSnapshot,
        module: &JavaModule,
        main: &str,
        cx: &App,
    ) -> Option<BootConfig> {
        let mut config = config::from_scenario(scenario, module.name.as_deref()?, main)?;
        let directory = scenario.config["moduleDirectory"].as_str();
        if directory.is_some_and(|relative| snapshot.root.join(relative) != module.directory) {
            return None;
        }
        if let Some(version) = scenario.config["jdkVersion"].as_u64() {
            let selection = java::run_jdk_selection(
                snapshot,
                module,
                &java_runtime::jdk_settings(cx),
                &scenario.label,
            );
            let installed =
                java::application_jdk(&self.jdks, &selection, Some(version.try_into().ok()?))
                    .ok()?;
            config.jdk = Some(installed.home.clone());
        }
        Some(config)
    }

    pub fn inherited_jdk(&self, app: &BootApp, cx: &App) -> Option<&JdkInstallation> {
        let project = self.project.upgrade()?;
        let slot = project.read(cx).spring_project(app.key.tree)?;
        let module = slot.module(&app.source)?;
        let owner = slot.snapshot.module(&module.directory)?;
        let label = &app.key.name;
        let selected = java::run_jdk_selection(
            &slot.snapshot,
            owner,
            &java_runtime::jdk_settings(cx),
            label,
        );
        self.jdks.installation(selected.home.as_deref()?)
    }

    fn definition(&self, app: &BootApp, cx: &App) -> Option<BootTarget> {
        let key = &app.key;
        let project = self.project.upgrade()?;
        let project = project.read(cx);
        let root = self.roots.get(&key.tree)?;
        let slot = project.spring_project(key.tree)?;
        let module = slot.module(&app.source)?;
        if !module.boot || module.name != key.module || !self.same_access(key.tree, root, cx) {
            return None;
        }
        let required = self
            .saved
            .get(&key.tree)
            .and_then(|settings| settings.required.get(key));
        let definition =
            task::configuration_fingerprint((&app.config, required, self.saved(key))).log_err()?;
        Some(BootTarget {
            key: key.clone(),
            source: app.source.clone(),
            module: module.directory.clone(),
            owner: root.clone(),
            definition,
            stored: stored_definition(&app.config, required, self.saved(key))?,
        })
    }

    pub fn target(&self, app: &BootApp, cx: &App) -> Option<BootTarget> {
        if app.state.active() {
            let run = self.runs.get(&app.key)?;
            return (run.app.generation == app.generation
                && self.same_access(app.key.tree, &run.target.owner, cx))
            .then(|| run.target.clone());
        }
        self.definition(app, cx)
    }

    fn same_access(&self, tree: WorktreeId, expected: &ServiceRoot, cx: &App) -> bool {
        let Some(project) = self.project.upgrade() else {
            return false;
        };
        let project = project.read(cx);
        let Some(trust) = TrustedWorktrees::try_get_global(cx) else {
            return false;
        };
        let Some(worktree) = project.worktree_for_id(tree, cx) else {
            return false;
        };
        let worktree = worktree.read(cx);
        !self.closed
            && project.is_local()
            && !project.is_shared()
            && !project.is_read_only(cx)
            && worktree.is_visible()
            && worktree.is_local()
            && worktree.abs_path().as_ref() == expected.path
            && self.roots.get(&tree) == Some(expected)
            && trust
                .read(cx)
                .worktree_trust_version(&project.worktree_store(), tree, cx)
                == Some(expected.grant)
    }

    /// An indexing gap suspends a draft. Losing its grant or replacing the
    /// module invalidates it, even if the owner reappears at the same path.
    pub fn refreshing(&self, target: &BootTarget, cx: &App) -> bool {
        let tree = target.key.tree;
        if !self.same_access(tree, &target.owner, cx) {
            return false;
        }
        let Some(project) = self.project.upgrade() else {
            return false;
        };
        let project = project.read(cx);
        match project.java_semantic_state(tree, None) {
            JavaSemanticState::Loading | JavaSemanticState::AwaitingBuildSync => return true,
            JavaSemanticState::Ready(_) => {}
            _ => return false,
        }
        let Some(slot) = project.spring_project(tree) else {
            return false;
        };
        let Some(module) = slot.snapshot.module(&target.module) else {
            return false;
        };
        if module.name.as_deref() != Some(target.key.module.as_str()) {
            return false;
        }
        matches!(
            slot.status,
            SpringStatus::Importing | SpringStatus::Starting | SpringStatus::Indexing
        ) || slot.pending_modules.contains(&target.key.module)
    }

    pub fn is_current(&self, target: &BootTarget, cx: &App) -> bool {
        self.same_access(target.key.tree, &target.owner, cx)
            && self
                .declarations(cx)
                .get(&target.key)
                .and_then(|app| self.definition(app, cx))
                .as_ref()
                == Some(target)
    }

    pub fn for_source(&self, tree: WorktreeId, path: &Path, cx: &App) -> Option<BootApp> {
        let entries = self.apps(cx);
        let mut matching = entries
            .into_iter()
            .filter(|app| app.key.tree == tree && app.source == path && app.key.is_default());
        let entry = matching.next()?;
        matching.next().is_none().then_some(entry)
    }

    pub fn for_module(
        &self,
        tree: WorktreeId,
        module: &str,
        source: Option<&Path>,
        cx: &App,
    ) -> Option<BootApp> {
        let mut applications = self
            .apps(cx)
            .into_iter()
            .filter(|app| app.key.tree == tree && app.key.module == module && app.key.is_default());
        let first = applications.next()?;
        let Some(second) = applications.next() else {
            return Some(first);
        };
        // A controller can identify its module, but cannot choose between
        // several Boot entry points. A main-class row can disambiguate them.
        let path = source?;
        let mut matching = [first, second]
            .into_iter()
            .chain(applications)
            .filter(|app| app.source == path);
        let entry = matching.next()?;
        matching.next().is_none().then_some(entry)
    }

    pub fn for_application(
        &self,
        tree: WorktreeId,
        scenario: &task::DebugScenario,
        cx: &App,
    ) -> Option<BootApp> {
        if !self
            .project_configurations(tree, self.project.upgrade()?.read(cx), cx)
            .iter()
            .any(|current| current == scenario)
        {
            return None;
        }
        let mut matching = self.apps(cx).into_iter().filter(|app| {
            app.key.tree == tree
                && app.key.origin == BootOrigin::Project
                && app.key.name == scenario.label.as_ref()
                && scenario.config["mainClass"] == app.key.main
                && scenario.config["projectName"] == app.key.module
        });
        let entry = matching.next()?;
        matching.next().is_none().then_some(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[gpui::test]
    async fn spring_boundary_pending_actions_cannot_cross_a_same_path_regrant(
        cx: &mut gpui::TestAppContext,
    ) {
        check_regrant(cx)
            .await
            .expect("Stale actions and permissions");
    }

    async fn check_regrant(cx: &mut gpui::TestAppContext) -> Result<()> {
        use crate::trusted_worktrees::{self, PathTrust};
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            trusted_worktrees::init(Default::default(), cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        let root = Path::new(util::path!("/services"));
        fs.insert_tree(root, serde_json::json!({"pom.xml":""}))
            .await;
        let project = Project::test_with_worktree_trust(fs, [root], cx).await;
        let (tree, store, trust) = project.read_with(cx, |project, cx| {
            let tree = project
                .visible_worktrees(cx)
                .next()
                .context("worktree")?
                .read(cx)
                .id();
            anyhow::Ok((
                tree,
                project.worktree_store(),
                TrustedWorktrees::try_get_global(cx).context("trust")?,
            ))
        })?;
        let grant =
            |trusted: &mut trusted_worktrees::TrustedWorktreesStore,
             cx: &mut Context<trusted_worktrees::TrustedWorktreesStore>| {
                trusted.trust(
                    &store,
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                );
            };
        trust.update(cx, grant);
        let dashboard = project.update(cx, |project, cx| project.spring_dashboard(cx));
        cx.run_until_parked();
        let (old, lease) = dashboard.read_with(cx, |dashboard, cx| {
            let owner = dashboard.roots.get(&tree).context("access")?.clone();
            ensure!(dashboard.same_access(tree, &owner, cx));
            let lease = std::sync::Arc::downgrade(
                &dashboard.access.get(&tree).context("write scope")?.writes,
            );
            anyhow::Ok((owner, lease))
        })?;
        trust.update(cx, |trusted, cx| {
            trusted.restrict(
                store.downgrade(),
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            );
            grant(trusted, cx);
        });
        cx.run_until_parked();
        dashboard.read_with(cx, |dashboard, cx| {
            let current = dashboard.roots.get(&tree).context("new grant")?;
            ensure!(current.path == old.path && dashboard.same_access(tree, current, cx));
            ensure!(!dashboard.same_access(tree, &old, cx) && lease.upgrade().is_none());
            anyhow::Ok(())
        })
    }

    #[test]
    fn spring_boundary_storage_identity_matches_reopened_session_values() {
        let mut original = BootConfig::default();
        original.env.insert("REGION".into(), "local".into());
        original.env.insert("TEAM".into(), String::new());
        let mut reopened = original.clone();
        reopened.env.insert("REGION".into(), String::new());
        let required = vec!["REGION".into()];
        let previous = stored_definition(&original, None, true).expect("saved");
        let current = stored_definition(&reopened, Some(&required), true).expect("reopened");
        assert_eq!(previous, current);
        assert_ne!(
            stored_definition(&reopened, None, true).as_ref(),
            Some(&current)
        );
        reopened.profiles.push("qa".into());
        assert_ne!(
            stored_definition(&reopened, Some(&required), true).as_ref(),
            Some(&current)
        );
    }
}
