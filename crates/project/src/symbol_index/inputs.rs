use super::*;
use crate::{
    WorktreeSettings,
    java_project::JavaSemanticState,
    trusted_worktrees::{PathTrust, WorktreeTrustVersion},
};
use settings::{Settings, SettingsLocation, SettingsStore};

#[derive(Clone)]
pub(super) struct AnalysisVersion {
    tree: WorktreeId,
    identity: gpui::EntityId,
    path: Arc<std::path::Path>,
    java: Arc<[(language::LanguageServerId, JavaSemanticState)]>,
    trust: Option<WorktreeTrustVersion>,
    live: Arc<AtomicBool>,
}

impl AnalysisVersion {
    fn trust(project: &Project, tree: WorktreeId, cx: &App) -> Option<WorktreeTrustVersion> {
        TrustedWorktrees::try_get_global(cx)?
            .read(cx)
            .worktree_trust_version(&project.worktree_store(), tree, cx)
    }

    fn java_states(
        project: &Project,
        tree: WorktreeId,
    ) -> impl Iterator<Item = (language::LanguageServerId, JavaSemanticState)> + '_ {
        project
            .java_projects_for_worktree(tree)
            .map(|(server, state)| (server, state.semantic_state(server)))
    }

    fn same_services(&self, project: &Project) -> bool {
        self.java
            .iter()
            .copied()
            .eq(Self::java_states(project, self.tree))
    }

    fn same_authority(&self, project: &Project, cx: &App) -> bool {
        project.worktree_for_id(self.tree, cx).is_some_and(|root| {
            root.entity_id() == self.identity
                && root.read(cx).is_visible()
                && root.read(cx).abs_path() == self.path
        }) && self.trust == Self::trust(project, self.tree, cx)
            && self.same_services(project)
    }

    pub(super) fn is_current(&self, project: &Project, cx: &App) -> bool {
        self.is_live() && self.same_authority(project, cx)
    }

    pub(super) fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    pub(super) fn retire(&self) {
        self.live.store(false, Ordering::Release);
    }
}

pub(super) struct RootInputs {
    pub(super) version: AnalysisVersion,
    global_policy: WorktreeSettings,
    settings: Vec<(Arc<RelPath>, ScopeSettings)>,
}

#[derive(PartialEq, Eq)]
struct ScopeSettings {
    policy: WorktreeSettings,
    cargo: Vec<(&'static str, serde_json::Value)>,
    overrides: Vec<(&'static str, serde_json::Value)>,
}

impl ScopeSettings {
    fn conditions(options: Option<&serde_json::Value>) -> Vec<(&'static str, serde_json::Value)> {
        let Some(options) = options else {
            return Vec::new();
        };
        // A resolver can correctly decline two configurations that still
        // require different answers from the server. Compare the inputs
        // before parsing. Do not retain environment or command arguments.
        [
            "/cargo/target",
            "/cargo/features",
            "/cargo/noDefaultFeatures",
            "/cargo/allTargets",
            "/cargo/cfgs",
            "/cargo.target",
            "/cargo.features",
            "/cargo.noDefaultFeatures",
            "/cargo.cfgs",
            "/rust-analyzer/cargo/target",
            "/rust-analyzer/cargo/features",
            "/rust-analyzer/cargo/noDefaultFeatures",
            "/rust-analyzer/cargo/cfgs",
        ]
        .into_iter()
        .filter_map(|field| Some((field, options.pointer(field)?.clone())))
        .collect()
    }

    fn read(location: SettingsLocation<'_>, cx: &App) -> Self {
        let settings = crate::lsp_store::language_server_settings_for(
            location,
            &lsp::LanguageServerName::new_static("rust-analyzer"),
            cx,
        );
        Self {
            policy: WorktreeSettings::get(Some(location), cx).clone(),
            cargo: Self::conditions(settings.and_then(|s| s.initialization_options.as_ref())),
            overrides: Self::conditions(settings.and_then(|s| s.settings.as_ref())),
        }
    }

    fn for_root(worktree_id: WorktreeId, cx: &App) -> Vec<(Arc<RelPath>, Self)> {
        let root = RelPath::empty_arc();
        let at = |path: &RelPath| Self::read(SettingsLocation { worktree_id, path }, cx);
        let mut scopes = vec![(root.clone(), at(&root))];
        for (path, _) in cx.global::<SettingsStore>().local_settings(worktree_id) {
            let Some(parent) = path.parent() else {
                continue;
            };
            let settings = at(&path);
            if settings != at(parent) {
                scopes.push((path, settings));
            }
        }
        scopes
    }
}

impl RootInputs {
    pub(super) fn capture(project: &Project, tree: &Entity<crate::Worktree>, cx: &App) -> Self {
        let root = tree.read(cx);
        let id = root.id();
        Self {
            version: AnalysisVersion {
                tree: id,
                identity: tree.entity_id(),
                path: root.abs_path(),
                java: AnalysisVersion::java_states(project, id).collect(),
                trust: AnalysisVersion::trust(project, id, cx),
                live: Arc::new(AtomicBool::new(true)),
            },
            global_policy: WorktreeSettings::get_global(cx).clone(),
            settings: ScopeSettings::for_root(id, cx),
        }
    }

    pub(super) fn matches_tree(&self, root: &Entity<crate::Worktree>, cx: &App) -> bool {
        self.version.is_live()
            && self.version.identity == root.entity_id()
            && self.version.path == root.read(cx).abs_path()
    }

    fn settings_changed(&self, project: &Project, cx: &App) -> bool {
        &self.global_policy != WorktreeSettings::get_global(cx)
            || self.settings != ScopeSettings::for_root(self.version.tree, cx)
            || !self.version.is_current(project, cx)
    }

    pub(super) fn supplemental_policies(
        &self,
        tree: &crate::Worktree,
    ) -> Vec<(Arc<RelPath>, WorktreeSettings)> {
        // Entry flags already cover the scanner's root policy. Additional
        // project and subdirectory policies must be checked before any read.
        let base = tree.as_local().map(|local| local.settings());
        let mut policies = Vec::new();
        if Some(&self.global_policy) != base.as_ref() {
            policies.push((RelPath::empty_arc(), self.global_policy.clone()));
        }
        for (path, scope) in &self.settings {
            if Some(&scope.policy) != base.as_ref() && scope.policy != self.global_policy {
                policies.push((path.clone(), scope.policy.clone()));
            }
        }
        policies
    }

    pub(super) fn is_build_file(path: &RelPath) -> bool {
        let Some(name) = path.file_name() else {
            return false;
        };
        matches!(
            name,
            "Cargo.toml"
                | "Cargo.lock"
                | "rust-toolchain.toml"
                | "rust-toolchain"
                | "build.rs"
                | "package.json"
                | "package-lock.json"
                | "pnpm-workspace.yaml"
                | "pnpm-lock.yaml"
                | "yarn.lock"
                | "pom.xml"
                | ".classpath"
                | ".project"
                | "org.eclipse.jdt.core.prefs"
                | "module-info.java"
                | "toolchains.xml"
                | "maven.config"
                | ".gitignore"
                | ".ignore"
                | ".gitmodules"
        ) || crate::gradle::is_control(path.as_std_path())
            || ((name.starts_with("tsconfig") || name.starts_with("jsconfig"))
                && name.ends_with(".json"))
            || matches!(
                (path.parent().and_then(RelPath::file_name), name),
                (Some(".cargo"), "config.toml" | "config")
                    | (
                        Some(".mvn"),
                        "extensions.xml" | "maven.config" | "jvm.config"
                    )
            )
    }
}

impl Drop for RootInputs {
    fn drop(&mut self) {
        self.version.retire();
    }
}

/// Lightweight query context for consumers that must validate a response
/// without keeping the index's source records alive.
#[derive(Clone)]
pub struct AnalysisVersions(Arc<HashMap<WorktreeId, AnalysisVersion>>);

impl AnalysisVersions {
    pub fn matches(&self, index: &SymbolIndex) -> bool {
        Arc::ptr_eq(&self.0, &index.snapshot.versions)
    }

    pub fn is_current_symbol(&self, symbol: &crate::Symbol, project: &Project, cx: &App) -> bool {
        use crate::lsp_store::SymbolLocation;
        if !project.is_local() {
            return true;
        }
        let Some(origin) = self.0.get(&symbol.source_worktree_id) else {
            return false;
        };
        match &symbol.path {
            // One workspace/symbol request per server, even if several
            // roots share it. The request's seed need not own the result.
            SymbolLocation::InProject(path) if path.worktree_id != symbol.source_worktree_id => {
                origin.same_authority(project, cx) && self.is_current(path.worktree_id, project, cx)
            }
            SymbolLocation::OutsideProject { abs_path, .. } => {
                // LSP response paths are classified at reply time. A removed
                // root cannot turn a pending project hit into a library hit.
                origin.is_current(project, cx)
                    && !self
                        .0
                        .values()
                        .any(|version| project.path_style(cx).starts_with(abs_path, &version.path))
                    && project
                        .find_worktree(abs_path, cx)
                        .is_none_or(|(root, _)| !root.read(cx).is_visible())
            }
            _ => origin.is_current(project, cx),
        }
    }

    pub fn is_current(&self, root: WorktreeId, project: &Project, cx: &App) -> bool {
        self.0.get(&root).map_or_else(
            || !project.is_local(),
            |version| version.is_current(project, cx),
        )
    }
}

impl SymbolIndex {
    pub fn analysis_versions(&self) -> AnalysisVersions {
        AnalysisVersions(self.snapshot.versions.clone())
    }

    pub(super) fn observe_inputs(project: &Entity<Project>, cx: &mut Context<Self>) {
        cx.observe(project, |index, project, cx| {
            let project = project.read(cx);
            let changed = index
                .scans
                .iter()
                .filter_map(|(&tree, scan)| {
                    (!scan.cancelled && !scan.inputs.version.same_services(project)).then_some(tree)
                })
                .collect::<Vec<_>>();
            for tree in changed {
                index.invalidate_root(tree, cx);
            }
        })
        .detach();
        cx.observe_global::<SettingsStore>(|index, cx| {
            let changed = index
                .scans
                .iter()
                .filter_map(|(&tree, scan)| {
                    (!scan.cancelled && scan.inputs.settings_changed(index.project.read(cx), cx))
                        .then_some(tree)
                })
                .collect::<Vec<_>>();
            for tree in changed {
                index.invalidate_root(tree, cx);
            }
        })
        .detach();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            let store = project.read(cx).worktree_store().downgrade();
            cx.subscribe(&trust, move |index, _, event, cx| {
                let (TrustedWorktreesEvent::Restricted(changed, paths)
                | TrustedWorktreesEvent::Trusted(changed, paths)) = event;
                if *changed != store {
                    return;
                }
                // The disk cache has a project-wide policy. Close write leases
                // on revocation without cancelling an unrelated root's parsing.
                if matches!(event, TrustedWorktreesEvent::Restricted(..)) {
                    for scan in index.scans.values() {
                        scan.cache_write.store(false, Ordering::Release);
                    }
                }
                let affected = index
                    .scans
                    .iter()
                    .filter_map(|(&tree, scan)| {
                        // Trust is inherited. The event lists explicit changes
                        // and need not mention every root whose authority changed.
                        let changed = scan.inputs.version.trust
                            != AnalysisVersion::trust(index.project.read(cx), tree, cx)
                            || paths.is_empty()
                            || paths.iter().any(|path| match path {
                                PathTrust::Worktree(id) => *id == tree,
                                PathTrust::AbsPath(path) => {
                                    scan.inputs.version.path.starts_with(path)
                                        || path.starts_with(scan.inputs.version.path.as_ref())
                                }
                            });
                        changed.then_some(tree)
                    })
                    .collect::<Vec<_>>();
                for tree in affected {
                    index.invalidate_root(tree, cx);
                }
            })
            .detach();
        }
    }

    pub(super) fn invalidate_root(&mut self, id: WorktreeId, cx: &mut Context<Self>) {
        if let Some(scan) = self.scans.get(&id) {
            scan.inputs.version.retire();
            self.schedule_root(id, false, cx);
        }
    }
}
