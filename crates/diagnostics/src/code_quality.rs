mod agent;
pub use agent::set_quality_agent;
mod engine;
mod fixes;
mod inspection_actions;
mod inspections;
mod panel;
pub use panel::ToggleFocus as ToggleQualityPanel;
pub mod review;
mod review_store;
mod scope;
#[cfg(test)]
mod scope_tests;

use agent::{Recheck, TrackedFix};
use anyhow::{Context as _, Result};
use editor::Editor;
use engine::Engine;
use gpui::{
    App, AppContext as _, Context, Entity, EntityId, Subscription, Task, WeakEntity, Window,
    actions,
};
use language::{Buffer, BufferEvent, DiagnosticSourceKind, DiskState};
use project::{
    Project, ProjectPath, lsp_store::DocumentDiagnosticsUpdate, trusted_worktrees::TrustedWorktrees,
};
use serde::Deserialize;
use settings::{CodeQualitySettingsContent as Config, Settings, SettingsLocation, SettingsStore};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};
use util::ResultExt as _;
use workspace::{Workspace, dock::PanelActivity};

actions!(
    code_quality,
    [
        /// Compare local Java inspection results and build reports.
        ShowJavaQuality,
        /// Inspect issues that intersect the visible lines in the active editor.
        AnalyzeVisibleRange,
        /// Inspect lines changed since HEAD, including unsaved edits.
        AnalyzeChangedFiles,
        /// Inspect the active Java file and files in dependent modules and source sets.
        AnalyzeAffectedJavaFiles,
        /// Analyze the active file with the local engine.
        AnalyzeCurrentFile,
        /// Analyze files open in this workspace.
        AnalyzeOpenFiles,
        /// Analyze eligible files up to the configured limit.
        AnalyzeWorkspace,
        /// Analyze the file from the latest Agent fix draft and check the original issue.
        RecheckFix,
        /// Stop pending and active quality checks.
        CancelAnalysis,
        /// Restart the local engine and recheck open documents.
        RestartEngine
    ]
);

#[derive(Clone, Deserialize, Hash, PartialEq, Eq)]
struct Issue {
    rule: String,
    name: String,
    severity: String,
    kind: String,
    message: String,
    description: String,
    impacts: String,
    range: [u32; 4],
    fixes: Vec<Fix>,
    related: Vec<Related>,
}
#[derive(Clone, Deserialize, Hash, PartialEq, Eq)]
struct Fix {
    message: String,
    edits: Vec<Edit>,
}
#[derive(Clone, Deserialize, Hash, PartialEq, Eq)]
struct Related {
    message: String,
    range: [u32; 4],
}
#[derive(Clone, Deserialize, Hash, PartialEq, Eq)]
struct Edit {
    range: [u32; 4],
    text: String,
}

#[derive(Default)]
struct FileResult {
    issues: Vec<Issue>,
    source: Option<scope::Source>,
    degraded: Option<String>,
    stamp: u64,
    digest: Option<ring::digest::Digest>,
    unsaved: bool,
    buffer: Option<(EntityId, clock::Global)>,
}

#[derive(Default)]
struct AnalysisResults {
    files: BTreeMap<PathBuf, FileResult>,
    issue_count: usize,
    degraded_files: usize,
}

// The dock redraws even when the panel is closed. Keep map access read-only so
// no report can change without updating the totals used on the render path.
impl std::ops::Deref for AnalysisResults {
    type Target = BTreeMap<PathBuf, FileResult>;

    fn deref(&self) -> &Self::Target {
        &self.files
    }
}

impl AnalysisResults {
    fn insert(&mut self, path: PathBuf, report: FileResult) {
        self.issue_count += report.issues.len();
        self.degraded_files += usize::from(report.degraded.is_some());
        if let Some(previous) = self.files.insert(path, report) {
            self.subtract(&previous);
        }
    }

    fn remove(&mut self, path: &Path) -> Option<FileResult> {
        let previous = self.files.remove(path)?;
        self.subtract(&previous);
        Some(previous)
    }

    fn subtract(&mut self, report: &FileResult) {
        self.issue_count -= report.issues.len();
        self.degraded_files -= usize::from(report.degraded.is_some());
    }
}

#[derive(Clone)]
enum Scope {
    Visible,
    Changes,
    Affected,
    Current,
    Open,
    Workspace,
    Directory(PathBuf),
}

#[derive(Clone)]
struct Options {
    config: Config,
    exclusions: Option<std::sync::Arc<[globset::GlobMatcher]>>,
}

impl PartialEq for Options {
    fn eq(&self, other: &Self) -> bool {
        self.config == other.config
    }
}

impl Options {
    fn new(config: Config) -> Self {
        // Compile once for this settings revision. An invalid exclusion must
        // never widen the set of source files handed to the local engine.
        let exclusions = config
            .exclude
            .iter()
            .flatten()
            .map(|pattern| {
                globset::Glob::new(pattern)
                    .ok()
                    .map(|glob| glob.compile_matcher())
            })
            .collect();
        Self { config, exclusions }
    }

    fn eligible(&self, path: &Path) -> bool {
        let config = &self.config;
        if config.enabled == Some(false) || language_for(path).is_none() {
            return false;
        }
        let key = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("docker")
            .to_ascii_lowercase();
        if config.languages.as_ref().and_then(|map| map.get(&key)) == Some(&false) {
            return false;
        }
        !Self::excluded_path(path, false) && self.permits(path)
    }

    fn excluded_path(path: &Path, directory: bool) -> bool {
        path.iter().any(|part| match part.to_str() {
            Some("target") if directory => {
                !project::java_quality::target_is_package_directory(path)
            }
            Some("target") => !project::java_quality::target_is_java_package(path),
            Some("node_modules" | ".git" | ".gradle" | "vendor" | ".venv" | "dist") => true,
            _ => false,
        })
    }

    fn permits(&self, path: &Path) -> bool {
        self.exclusions
            .as_ref()
            .is_some_and(|patterns| !patterns.iter().any(|pattern| pattern.is_match(path)))
    }
}

impl Settings for Options {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self::new(content.project.code_quality.clone().unwrap_or_default())
    }
}

#[derive(Clone, PartialEq)]
struct Policy {
    roots: BTreeMap<EntityId, std::sync::Arc<Path>>,
    user: Options,
    visibility: project::WorktreeSettings,
    local_visibility: Vec<(
        settings::WorktreeId,
        std::sync::Arc<util::rel_path::RelPath>,
        project::WorktreeSettings,
    )>,
    local: Vec<(
        settings::WorktreeId,
        std::sync::Arc<util::rel_path::RelPath>,
        Options,
    )>,
}

impl Policy {
    fn visible_roots(project: &Project, cx: &App) -> BTreeMap<EntityId, std::sync::Arc<Path>> {
        project
            .visible_worktrees(cx)
            .map(|tree| (tree.entity_id(), tree.read(cx).abs_path()))
            .collect()
    }

    fn current_roots(&self, project: &Project, cx: &App) -> bool {
        self.roots == Self::visible_roots(project, cx)
    }

    fn permits_directory(&self, tree: project::WorktreeId, path: &util::rel_path::RelPath) -> bool {
        let relative = path.as_std_path();
        if Options::excluded_path(relative, true) {
            return false;
        }
        let directory = relative.join("");
        let allows = |options: &Options| {
            options.config.enabled != Some(false)
                && options.permits(relative)
                && options.permits(&directory)
        };
        allows(&self.user)
            && self
                .local
                .iter()
                .all(|(id, dir, options)| *id != tree || !path.starts_with(dir) || allows(options))
    }

    fn source(&self, tree: project::WorktreeId, path: &util::rel_path::RelPath) -> Option<&Config> {
        let relative = path.as_std_path();
        let mut effective = &self.user;
        let mut depth = 0;
        // Local rule overrides are allowed, but a child's exclusion list must
        // not opt a file back into a scan its parent explicitly excluded.
        for (owner, directory, options) in &self.local {
            if *owner != tree || !path.starts_with(directory) {
                continue;
            }
            if directory.as_unix_str().len() >= depth {
                if !effective.permits(relative) {
                    return None;
                }
                effective = options;
                depth = directory.as_unix_str().len();
            } else if !options.permits(relative) {
                return None;
            }
        }
        effective.eligible(relative).then_some(&effective.config)
    }

    fn read(project: &Project, cx: &App) -> Self {
        let local = cx
            .global::<SettingsStore>()
            .get_all_locals::<Options>()
            .into_iter()
            .filter(|(id, _, _)| project.worktree_for_id(*id, cx).is_some())
            .map(|(id, path, options)| (id, path, options.clone()))
            .collect();
        Self {
            roots: Self::visible_roots(project, cx),
            user: Options::get_global(cx).clone(),
            visibility: project::WorktreeSettings::get_global(cx).clone(),
            local_visibility: cx
                .global::<SettingsStore>()
                .get_all_locals::<project::WorktreeSettings>()
                .into_iter()
                .filter(|(id, _, _)| project.worktree_for_id(*id, cx).is_some())
                .map(|(id, path, visibility)| (id, path, visibility.clone()))
                .collect(),
            local,
        }
    }
}

struct QualityService {
    java: inspections::Index,
    review: review_store::State,
    policy: Policy,
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    server: lsp::LanguageServerId,
    status: String,
    last_outcome: PanelActivity,
    running: bool,
    current: Option<PathBuf>,
    active_editor: Option<WeakEntity<Editor>>,
    results: AnalysisResults,
    run: Option<scope::Run>,
    request_id: u64,
    tracked_fix: Option<TrackedFix>,
    engine: Option<Engine>,
    pending: VecDeque<PathBuf>,
    discovery: Option<Task<()>>,
    optional: (bool, bool),
    timers: HashMap<PathBuf, Task<()>>,
    signatures: HashMap<PathBuf, u64>,
    signature_checks: HashMap<PathBuf, Task<()>>,
    active_analysis: Option<PathBuf>,
    impact_jobs: HashMap<project::WorktreeId, scope::ImpactJob>,
    java_models: HashMap<project::WorktreeId, project::java_project::JavaSemanticState>,
    background_limitation: Option<&'static str>,
    task: Option<Task<()>>,
    idle: Option<Task<()>>,
    tracked: HashMap<EntityId, (PathBuf, Subscription)>,
    sequence: u64,
    failures: usize,
    skipped: usize,
    last_error: Option<String>,
}

pub(super) fn init(cx: &mut App) {
    Options::register(cx);
    cx.observe_new(register).detach();
}
fn register(workspace: &mut Workspace, window: Option<&mut Window>, cx: &mut Context<Workspace>) {
    let Some(window) = window else { return };
    let project = workspace.project().clone();
    if !project.read(cx).is_local() {
        return;
    }
    let handle = cx.weak_entity();
    let service = cx.new(|cx: &mut Context<QualityService>| {
        cx.subscribe(&project, QualityService::on_project).detach();
        cx.subscribe(
            &project.read(cx).git_store().clone(),
            QualityService::on_git,
        )
        .detach();
        cx.observe(&project, |service, project, cx| {
            let project = project.read(cx);
            let changed = service
                .java_models
                .iter_mut()
                .filter_map(|(tree, known)| {
                    let current = project.java_semantic_state(*tree, None);
                    if *known == current {
                        return None;
                    }
                    *known = current;
                    Some(*tree)
                })
                .collect::<Vec<_>>();
            for tree in changed {
                service.java_model_changed(tree, cx);
            }
        })
        .detach();
        cx.observe_global::<SettingsStore>(|service, cx| {
            let policy = Policy::read(service.project.read(cx), cx);
            if policy != service.policy {
                service.change_review_policy(policy, cx);
            }
        })
        .detach();
        if let Some(store) = TrustedWorktrees::try_get_global(cx) {
            cx.subscribe(
                &store,
                |service, _, event: &project::trusted_worktrees::TrustedWorktreesEvent, cx| {
                    use project::trusted_worktrees::TrustedWorktreesEvent::*;
                    let (Trusted(store, _) | Restricted(store, _)) = event;
                    if store.entity_id() == service.project.read(cx).worktree_store().entity_id() {
                        service.reconfigure(cx);
                    }
                },
            )
            .detach();
        }
        let server = project.read(cx).languages().next_language_server_id();
        QualityService {
            java: inspections::Index::default(),
            review: Default::default(),
            policy: Policy::read(project.read(cx), cx),
            project,
            workspace: handle,
            server,
            status: String::new(),
            last_outcome: PanelActivity::Idle,
            running: false,
            results: AnalysisResults::default(),
            run: None,
            request_id: 0,
            tracked_fix: None,
            current: None,
            active_editor: None,
            engine: None,
            pending: VecDeque::new(),
            discovery: None,
            optional: (false, false),
            timers: HashMap::new(),
            signatures: HashMap::new(),
            signature_checks: HashMap::new(),
            active_analysis: None,
            impact_jobs: HashMap::new(),
            java_models: HashMap::new(),
            background_limitation: None,
            task: None,
            idle: None,
            tracked: HashMap::new(),
            sequence: 0,
            failures: 0,
            skipped: 0,
            last_error: None,
        }
    });
    service.update(cx, |_, cx| {
        cx.spawn(async move |this, cx| {
            let optional = cx
                .background_spawn(async { engine::optional_analyzers() })
                .await;
            this.update(cx, |this, cx| {
                this.optional = optional;
                cx.notify();
                if this.activity() == PanelActivity::Stopped {
                    return;
                }
                for path in this
                    .tracked
                    .values()
                    .map(|(path, _)| path.clone())
                    .collect::<Vec<_>>()
                {
                    if matches!(
                        language_for(&path),
                        Some("web" | "yaml" | "json" | "docker" | "terraform")
                    ) {
                        this.schedule(path, cx);
                    }
                }
            })
            .log_err();
        })
        .detach();
    });
    cx.subscribe(&cx.entity(), {
        let service = service.clone();
        move |workspace, _, event: &workspace::Event, cx| {
            if matches!(
                event,
                workspace::Event::ItemAdded { .. }
                    | workspace::Event::UserSavedItem { .. }
                    | workspace::Event::ActiveItemChanged
                    | workspace::Event::ItemRemoved { .. }
            ) {
                service.update(cx, |this, cx| this.refresh(workspace, cx));
            }
        }
    })
    .detach();
    panel::register(workspace, service.clone(), window, cx);
    review::register(workspace, service.clone(), window, cx);
    macro_rules! register {
        ($action:ty, $method:ident $(, $param:expr)?) => {{
            let service = service.clone();
            workspace.register_action(move |_, _: &$action, _, cx| {
                let service = service.clone();
                cx.defer(move |cx| {
                    service.update(cx, |service, cx| service.$method($($param,)? cx));
                });
            });
        }};
    }
    register!(AnalyzeVisibleRange, scan, Scope::Visible);
    register!(AnalyzeChangedFiles, scan, Scope::Changes);
    register!(AnalyzeAffectedJavaFiles, scan, Scope::Affected);
    register!(AnalyzeCurrentFile, scan, Scope::Current);
    register!(AnalyzeOpenFiles, scan, Scope::Open);
    register!(AnalyzeWorkspace, scan, Scope::Workspace);
    register!(RecheckFix, recheck_fix);
    register!(CancelAnalysis, cancel);
    register!(RestartEngine, restart);
    cx.defer_in(window, move |workspace, _, cx| {
        service.update(cx, |this, cx| this.refresh(workspace, cx))
    });
}

fn buffer_path(buffer: &Buffer, cx: &App) -> Option<PathBuf> {
    let file = buffer.file()?;
    if file.is_private()
        || matches!(
            file.disk_state(),
            DiskState::Deleted | DiskState::Historic { .. }
        )
    {
        return None;
    }
    file.file_system_abs_path(cx)
}

fn language_for(path: &Path) -> Option<&'static str> {
    let name = path.file_name()?.to_str()?;
    if name == "Dockerfile" || name.starts_with("Dockerfile.") {
        return Some("docker");
    }
    Some(
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "java" => "java",
            "py" | "pyi" => "py",
            "kt" | "kts" => "kotlin",
            "js" | "jsx" | "mjs" | "cjs" => "js",
            "ts" | "tsx" | "mts" | "cts" => "ts",
            "css" => "css",
            "php" => "php",
            "go" => "go",
            "html" | "htm" => "web",
            "xml" => "xml",
            "tf" => "terraform",
            "yml" | "yaml" => "yaml",
            "json" => "json",
            _ => return None,
        },
    )
}

fn severity(level: &str) -> u8 {
    match level {
        "BLOCKER" => 4,
        "CRITICAL" => 3,
        "MAJOR" => 2,
        "MINOR" => 1,
        _ => 0,
    }
}

impl QualityService {
    fn status_text(&self, cx: &App) -> &str {
        if !self.status.is_empty() {
            return &self.status;
        }
        match self
            .current
            .as_deref()
            .and_then(|path| self.config(path, cx))
        {
            Some((_, _, config)) if config.automatic == Some(false) => ui::t("Manual"),
            Some(_) => ui::t("Waiting for analysis"),
            None => ui::t("Waiting for a supported file"),
        }
    }

    fn activity(&self) -> PanelActivity {
        if self.running
            || self.discovery.is_some()
            || !self.impact_jobs.is_empty()
            || !self.pending.is_empty()
            || !self.timers.is_empty()
        {
            PanelActivity::Running
        } else if self.last_outcome == PanelActivity::Failed {
            PanelActivity::Failed
        } else {
            self.run
                .as_ref()
                .map(scope::Run::activity)
                .filter(|activity| *activity != PanelActivity::Idle)
                .unwrap_or(self.last_outcome)
        }
    }

    fn blocked(&self, cx: &App) -> Option<&'static str> {
        let project = self.project.read(cx);
        if Options::get_global(cx).config.enabled == Some(false) {
            Some(ui::t("Disabled"))
        } else if project.is_shared() || !project.is_local() {
            Some(ui::t("Paused in shared or remote projects"))
        } else if TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx) {
            Some(ui::t("Restricted Mode · Trust the project to analyze"))
        } else {
            None
        }
    }

    fn display_path(&self, path: &Path, cx: &App) -> String {
        let project = self.project.read(cx);
        if let Some((tree, _)) = project.find_worktree(path, cx)
            && let Some(parent) = tree.read(cx).abs_path().parent()
            && let Ok(relative) = path.strip_prefix(parent)
        {
            return relative.to_string_lossy().into_owned();
        }
        path.to_string_lossy().into_owned()
    }

    fn config(&self, path: &Path, cx: &App) -> Option<(ProjectPath, PathBuf, Config)> {
        let project = self.project.read(cx);
        match language_for(path)? {
            "web" if !self.optional.0 => return None,
            "yaml" | "json" | "docker" | "terraform" if !self.optional.1 => return None,
            _ => {}
        }
        let location = project.project_path_for_absolute_path(path, cx)?;
        if !project::symbol_index::can_inspect_source(project, &location, false, cx) {
            return None;
        }
        let options = Options::get(
            Some(SettingsLocation {
                worktree_id: location.worktree_id,
                path: &location.path,
            }),
            cx,
        );
        let tree = project.worktree_for_id(location.worktree_id, cx)?;
        let tree = tree.read(cx);
        if !tree.is_visible() || !tree.root_entry()?.is_dir() {
            return None;
        }
        let root = tree.abs_path().to_path_buf();
        let expected = self.policy.source(location.worktree_id, &location.path)?;
        if &options.config != expected
            || path.strip_prefix(&root).ok()? != location.path.as_std_path()
        {
            return None;
        }
        Some((location, root, options.config.clone()))
    }

    fn refresh(&mut self, workspace: &Workspace, cx: &mut Context<Self>) {
        let mut tracked = HashMap::new();
        let active = workspace.active_item_as::<Editor>(cx);
        self.current = None;
        self.active_editor = active.as_ref().map(Entity::downgrade);
        for editor in workspace.items_of_type::<Editor>(cx).collect::<Vec<_>>() {
            let Some(buffer) = editor.read(cx).buffer().read(cx).as_singleton() else {
                continue;
            };
            let Some(path) = buffer_path(buffer.read(cx), cx) else {
                continue;
            };
            if active.as_ref() == Some(&editor) {
                self.current = Some(path.clone());
            }
            if language_for(&path).is_none() {
                continue;
            }
            // Splits have independent action providers but share one mutable document.
            let provider = Rc::new(fixes::Provider(cx.weak_entity()));
            editor.update(cx, |editor, _| {
                editor.register_code_action_provider(provider)
            });
            let id = buffer.entity_id();
            if tracked.contains_key(&id) {
                continue;
            }
            let subscription = if let Some((previous, subscription)) = self.tracked.remove(&id) {
                if previous != path {
                    self.invalidate(&previous, cx);
                    self.compare_java_signature(&buffer, &path, true, cx);
                    self.schedule(path.clone(), cx);
                }
                subscription
            } else {
                self.compare_java_signature(&buffer, &path, true, cx);
                self.reconcile_open(&path, &buffer, cx);
                cx.subscribe(&buffer, move |service, buffer, event: &BufferEvent, cx| {
                    if !matches!(
                        event,
                        BufferEvent::Edited { .. }
                            | BufferEvent::Saved
                            | BufferEvent::Reloaded
                            | BufferEvent::FileHandleChanged
                    ) {
                        return;
                    }
                    if let Some((old, _)) = service.tracked.get(&id) {
                        let old = old.clone();
                        if matches!(
                            event,
                            BufferEvent::Edited { .. }
                                | BufferEvent::Reloaded
                                | BufferEvent::FileHandleChanged
                        ) {
                            service.java_edited(&old, cx);
                        }
                        service.invalidate(&old, cx);
                        if let Some(path) = buffer_path(buffer.read(cx), cx) {
                            if service.current.as_ref() == Some(&old) {
                                service.current = Some(path.clone());
                            }
                            if let Some((previous, _)) = service.tracked.get_mut(&id) {
                                *previous = path.clone();
                            }
                            if !matches!(event, BufferEvent::Saved) {
                                service.compare_java_signature(&buffer, &path, false, cx);
                            }
                            service.schedule(path, cx);
                        }
                    }
                })
            };
            tracked.insert(id, (path, subscription));
        }
        let closed = self
            .tracked
            .values()
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        self.tracked = tracked;
        for path in closed {
            if !self.tracked.values().any(|(open, _)| open == &path) {
                self.timers.remove(&path);
                self.signature_checks.remove(&path);
                self.signatures.remove(&path);
                if self.results.get(&path).is_some_and(|file| file.unsaved) {
                    self.invalidate(&path, cx);
                }
            }
        }
        if let Some(reason) = self.blocked(cx) {
            self.status = reason.into();
        }
        self.java.retain_open(&self.tracked);
        cx.notify();
    }

    fn on_project(&mut self, _: Entity<Project>, event: &project::Event, cx: &mut Context<Self>) {
        match event {
            project::Event::DiagnosticsUpdated {
                language_server_id,
                paths,
            } => {
                self.java_diagnostics_changed(*language_server_id, paths, cx);
            }
            project::Event::LanguageServerRemoved(server) => self.java_server_removed(*server, cx),
            project::Event::RemoteIdChanged(_) | project::Event::Closed => self.reconfigure(cx),
            project::Event::WorktreeAdded(_)
            | project::Event::WorktreeRemoved(_)
            | project::Event::WorktreePathsChanged { .. } => {
                let project = self.project.read(cx);
                if !self.policy.current_roots(project, cx) {
                    self.policy = Policy::read(project, cx);
                    self.inputs_changed(cx);
                }
            }
            project::Event::WorktreeUpdatedEntries(id, changes) => {
                let Some(tree) = self.project.read(cx).worktree_for_id(*id, cx) else {
                    return;
                };
                let root = tree.read(cx).abs_path();
                let mut external = BTreeSet::new();
                for (relative, _, change) in changes.iter() {
                    if *change == project::PathChange::Loaded {
                        continue;
                    }
                    let path = tree.read(cx).absolutize(relative);
                    if language_for(&path) == Some("java")
                        && (*change == project::PathChange::Removed
                            || !self.tracked.values().any(|(open, _)| open == &path))
                    {
                        external.insert(path.clone());
                    }
                    self.invalidate_review(&path, cx);
                    if self.java.files.contains_key(&path)
                        && (*change == project::PathChange::Removed
                            || self.config(&path, cx).is_none())
                    {
                        self.java.files.remove(&path);
                        self.invalidate(&path, cx);
                        cx.notify();
                        continue;
                    }
                    if matches!(
                        path.file_name().and_then(|s| s.to_str()),
                        Some(
                            "pom.xml"
                                | "build.gradle"
                                | "build.gradle.kts"
                                | "tsconfig.json"
                                | "settings.gradle"
                                | "settings.gradle.kts"
                                | ".classpath"
                                | "org.eclipse.jdt.core.prefs"
                                | "gradle.properties"
                                | "jsconfig.json"
                                | "package.json"
                        )
                    ) && (self.activity() == PanelActivity::Running
                        || !self.results.is_empty()
                        || !self.tracked.is_empty())
                    {
                        self.reconfigure(cx);
                        return;
                    }
                    if (self.results.contains_key(&path)
                        || self.active_analysis.as_ref() == Some(&path)
                        || self.pending.contains(&path)
                        || self
                            .tracked_fix
                            .as_ref()
                            .is_some_and(|fix| fix.path == path))
                        && path.starts_with(root.as_ref())
                    {
                        self.invalidate(&path, cx);
                        if self.tracked.values().any(|(open, _)| open == &path) {
                            self.schedule(path, cx);
                        }
                    }
                }
                if !external.is_empty() && self.java_models.contains_key(id) {
                    self.recheck_java_consumers(*id, &external, cx);
                }
            }
            _ => {}
        }
    }

    fn compare_java_signature(
        &mut self,
        buffer: &Entity<Buffer>,
        path: &Path,
        initial: bool,
        cx: &mut Context<Self>,
    ) {
        if language_for(path) != Some("java") || self.blocked(cx).is_some() {
            return;
        }
        let Some((location, _, config)) = self.config(path, cx) else {
            return;
        };
        self.watch_java_model(location.worktree_id, cx);
        if config.automatic == Some(false) || buffer.read(cx).len() > file_limit(&config) {
            // No declaration comparison is allowed. Retract consumers on a
            // possible API change without reading or dispatching their text.
            if !initial && (!self.results.is_empty() || self.active_analysis.is_some()) {
                self.invalidate_java_consumers(
                    location.worktree_id,
                    &BTreeSet::from([path.to_owned()]),
                    cx,
                );
            }
            return;
        }
        let path = path.to_owned();
        let snapshot = buffer.read(cx).text_snapshot();
        let buffer = buffer.downgrade();
        let delay = config.debounce_ms.unwrap_or(750).clamp(100, 10000);
        self.signature_checks.insert(
            path.clone(),
            cx.spawn(async move |service, cx| {
                if !initial {
                    cx.background_executor()
                        .timer(Duration::from_millis(delay.into()))
                        .await;
                }
                let version = snapshot.version().clone();
                let fingerprint = cx
                    .background_spawn(async move {
                        language::java_declaration_fingerprint(&snapshot.text())
                    })
                    .await;
                service
                    .update(cx, |service, cx| {
                        service.signature_checks.remove(&path);
                        if service.blocked(cx).is_some()
                            || service.config(&path, cx).is_none()
                            || !buffer
                                .upgrade()
                                .is_some_and(|buffer| buffer.read(cx).version() == version)
                        {
                            return;
                        }
                        let previous = service.signatures.remove(&path);
                        if let Some(value) = fingerprint {
                            service.signatures.insert(path.clone(), value);
                        }
                        if !initial && (fingerprint.is_none() || previous != fingerprint) {
                            service.recheck_java_consumers(
                                location.worktree_id,
                                &BTreeSet::from([path]),
                                cx,
                            );
                        }
                    })
                    .log_err();
            }),
        );
    }

    fn invalidate(&mut self, path: &Path, cx: &mut Context<Self>) {
        if let Some(run) = self.run.as_mut() {
            run.invalidate(path);
        }
        if self.active_analysis.as_deref() == Some(path) {
            self.active_analysis = None;
        }
        if self.timers.remove(path).is_some() && self.activity() != PanelActivity::Running {
            cx.notify();
        }
        let queued_files = self.pending.len();
        self.pending.retain(|queued| queued != path);
        self.skipped += queued_files - self.pending.len();
        if let Some(fix) = self.tracked_fix.as_mut().filter(|fix| fix.path == path) {
            fix.state = Recheck::Stale;
            cx.notify();
        }
        if self.results.remove(path).is_some() {
            if self.last_outcome == PanelActivity::Completed {
                self.last_outcome = PanelActivity::Incomplete;
            }
            self.refresh_java_report(path, false, cx);
            self.publish(path, &[], cx).log_err();
            cx.notify();
        }
    }

    fn schedule(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.blocked(cx).is_some() {
            return;
        }
        let Some((_, _, config)) = self.config(&path, cx) else {
            return;
        };
        if config.automatic == Some(false) {
            return;
        }
        if self.activity() != PanelActivity::Running {
            self.last_outcome = PanelActivity::Idle;
            self.status = ui::t("Waiting for analysis").into();
            cx.notify();
        }
        let delay =
            Duration::from_millis(config.debounce_ms.unwrap_or(750).clamp(100, 10000).into());
        self.timers.insert(
            path.clone(),
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(delay).await;
                this.update(cx, |this, cx| {
                    this.timers.remove(&path);
                    this.pending.retain(|queued| queued != &path);
                    if !this.running {
                        this.background_limitation = None;
                        this.failures = 0;
                        this.last_error = None;
                        this.skipped = 0;
                    }
                    if let Some(run) = &mut this.run {
                        run.share(&path);
                    }
                    this.pending.push_front(path);
                    this.next(cx);
                })
                .log_err();
            }),
        );
    }

    fn reconfigure(&mut self, cx: &mut Context<Self>) {
        self.cancel(cx);
        self.java_models.clear();
        self.signatures.clear();
        self.run = None;
        self.last_outcome = PanelActivity::Idle;
        self.reset_review(cx);
        self.reset_java_reports();
        if self.blocked(cx).is_some() {
            self.tracked_fix = None;
        } else if let Some(fix) = &mut self.tracked_fix {
            fix.state = Recheck::NoCoverage;
        }
        if !self.results.is_empty() {
            self.results = AnalysisResults::default();
            self.project.read(cx).lsp_store().update(cx, |store, cx| {
                store.clear_local_diagnostic_source(self.server, cx)
            });
        }
        self.load_inspections(cx);
        self.status = self.blocked(cx).unwrap_or_default().into();
        for path in self
            .tracked
            .values()
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>()
        {
            // Re-enabling automatic checks needs the same baseline as opening
            // the file. A body-only edit must not fan out to the whole module.
            if language_for(&path) == Some("java")
                && let Some((location, _, _)) = self.config(&path, cx)
                && let Some(buffer) = self.project.read(cx).get_open_buffer(&location, cx)
            {
                self.compare_java_signature(&buffer, &path, true, cx);
            }
            self.schedule(path, cx);
        }
        cx.notify();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(run) = self.run.as_mut() {
            run.stop();
        }
        self.review.stop();
        if let Some(fix) = &mut self.tracked_fix
            && matches!(fix.state, Recheck::Analyzing(_))
        {
            fix.state = Recheck::Stopped;
        }
        self.sequence += 1;
        self.request_id += 1;
        self.pending.clear();
        self.timers.clear();
        self.signature_checks.clear();
        self.impact_jobs.clear();
        self.background_limitation = None;
        self.active_analysis = None;
        self.task = None;
        self.idle = None;
        if let Some(engine) = self.engine.take() {
            cx.background_spawn(async move { drop(engine) }).detach();
        }
        self.running = false;
        self.discovery = None;
        self.failures = 0;
        self.skipped = 0;
        self.last_error = None;
        self.last_outcome = PanelActivity::Stopped;
        self.status = self.blocked(cx).unwrap_or(ui::t("Stopped")).into();
        cx.notify();
    }

    fn restart(&mut self, cx: &mut Context<Self>) {
        self.reconfigure(cx);
        self.scan(Scope::Open, cx);
    }

    fn recheck_applied_fix(&mut self, path: PathBuf, in_scope: bool, cx: &mut Context<Self>) {
        if let Some(reason) = self.blocked(cx) {
            self.status = reason.into();
            cx.notify();
            return;
        }
        self.timers.remove(&path);
        if in_scope {
            self.include_fix_recheck(&path, cx);
        }
        self.enqueue(vec![path], 1, true, cx);
    }

    fn scan(&mut self, scope: Scope, cx: &mut Context<Self>) {
        self.scan_files(scope, false, cx);
    }

    fn enqueue(
        &mut self,
        paths: Vec<PathBuf>,
        limit: usize,
        priority: bool,
        cx: &mut Context<Self>,
    ) {
        self.enqueue_batch(paths, limit, priority, false, cx);
    }

    fn enqueue_batch(
        &mut self,
        mut paths: Vec<PathBuf>,
        limit: usize,
        priority: bool,
        manual: bool,
        cx: &mut Context<Self>,
    ) {
        paths.sort_unstable();
        paths.dedup();
        if !self.running {
            self.background_limitation = None;
            self.failures = 0;
            self.skipped = 0;
            self.last_error = None;
        }
        let requested = paths.len();
        paths.retain(|path| {
            let eligible = self.config(path, cx).is_some_and(|(location, _, config)| {
                self.project
                    .read(cx)
                    .entry_for_path(&location, cx)
                    .is_some_and(|entry| entry.size <= file_limit(&config) as u64)
            });
            if !eligible
                && let Some(fix) = self.tracked_fix.as_mut().filter(|fix| fix.path == *path)
            {
                fix.state = Recheck::NoCoverage;
            }
            eligible
        });
        self.skipped += requested - paths.len();
        if paths.len() > limit {
            self.skipped += paths.len() - limit;
            paths.truncate(limit);
        }
        let queued = self
            .pending
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        if let Some(run) = &mut self.run {
            if manual {
                run.plan(&paths, &queued, requested - paths.len());
            } else {
                for path in &paths {
                    run.share(path);
                }
            }
        }
        if priority {
            self.pending
                .retain(|path| paths.binary_search(path).is_err());
            paths.reverse();
        }
        for path in paths {
            self.timers.remove(&path);
            if priority || !queued.contains(&path) {
                if priority {
                    self.pending.push_front(path);
                } else {
                    self.pending.push_back(path);
                }
            }
        }
        if manual
            && let Some(active) = self.current.as_ref()
            && let Some(index) = self.pending.iter().position(|path| path == active)
            && let Some(path) = self.pending.remove(index)
        {
            self.pending.push_front(path);
        }
        if self.pending.is_empty() && !self.running {
            self.last_outcome = if self.skipped > 0 {
                PanelActivity::Incomplete
            } else {
                PanelActivity::Idle
            };
            self.status = ui::t("No eligible files").into();
            self.finish_review(cx);
            cx.notify();
            return;
        }
        if self.running {
            cx.notify();
        }
        self.next(cx);
    }

    fn next(&mut self, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        if self.blocked(cx).is_some() {
            self.cancel(cx);
            return;
        }
        while let Some(path) = self.pending.pop_front() {
            let source = scope::Source::capture(self, &path, cx);
            let (Some((location, root, config)), Some(language), Some(source)) = (
                self.config(&path, cx),
                language_for(&path),
                source.filter(|source| source.within_limit()),
            ) else {
                if let Some(fix) = self.tracked_fix.as_mut().filter(|fix| fix.path == path) {
                    fix.state = Recheck::NoCoverage;
                }
                if let Some(run) = &mut self.run {
                    run.invalidate(&path);
                }
                self.skipped += 1;
                continue;
            };
            if language == "java" {
                self.watch_java_model(location.worktree_id, cx);
            }
            if let Some(run) = &self.run
                && run.retrying(&path)
                && !run.retry_matches(self, &path, &location, &source, cx)
            {
                if let Some(run) = &mut self.run {
                    run.invalidate(&path);
                }
                self.skipped += 1;
                continue;
            }
            self.sequence += 1;
            let stamp = self.sequence;
            if let Some(run) = &mut self.run {
                run.start(&path, stamp, source.identity());
            }
            if let Some(fix) = self.tracked_fix.as_mut().filter(|fix| fix.path == path) {
                fix.state = Recheck::Analyzing(stamp);
            }
            self.idle = None;
            self.running = true;
            self.active_analysis = Some(path.clone());

            let changed_lines = self
                .run
                .as_ref()
                .is_some_and(|run| run.checking_changes(&path, stamp));
            let state = if self.engine.is_none() {
                ui::t("Initializing")
            } else {
                ui::t("Analyzing")
            };
            let remaining = self.pending.len() + 1;
            self.status = if ui::is_chinese() {
                format!("{state} · 剩余 {remaining} 个文件")
            } else {
                format!("{state} · {remaining} remaining")
            };
            cx.notify();
            let open = self
                .project
                .update(cx, |project, cx| project.open_buffer(location, cx));
            self.task = Some(cx.spawn(async move |this, cx| {
                let result = async {
                    let buffer = open.await.context(ui::t("Cannot open file for analysis"))?;
                    let snapshot = this.read_with(cx, |service, cx| {
                        let buffer = buffer.read(cx);
                        anyhow::ensure!(
                            stamp == service.sequence
                                && service.active_analysis.as_ref() == Some(&path)
                                && service.blocked(cx).is_none()
                                && buffer_path(buffer, cx).as_ref() == Some(&path)
                                && scope::Source::capture(service, &path, cx).as_ref()
                                    == Some(&source),
                            ui::t("Analysis target is no longer available")
                        );
                        Ok::<_, anyhow::Error>(buffer.text_snapshot())
                    })??;
                    anyhow::ensure!(
                        snapshot.len() <= file_limit(&config),
                        ui::t("File exceeds analysis limit")
                    );
                    if changed_lines {
                        Self::project_changes(&this, &buffer, &path, stamp, &source, &snapshot, cx)
                            .await?;
                    }
                    let engine = this.update(cx, |service, _| service.engine.take())?;
                    let version = snapshot.version().clone();
                    let request_path = path.clone();
                    let heap = config.heap_mb.unwrap_or(1024).clamp(384, 4096);
                    let java_homes = (language == "java")
                        .then(|| cx.update(|cx| project::java_runtime::JavaHomes::for_user(cx)));
                    let started = std::time::Instant::now();
                    let executor = cx.background_executor().clone();
                    let (engine, result) = cx
                        .background_spawn(async move {
                            let test = is_test_file(&root, &request_path);
                            let properties = java_homes
                                .map(|homes| homes.analysis_properties(&root))
                                .unwrap_or_default();
                            let request = serde_json::json!({
                                "id": stamp,
                                "root": root,
                                "path": request_path,
                                "language": language,
                                "text": snapshot.text(),
                                "test": test,
                                "properties": properties,
                                "rules": config.rules.unwrap_or_default()
                            });
                            Engine::analyze(engine, heap, request, stamp, || {
                                executor.timer(Duration::from_secs(90))
                            })
                            .await
                        })
                        .await;
                    if config.log_level.as_deref() == Some("debug") {
                        log::debug!(
                            "Code Quality {language} analysis took {:?}",
                            started.elapsed()
                        );
                    }
                    let result = result.map(|mut result| {
                        result.buffer = Some((buffer.entity_id(), version));
                        result.source = Some(source);
                        result.stamp = stamp;
                        result
                    });
                    anyhow::Ok((engine, result, buffer))
                }
                .await;
                this.update(cx, |this, cx| {
                    if stamp != this.sequence {
                        return;
                    }

                    this.running = false;
                    if this.blocked(cx).is_some() {
                        this.cancel(cx);
                        return;
                    }
                    // A dependency can invalidate the file before it even opens. Neither
                    // a late open error nor an analyzer response belongs to the new input.
                    if this.active_analysis.take().as_ref() != Some(&path) {
                        if let Ok((engine, _, _)) = result {
                            this.engine = engine;
                        }
                        if !this.pending.contains(&path) {
                            this.skipped += 1;
                        }
                        this.next(cx);
                        return;
                    }
                    let checking = this.tracked_fix.as_ref().is_some_and(|fix| {
                        fix.path == path && fix.state == Recheck::Analyzing(stamp)
                    });
                    let worker_exited =
                        result.as_ref().is_ok_and(|(engine, _, _)| engine.is_none());
                    let outcome = result.and_then(|(engine, result, buffer)| {
                        this.engine = engine;
                        let mut result = result?;
                        result.unsaved = buffer.read(cx).is_dirty();
                        if (result.unsaved && !this.tracked.values().any(|(open, _)| open == &path))
                            || buffer_path(buffer.read(cx), cx).as_ref() != Some(&path)
                            || !result.matches(&buffer, cx)
                            || !result.source_current(this, &path, cx)
                        {
                            this.skipped += 1;
                            return Ok(Recheck::Stale);
                        }
                        let Some((_, _, options)) = this.config(&path, cx) else {
                            this.skipped += 1;
                            return Ok(Recheck::NoCoverage);
                        };
                        let check = this.tracked_fix.as_mut().filter(|_| checking).map(|fix| {
                            fix.watch_buffer(&buffer, cx);
                            fix.compare(&result, buffer.read(cx), &options)
                        });
                        let minimum = options.minimum_severity.as_deref().unwrap_or_default();
                        filter_issues(&mut result.issues, minimum);
                        this.results.insert(path.clone(), result);
                        this.refresh_java_report(&path, false, cx);
                        if let Some(file) = this.results.get(&path) {
                            this.publish(&path, &file.issues, cx)?;
                        }
                        Ok(check.unwrap_or(Recheck::Stale))
                    });
                    if let Some(fix) = this.tracked_fix.as_mut().filter(|_| checking) {
                        fix.state = outcome.as_ref().copied().unwrap_or(Recheck::Failed);
                    }
                    if let Some(run) = &mut this.run {
                        run.finish(&path, stamp, this.results.get(&path), outcome.is_err());
                    }
                    if let Err(error) = outcome {
                        if this.results.remove(&path).is_some() {
                            this.refresh_java_report(&path, false, cx);
                            this.publish(&path, &[], cx).log_err();
                        }
                        this.failures += 1;
                        let error = error.to_string();
                        this.last_error =
                            Some(if error == "Analyzer could not parse or index this file" {
                                if language == "java" {
                                    ui::t(
                                        "Check Java syntax and compiled dependencies, then retry.",
                                    )
                                    .into()
                                } else {
                                    ui::t("Could not parse or index this file.").into()
                                }
                            } else {
                                error
                            });
                        if worker_exited {
                            if let Some(fix) = &mut this.tracked_fix
                                && this.pending.contains(&fix.path)
                            {
                                fix.state = Recheck::Failed;
                            }
                            if let Some(run) = &mut this.run {
                                for pending in &this.pending {
                                    run.invalidate(pending);
                                }
                            }
                            this.pending.clear();
                        }
                    }
                    this.next(cx);
                })
                .log_err();
            }));
            return;
        }
        let partial = self.results.degraded_files;
        self.status = if let Some(error) = &self.last_error {
            self.last_outcome = PanelActivity::Failed;
            if ui::is_chinese() {
                format!("{} 项失败 · {error}", self.failures)
            } else {
                format!("{} failed · {error}", self.failures)
            }
        } else if self.skipped > 0 {
            self.last_outcome = PanelActivity::Incomplete;
            if ui::is_chinese() {
                format!("部分完成 · 已跳过至少 {} 项", self.skipped)
            } else {
                format!("Partial · {}+ skipped", self.skipped)
            }
        } else if let Some(limitation) = self.background_limitation {
            self.last_outcome = PanelActivity::Incomplete;
            limitation.into()
        } else if partial > 0 {
            self.last_outcome = PanelActivity::Incomplete;
            if ui::is_chinese() {
                format!("降级分析 · {partial} 个文件")
            } else {
                format!("Degraded · {partial} files")
            }
        } else {
            self.last_outcome = PanelActivity::Completed;
            ui::t("Ready").into()
        };
        self.finish_review(cx);
        if self.engine.is_some() {
            self.idle = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_secs(300))
                    .await;
                this.update(cx, |this, cx| {
                    if let Some(engine) = this.engine.take() {
                        cx.background_spawn(async move { drop(engine) }).detach();
                    }
                })
                .log_err();
            }));
        }
        cx.notify();
    }

    fn publish(&self, path: &Path, issues: &[Issue], cx: &mut Context<Self>) -> Result<()> {
        let uri = lsp::Uri::from_file_path(path)
            .map_err(|_| anyhow::anyhow!(ui::t("Invalid document path")))?;
        let diagnostics = issues
            .iter()
            .enumerate()
            .filter(|(index, _)| !self.java.folded(path, *index))
            .map(|(_, issue)| {
                let severity = inspections::sonar_level(&issue.severity);
                let related = issue
                    .related
                    .iter()
                    .map(|item| lsp::DiagnosticRelatedInformation {
                        location: lsp::Location::new(uri.clone(), lsp_range(item.range)),
                        message: item.message.clone(),
                    })
                    .collect::<Vec<_>>();
                lsp::Diagnostic {
                    range: lsp_range(issue.range),
                    severity: Some(severity),
                    code: Some(lsp::NumberOrString::String(issue.rule.clone())),
                    source: Some("Sonar · Luma Code Quality".into()),
                    message: issue.message.clone().into(),
                    related_information: (!related.is_empty()).then_some(related),
                    ..Default::default()
                }
            })
            .collect();
        let update = DocumentDiagnosticsUpdate {
            diagnostics: lsp::PublishDiagnosticsParams {
                uri,
                diagnostics,
                version: None,
            },
            server_id: self.server,
            registration_id: None,
            result_id: None,
            disk_based_sources: std::borrow::Cow::Borrowed(&[]),
        };
        self.project.read(cx).lsp_store().update(cx, |store, cx| {
            store.merge_lsp_diagnostics(
                DiagnosticSourceKind::Other,
                vec![update],
                |_, _, _| false,
                cx,
            )
        })
    }
}

fn filter_issues(issues: &mut Vec<Issue>, minimum: &str) {
    // Distinct flows, severities and fixes are independent evidence, even when
    // the provider reports exactly the same message at the same coordinates.
    let mut seen = std::collections::HashSet::new();
    let keep: Vec<_> = issues
        .iter()
        .map(|issue| severity(&issue.severity) >= severity(minimum) && seen.insert(issue))
        .collect();
    let mut keep = keep.into_iter();
    issues.retain(|_| keep.next().unwrap_or(false));
}

impl FileResult {
    fn matches(&self, buffer: &Entity<Buffer>, cx: &App) -> bool {
        self.buffer.as_ref().is_some_and(|(id, version)| {
            *id == buffer.entity_id() && buffer.read(cx).as_text_snapshot().version() == version
        })
    }
}

fn lsp_range([start, line, end, column]: [u32; 4]) -> lsp::Range {
    lsp::Range::new(
        lsp::Position::new(start, line),
        lsp::Position::new(end, column),
    )
}
fn is_test_file(root: &Path, path: &Path) -> bool {
    let java = language_for(path) == Some("java");
    let source = if java {
        path.strip_prefix(root).unwrap_or(path)
    } else {
        path
    };
    let mut components = source.iter().peekable();
    let mut test = false;
    while let Some(part) = components.next() {
        if java && part == "src" {
            match components.peek().and_then(|value| value.to_str()) {
                Some("main") => return false,
                Some("test") => return true,
                _ => {}
            }
        }
        test |= matches!(part.to_str(), Some("test" | "tests" | "srcTest"));
    }
    test || source
        .file_name()
        .is_some_and(|name| name.to_string_lossy().ends_with("Test.java"))
}

fn file_limit(config: &Config) -> usize {
    config.max_file_kb.unwrap_or(1024).clamp(1, 8192) as usize * 1024
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn code_quality_java_source_sets_override_filename_and_ancestor() {
        let root = Path::new("test/demo");
        for (name, expected) in [
            ("app/src/main/java/WidgetTest.java", false),
            ("app/src/main/java/test/Widget.java", false),
            ("api/src/test/java/Support.java", true),
            ("app/src/Widget.java", false),
            ("tests/Support.java", true),
            ("WidgetTest.java", true),
        ] {
            assert_eq!(is_test_file(root, &root.join(name)), expected, "{name}");
        }
    }

    #[test]
    fn code_quality_filters_before_launch() {
        let eligible = |path: &Path, config: &Config| Options::new(config.clone()).eligible(path);
        let mut config = Config::default();
        assert_eq!(language_for(Path::new("entry.tsx")), Some("ts"));
        assert_eq!(language_for(Path::new("a.kt")), Some("kotlin"));
        assert!(eligible(Path::new("src/App.java"), &config));
        assert!(!eligible(Path::new("doc.md"), &config));
        assert!(!eligible(Path::new("node_modules/app.js"), &config));
        config.exclude = Some(vec!["**/generated/**".into()]);
        assert!(!eligible(Path::new("src/generated/App.java"), &config));
        assert!(eligible(Path::new("src/App.java"), &config));
        let mut invalid = config.clone();
        invalid.exclude = Some(vec!["[".into()]);
        assert!(!eligible(Path::new("src/App.java"), &invalid));
        config.languages = Some(BTreeMap::from([("java".into(), false)]));
        assert!(!eligible(Path::new("src/App.java"), &config));
        config.enabled = Some(false);
        assert!(!eligible(Path::new("src/test.py"), &config));
    }
}
