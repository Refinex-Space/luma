mod application;
pub(crate) mod parameters;
mod results;
#[cfg(feature = "test-support")]
pub use application::ApplicationPreview;
pub(crate) use application::{
    Initial as ApplicationSource, open as edit_application, visible_field,
};

use crate::{NewProcessMode, debugger_panel::DebugPanel, run_toolbar::toolbar};
use dap::DapRegistry;
use editor::{Editor, SelectionEffects, actions::ReviewJavaTest, scroll::Autoscroll};
use gpui::{
    Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, PromptButton, PromptLevel,
    ScrollStrategy, Task, UniformListScrollHandle, WeakEntity, actions, uniform_list,
};
use language::{Buffer, LocalFile as _};
use project::{
    Event, File, Project, ProjectPath, WorktreeId,
    debugger::java::{
        JavaCatalog, JavaTestResult, TestClass, TestMethod, TestRerun, TestScope, TestSpec,
        TestState, scenario,
    },
    java_context::TestRelation,
    maven::test_run::{TestCase, TestOutcome, TestStatus},
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use task::DebugScenario;
use text::{Point, ToPoint as _};
use ui::{ContextMenu, ListItem, PopoverMenu, Tooltip, prelude::*};
use ui_input::InputField;
use util::ResultExt as _;
use workspace::{Item, Workspace};

actions!(
    java,
    [
        /// Shows Java tests and recent results for the current worktree.
        ShowJavaTests,
        /// Runs a Java main class with its module's JDK.
        RunMain,
        /// Edits a Java application and selects it for Run and Debug.
        EditApplication,
        /// Starts a Java main class with the JDT debugger.
        DebugMain,
        /// Runs the selected Java tests.
        RunJavaTests,
        /// Repeats the complete Maven selection in the current Java test results.
        RerunJavaTests,
        /// Repeats failed invocations or methods at the scope shown in Java test results.
        RerunFailedJavaTests,
        /// Toggles the filter for failed Java test cases in the current results.
        ToggleFailedJavaTests,
        /// Debugs the selected Java tests.
        DebugJavaTests,
        /// Chooses a local JDWP port and project for the Java debugger.
        AttachJavaDebugger,
        /// Downloads and verifies the Java debug and test plugins after confirmation.
        InstallJavaDebugTools,
    ]
);

pub(super) fn register(workspace: &mut Workspace, _: &mut Context<Workspace>) {
    workspace
        .register_action(|ws, review: &ReviewJavaTest, window, cx| {
            show_workspace(ws, View::Tests, None, Some(review.clone()), window, cx)
        })
        .register_action(|ws, _: &ShowJavaTests, window, cx| {
            show(ws, View::Tests, None, window, cx)
        })
        .register_action(|ws, _: &RunMain, window, cx| {
            launch_main(ws, NewProcessMode::Task, window, cx)
        })
        .register_action(|ws, _: &EditApplication, window, cx| {
            application::open(ws, None, window, cx)
        })
        .register_action(|ws, _: &DebugMain, window, cx| {
            launch_main(ws, NewProcessMode::Debug, window, cx)
        })
        .register_action(|ws, _: &RunJavaTests, window, cx| {
            show(ws, View::Tests, Some(Command::Run), window, cx)
        })
        .register_action(|ws, _: &DebugJavaTests, window, cx| {
            show(ws, View::Tests, Some(Command::Debug), window, cx)
        })
        .register_action(|ws, _: &AttachJavaDebugger, window, cx| {
            show(ws, View::Attach, None, window, cx)
        })
        .register_action(|ws, _: &InstallJavaDebugTools, window, cx| {
            show(ws, View::Tests, Some(Command::Install), window, cx)
        });
}

pub(super) fn editor_target(
    workspace: &Workspace,
    cx: &App,
) -> Option<(WorktreeId, PathBuf, bool)> {
    let editor = workspace.active_item_as::<Editor>(cx)?;
    let editor = editor.read(cx);
    if editor.selections.count() != 1 {
        return None;
    }
    let buffer = editor.active_buffer(cx)?;
    let file = File::from_dyn(buffer.read(cx).file())?;
    if !file.is_local || file.is_private || file.path.extension() != Some("java") {
        return None;
    }
    let tree = file.worktree_id(cx);
    let path = file.abs_path(cx);
    let project = workspace.project().read(cx);
    let model = project.java_project(tree)?.snapshot()?;
    let (_, root) = model.source_ownership(&path)?;
    let root = root?;
    (root.generated.is_none() && project.is_local() && !project.is_shared())
        .then_some((tree, path, root.test))
}

fn command(mode: NewProcessMode) -> Command {
    if mode == NewProcessMode::Debug {
        Command::Debug
    } else {
        Command::Run
    }
}

fn launch_main(
    workspace: &mut Workspace,
    mode: NewProcessMode,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let launched = toolbar(workspace)
        .is_some_and(|bar| bar.update(cx, |bar, cx| bar.launch_file(workspace, mode, window, cx)));
    if !launched {
        show(workspace, View::Main, Some(command(mode)), window, cx)
    }
}

pub(super) fn show_main_classes(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    show(workspace, View::Main, None, window, cx)
}

pub(super) fn show_test_context(
    workspace: &mut Workspace,
    mode: NewProcessMode,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    show(workspace, View::Tests, Some(command(mode)), window, cx)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum View {
    Tests,
    Results,
    Main,
    Attach,
}

impl View {
    fn label(self) -> &'static str {
        match self {
            Self::Tests => ui::t("Tests"),
            Self::Results => ui::t("Results"),
            Self::Main => ui::t("Main classes"),
            Self::Attach => ui::t("Attach"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Command {
    Run,
    Debug,
    Save,
    Install,
}

struct Source {
    tree: WorktreeId,
    path: PathBuf,
    line: u32,
    buffer: Entity<Buffer>,
    snapshot: text::BufferSnapshot,
    review: Option<ReviewJavaTest>,
}

impl Source {
    fn active(workspace: &Workspace, cx: &App) -> Option<Self> {
        let editor = workspace.active_item_as::<Editor>(cx)?;
        let editor = editor.read(cx);
        if editor.selections.count() != 1 {
            return None;
        }
        let (buffer, anchor) = editor
            .buffer()
            .read(cx)
            .text_anchor_for_position(editor.selections.newest_anchor().start, cx)?;
        let document = buffer.read(cx);
        let file = File::from_dyn(document.file())?;
        if !file.is_local || file.is_private || file.path.extension() != Some("java") {
            return None;
        }
        Some(Self {
            tree: file.worktree_id(cx),
            path: file.abs_path(cx),
            line: anchor.to_point(document).row.checked_add(1)?,
            snapshot: document.text_snapshot(),
            review: None,
            buffer,
        })
    }

    fn unchanged(&self, cx: &App) -> bool {
        let buffer = self.buffer.read(cx);
        !buffer.is_dirty()
            && buffer.text_snapshot().version() == self.snapshot.version()
            && File::from_dyn(buffer.file()).is_some_and(|file| {
                file.is_local
                    && !file.is_private
                    && file.worktree_id(cx) == self.tree
                    && file.abs_path(cx) == self.path
            })
    }

    fn review_current(&self, project: &Project, cx: &App) -> bool {
        self.review.as_ref().is_some_and(|review| {
            review
                .relation
                .matches_location(self.tree, &self.path, self.line)
                && self.unchanged(cx)
                && review.relation.is_current(project, cx)
        })
    }
}

fn show(
    workspace: &mut Workspace,
    view: View,
    command: Option<Command>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    show_workspace(workspace, view, command, None, window, cx)
}

fn show_workspace(
    workspace: &mut Workspace,
    view: View,
    command: Option<Command>,
    review: Option<ReviewJavaTest>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let active = workspace.active_item_as::<JavaWorkspace>(cx);
    let mut source = Source::active(workspace, cx);
    let reviewing = review.is_some();
    if let Some(source) = &mut source {
        source.review = review;
    }
    let tree = if let Some(item) = &active {
        item.read(cx).tree
    } else if let Some(source) = &source {
        Some(source.tree)
    } else {
        let project = project.read(cx);
        workspace
            .active_item(cx)
            .and_then(|item| item.project_path(cx))
            .or_else(|| {
                project
                    .active_entry()
                    .and_then(|entry| project.path_for_entry(entry, cx))
            })
            .map(|path| path.worktree_id)
            .or_else(|| {
                let mut trees = project.visible_worktrees(cx);
                let tree = trees.next()?.read(cx).id();
                trees.next().is_none().then_some(tree)
            })
    };
    let item = if let Some(item) = workspace.item_of_type::<JavaWorkspace>(cx) {
        workspace.activate_item(&item, true, true, window, cx);
        item
    } else {
        let owner = cx.weak_entity();
        let item = cx.new(|cx| JavaWorkspace::new(owner, project, cx));
        workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        item
    };

    // Starting a session or editing debug.json can update this workspace again.
    window.defer(cx, move |window, cx| {
        item.update(cx, |item, cx| {
            if item.pending.is_some() {
                return;
            }
            if reviewing
                && source
                    .as_ref()
                    .is_none_or(|source| !source.review_current(item.project.read(cx), cx))
            {
                item.invalidate(cx);
                return;
            }
            if item.tree != tree {
                item.clear();
                item.tree = tree;
            }
            if command == Some(Command::Install) && tree.is_some() {
                item.install(window, cx);
            } else if active.is_some() && item.current(cx) {
                if item.view == view
                    && item.selected
                    && let Some(command) = command
                {
                    item.execute(command, window, cx);
                } else {
                    item.switch(view, window, cx);
                }
            } else {
                item.switch(view, window, cx);
                item.refresh(source, command, window, cx);
            }
        });
    });
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Node {
    Module(String),
    Package(String, String),
    Class(usize),
    Method(usize, usize),
    Main(usize),
    Attach(String),
    Result(String),
    Case(usize),
}

impl Node {
    fn depth(&self) -> usize {
        match self {
            Self::Package(..) | Self::Case(_) => 1,
            Self::Class(_) => 2,
            Self::Method(..) => 3,
            _ => 0,
        }
    }

    fn expandable(&self) -> bool {
        matches!(
            self,
            Self::Module(_) | Self::Package(..) | Self::Class(_) | Self::Result(_)
        )
    }

    fn test_spec(
        &self,
        classes: &[TestClass],
        methods: &BTreeMap<usize, Vec<TestMethod>>,
        integration: bool,
    ) -> Option<(String, TestSpec)> {
        let (module, scope, names) = match self {
            Self::Module(module) => (module, TestScope::Module, Vec::new()),
            Self::Package(module, package) => (module, TestScope::Package, vec![package.clone()]),
            Self::Class(index) => {
                let class = classes.get(*index)?;
                (&class.module, TestScope::Class, vec![class.class.clone()])
            }
            Self::Method(index, method) => {
                let class = classes.get(*index)?;
                let method = methods.get(index)?.get(*method)?;
                (
                    &class.module,
                    TestScope::Method,
                    vec![format!("{}#{}", class.class, method.name)],
                )
            }
            _ => return None,
        };
        Some((
            module.clone(),
            TestSpec {
                scope,
                names,
                integration,
            },
        ))
    }
}

fn class_parts(class: &TestClass) -> (&str, &str) {
    class.class.rsplit_once('.').unwrap_or(("", &class.class))
}

fn unique_index<T>(items: &[T], matches: impl Fn(&T) -> bool) -> Option<usize> {
    let mut found = items.iter().enumerate().filter(|(_, item)| matches(item));
    let (index, _) = found.next()?;
    found.next().is_none().then_some(index)
}

fn declaration_at_line(
    index: usize,
    class_line: u32,
    methods: &[TestMethod],
    line: u32,
) -> Option<Node> {
    // JDT supplies declaration starts. Running the entire class for a gap
    // between methods or two declarations on one line would broaden the request.
    if class_line == line {
        return (!methods.iter().any(|method| method.line == line)).then_some(Node::Class(index));
    }
    unique_index(methods, |method| method.line == line).map(|method| Node::Method(index, method))
}

fn review_class(classes: &[TestClass], path: &Path, module: &str, name: &str) -> Option<usize> {
    // Maven also applies -Dtest to prerequisite modules. Even a path match
    // cannot disambiguate two classes with the same qualified name.
    let index = unique_index(classes, |class| class.class == name)?;
    let class = classes.get(index)?;
    (class.module == module && class.path == path).then_some(index)
}

fn review_method(
    index: usize,
    methods: &[TestMethod],
    name: &str,
    matches_line: impl Fn(u32) -> bool,
) -> Option<Node> {
    let method = unique_index(methods, |method| method.name == name)?;
    matches_line(methods.get(method)?.line).then_some(Node::Method(index, method))
}

fn jdwp_port(input: &str) -> Option<u16> {
    let input = input.trim();
    if !input.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    input.parse::<u16>().ok().filter(|value| *value != 0)
}

fn test_label(module: &str, spec: &TestSpec) -> String {
    let runner = if spec.integration {
        "Failsafe"
    } else {
        "Surefire"
    };
    let target = match spec.scope {
        TestScope::Failed => ui::t("Rerun failed tests"),
        TestScope::Module => ui::t("Module"),
        _ => spec
            .names
            .first()
            .filter(|name| !name.is_empty())
            .map(String::as_str)
            .unwrap_or(ui::t("Default package")),
    };
    format!("{module} · {runner} · {target}")
}

#[derive(Default)]
struct Group {
    cases: Vec<usize>,
    engine: Option<String>,
    failed: usize,
    skipped: usize,
    duration: u64,
}

#[derive(Default)]
struct Results {
    groups: BTreeMap<String, Group>,
    skipped: usize,
    failures: BTreeSet<usize>,
    first_error: Option<usize>,
}

impl Results {
    fn from_cases(cases: &[TestCase]) -> Self {
        let mut summary = Self::default();
        for (index, case) in cases.iter().enumerate() {
            let group = summary.groups.entry(case.class.clone()).or_default();
            group.cases.push(index);
            group.duration = group.duration.saturating_add(case.duration_ms);
            match case.status {
                TestStatus::Failed | TestStatus::Error => {
                    group.failed += 1;
                    summary.failures.insert(index);
                    if case.status == TestStatus::Error && summary.first_error.is_none() {
                        summary.first_error = Some(index);
                    }
                }
                TestStatus::Skipped => {
                    group.skipped += 1;
                    summary.skipped += 1;
                }
                TestStatus::Passed => {}
            }
        }
        summary
    }
}

pub(super) fn test_status(outcome: TestOutcome, current: bool) -> (&'static str, Color) {
    if !current {
        return (ui::t("Test results are out of date"), Color::Warning);
    }
    let color = match outcome {
        TestOutcome::Passed => Color::Success,
        TestOutcome::Failed => Color::Error,
        TestOutcome::Cancelled => Color::Muted,
        TestOutcome::NoTarget
        | TestOutcome::AllSkipped
        | TestOutcome::MissingReport
        | TestOutcome::Truncated => Color::Warning,
    };
    (outcome.label(), color)
}

#[derive(Default)]
struct Tree {
    modules: BTreeMap<String, BTreeMap<String, Vec<usize>>>,
    methods: BTreeMap<usize, Vec<TestMethod>>,
    requests: BTreeMap<usize, Task<()>>,
    attach: BTreeSet<String>,
    expanded: BTreeSet<Node>,
    selections: BTreeMap<View, Node>,
    result: Option<Arc<JavaTestResult>>,
    summary: Results,
    show_all: bool,
    rows: Vec<Node>,
}

impl Tree {
    fn rebuild(&mut self, view: View, catalog: &JavaCatalog) {
        self.rows.clear();
        match view {
            View::Tests => {
                for (module, packages) in &self.modules {
                    let node = Node::Module(module.clone());
                    let expanded = self.expanded.contains(&node);
                    self.rows.push(node);
                    if !expanded {
                        continue;
                    }
                    for (package, classes) in packages {
                        let node = Node::Package(module.clone(), package.clone());
                        let expanded = self.expanded.contains(&node);
                        self.rows.push(node);
                        if !expanded {
                            continue;
                        }
                        for &index in classes {
                            self.rows.push(Node::Class(index));
                            if self.expanded.contains(&Node::Class(index))
                                && let Some(methods) = self.methods.get(&index)
                            {
                                self.rows.extend(
                                    (0..methods.len()).map(|method| Node::Method(index, method)),
                                );
                            }
                        }
                    }
                }
            }
            View::Main => self
                .rows
                .extend((0..catalog.applications.len()).map(Node::Main)),
            View::Attach => self
                .rows
                .extend(self.attach.iter().cloned().map(Node::Attach)),
            View::Results => {
                let failed_only = !self.show_all && !self.summary.failures.is_empty();
                for (class, group) in &self.summary.groups {
                    if failed_only && group.failed == 0 {
                        continue;
                    }
                    let node = Node::Result(class.clone());
                    let expanded = self.expanded.contains(&node);
                    self.rows.push(node);
                    if expanded {
                        self.rows.extend(
                            group
                                .cases
                                .iter()
                                .copied()
                                .filter(|index| {
                                    !failed_only || self.summary.failures.contains(index)
                                })
                                .map(Node::Case),
                        );
                    }
                }
            }
        }
    }
}

struct JavaWorkspace {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    focus: FocusHandle,
    tree: Option<WorktreeId>,
    catalog: Option<JavaCatalog>,
    data: Tree,
    view: View,
    integration: bool,
    port: Option<Entity<InputField>>,
    cursor: usize,
    selected: bool,
    reviewed: Option<Source>,
    scroll: UniformListScrollHandle,
    message: Option<(String, Color)>,
    loading: Option<Task<()>>,
    pending: Option<(Command, Task<()>)>,
    navigation: Option<Task<()>>,
}

impl JavaWorkspace {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&project, |this, _, cx| {
            if this.current(cx) {
                this.sync_results(cx);
            }
            cx.notify();
        })
        .detach();
        cx.subscribe(&project, |this, _, event, cx| {
            match event {
                Event::WorktreeRemoved(id) if this.tree == Some(*id) => this.tree = None,
                Event::BufferEdited { .. } | Event::WorktreeUpdatedEntries(..)
                    if this.reviewed.as_ref().is_some_and(|source| {
                        !source.review_current(this.project.read(cx), cx)
                    }) => {}
                Event::RemoteIdChanged(_) | Event::Closed => {}
                _ => return,
            }
            this.invalidate(cx);
        })
        .detach();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            cx.subscribe(&trust, |this, _, event, cx| {
                if let TrustedWorktreesEvent::Restricted(owner, _) = event
                    && *owner == this.project.read(cx).worktree_store().downgrade()
                    && !this.authorized(cx)
                {
                    this.invalidate(cx);
                }
            })
            .detach();
        }
        Self {
            workspace,
            project,
            focus: cx.focus_handle().tab_index(0).tab_stop(true),
            tree: None,
            catalog: None,
            data: Tree::default(),
            view: View::Tests,
            integration: false,
            port: None,
            cursor: 0,
            selected: false,
            reviewed: None,
            scroll: UniformListScrollHandle::new(),
            message: None,
            loading: None,
            pending: None,
            navigation: None,
        }
    }

    fn authorized(&self, cx: &mut App) -> bool {
        let Some(tree) = self.tree else { return false };
        let project = self.project.read(cx);
        if !project.is_local()
            || project.is_shared()
            || !project
                .visible_worktrees(cx)
                .any(|entry| entry.read(cx).id() == tree)
        {
            return false;
        }
        let store = project.worktree_store();
        TrustedWorktrees::try_get_global(cx)
            .is_some_and(|trust| trust.update(cx, |trust, cx| trust.can_trust(&store, tree, cx)))
    }

    fn clear(&mut self) {
        self.catalog = None;
        self.reviewed = None;
        self.loading = None;
        self.pending = None;
        self.navigation = None;
        self.data = Tree::default();
        self.port = None;
        self.message = None;
        self.reset_cursor();
    }

    fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.clear();
        self.error(ui::t("Java project changed. Refresh to continue."), cx);
    }

    fn current(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(catalog) = &self.catalog else {
            return false;
        };
        if self.tree != Some(catalog.tree)
            || !catalog.is_current(cx)
            || self
                .reviewed
                .as_ref()
                .is_some_and(|source| !source.review_current(self.project.read(cx), cx))
        {
            self.invalidate(cx);
            return false;
        }
        true
    }

    fn error(&mut self, message: impl ToString, cx: &mut Context<Self>) {
        self.message = Some((ui::t(&message.to_string()).to_owned(), Color::Error));
        cx.notify();
    }

    fn reset_cursor(&mut self) {
        self.cursor = 0;
        self.selected = false;
        self.scroll = UniformListScrollHandle::new();
    }

    fn select(&mut self, index: usize) {
        let Some(next) = self.data.rows.get(index) else {
            return;
        };
        if self.view == View::Tests && self.reviewed.is_some() {
            // Results can temporarily hide the selected test. Re-selecting it
            // must not turn a reviewed launch into an unrestricted selection.
            let previous = if self.selected {
                self.data.rows.get(self.cursor)
            } else {
                self.data.selections.get(&View::Tests)
            };
            if previous != Some(next) {
                self.reviewed = None;
            }
        }
        self.cursor = index;
        self.selected = true;
        self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
    }

    fn test_relation(&self) -> Option<TestRelation> {
        let source = self.reviewed.as_ref()?;
        Some(source.review.as_ref()?.relation.clone())
    }

    fn rebuild(&mut self) {
        if let Some(catalog) = &self.catalog {
            let previous = self.data.rows.get(self.cursor).cloned();
            self.data.rebuild(self.view, catalog);
            if let Some(previous) = previous
                && let Some(index) = self.data.rows.iter().position(|row| *row == previous)
            {
                self.cursor = index;
            } else {
                self.reset_cursor();
                if let Some(target) = self.data.selections.get(&self.view)
                    && let Some(index) = self.data.rows.iter().position(|row| row == target)
                {
                    self.select(index);
                } else if matches!(self.view, View::Main | View::Attach)
                    && self.data.rows.len() == 1
                {
                    self.select(0);
                }
            }
        }
    }

    fn switch(&mut self, view: View, window: &mut Window, cx: &mut Context<Self>) {
        if self.view != view {
            if self.selected
                && let Some(node) = self.data.rows.get(self.cursor)
            {
                self.data.selections.insert(self.view, node.clone());
            }
            self.view = view;
            self.reset_cursor();
            self.rebuild();
        }
        if self.view == View::Attach && self.port.is_none() {
            self.port =
                Some(cx.new(|cx| InputField::new(window, cx, ui::t("JDWP port")).tab_index(0)));
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn sync_results(&mut self, cx: &App) {
        let Some(catalog) = &self.catalog else { return };
        let result = match self.project.read(cx).java_tests() {
            TestState::Finished(result) if result.tree == catalog.tree => Some(result.clone()),
            _ => None,
        };
        match (&self.data.result, &result) {
            (None, None) => return,
            (Some(old), Some(new)) if Arc::ptr_eq(old, new) => return,
            _ => {}
        }
        self.data
            .expanded
            .retain(|node| !matches!(node, Node::Result(_)));
        self.data.selections.remove(&View::Results);
        self.data.summary = result
            .as_ref()
            .map(|result| Results::from_cases(&result.report.cases))
            .unwrap_or_default();
        if let Some(result) = &result {
            for class in &catalog.classes {
                if class.module == result.module
                    && let Some(group) = self.data.summary.groups.get_mut(&class.class)
                {
                    group.engine = Some(class.engine.clone());
                }
            }
        }
        for (class, group) in &self.data.summary.groups {
            if group.failed > 0 || self.data.summary.groups.len() == 1 {
                self.data.expanded.insert(Node::Result(class.clone()));
            }
        }
        self.data.result = result;
        if self.view == View::Results {
            self.reset_cursor();
            self.rebuild();
            self.select_first_failure();
        }
    }

    fn refresh(
        &mut self,
        source: Option<Source>,
        command: Option<Command>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending.is_some() {
            return;
        }
        let view = self.view;
        self.clear();
        self.switch(view, window, cx);
        let Some(tree) = self.tree else { return };
        if !self.authorized(cx) {
            self.error(ui::t("Open a trusted, unshared local worktree"), cx);
            return;
        }
        let discovery = self
            .project
            .update(cx, |project, cx| project.java_catalog(tree, cx));
        self.loading = Some(cx.spawn_in(window, async move |this, cx| {
            let result = discovery.await;
            this.update_in(cx, |this, window, cx| {
                this.loading = None;
                let catalog = match result {
                    Ok(catalog) if catalog.tree == tree && catalog.is_current(cx) => catalog,
                    Ok(_) => return this.invalidate(cx),
                    Err(error) => return this.error(error, cx),
                };
                if let Some(snapshot) = this
                    .project
                    .read(cx)
                    .java_project(tree)
                    .and_then(|state| state.snapshot())
                {
                    this.data
                        .attach
                        .extend(snapshot.modules().filter_map(|module| module.name.clone()));
                }
                for (index, class) in catalog.classes.iter().enumerate() {
                    let (package, _) = class_parts(class);
                    this.data
                        .modules
                        .entry(class.module.clone())
                        .or_default()
                        .entry(package.to_owned())
                        .or_default()
                        .push(index);
                }
                if let Some((module, packages)) = this.data.modules.first_key_value()
                    && this.data.modules.len() == 1
                {
                    this.data.expanded.insert(Node::Module(module.clone()));
                    if let Some(package) = packages.keys().next()
                        && packages.len() == 1
                    {
                        this.data
                            .expanded
                            .insert(Node::Package(module.clone(), package.clone()));
                    }
                }
                this.catalog = Some(catalog);
                this.sync_results(cx);
                this.rebuild();
                if this.view == view
                    && let Some(source) = source
                {
                    this.select_source(source, command, window, cx);
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn can_start_from_editor(&self, source: &Source, cx: &Context<Self>) -> bool {
        source.unchanged(cx)
            && self
                .workspace
                .upgrade()
                .and_then(|workspace| workspace.read(cx).active_item_as::<Self>(cx))
                .is_some_and(|active| active.entity_id() == cx.entity_id())
    }

    fn select_source(
        &mut self,
        source: Source,
        command: Option<Command>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.view == View::Tests && command.is_some() && source.buffer.read(cx).is_dirty() {
            self.error(ui::t("Save changes before running Java tests"), cx);
            return;
        }
        let Some(catalog) = &self.catalog else { return };
        if self.view == View::Main {
            if command.is_some() && source.buffer.read(cx).is_dirty() {
                return self.error(
                    ui::t("Save the Java source file before launching the application."),
                    cx,
                );
            }
            if let Some(index) =
                unique_index(&catalog.applications, |main| main.path == source.path)
            {
                self.select(index);
                if let Some(command @ (Command::Run | Command::Debug)) = command
                    && self.can_start_from_editor(&source, cx)
                {
                    self.execute(command, window, cx);
                }
            } else {
                self.selected = false;
            }
            return;
        }
        if self.view != View::Tests {
            return;
        }
        let index = if let Some(review) = &source.review {
            self.selected = false;
            if !source.review_current(self.project.read(cx), cx) {
                return self.invalidate(cx);
            }
            let Some(index) = review_class(
                &catalog.classes,
                &source.path,
                review.relation.module(),
                review.relation.class(),
            ) else {
                return self.error(
                    ui::t("No tests match the selected module, scope and runner"),
                    cx,
                );
            };
            index
        } else {
            let Some(index) = unique_index(&catalog.classes, |class| class.path == source.path)
            else {
                return;
            };
            index
        };
        let Some(class) = catalog.classes.get(index) else {
            return;
        };
        let (package, _) = class_parts(class);
        self.data
            .expanded
            .insert(Node::Module(class.module.clone()));
        self.data
            .expanded
            .insert(Node::Package(class.module.clone(), package.to_owned()));
        self.data.expanded.insert(Node::Class(index));
        self.rebuild();
        if let Some(row) = self
            .data
            .rows
            .iter()
            .position(|row| *row == Node::Class(index))
        {
            self.select(row);
            // While discovery is pending, Enter must not widen a method review
            // to an entire class.
            self.selected = source.review.is_none();
        }
        self.load_methods(index, Some((source, command)), window, cx);
    }

    fn load_methods(
        &mut self,
        index: usize,
        source: Option<(Source, Option<Command>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.data.requests.contains_key(&index) || self.data.methods.contains_key(&index) {
            return;
        }
        let Some(catalog) = &self.catalog else { return };
        let Some(class) = catalog.classes.get(index) else {
            return;
        };
        let class_line = class.line;
        let request = catalog.methods(class, cx);
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = request.await;
            this.update_in(cx, |this, window, cx| {
                this.data.requests.remove(&index);
                if !this.current(cx) {
                    return;
                }
                let methods = match result {
                    Ok(methods) => methods,
                    Err(error) => {
                        this.data.expanded.remove(&Node::Class(index));
                        return this.error(error, cx);
                    }
                };
                this.data.methods.insert(index, methods);
                this.rebuild();
                cx.notify();
                if let Some((source, command)) = source
                    && this.view == View::Tests
                    && this.data.rows.get(this.cursor) == Some(&Node::Class(index))
                    && this.data.expanded.contains(&Node::Class(index))
                    && let Some(methods) = this.data.methods.get(&index)
                {
                    if let Some(review) = &source.review {
                        if this.selected {
                            return;
                        }
                        let current = this.can_start_from_editor(&source, cx)
                            && source.review_current(this.project.read(cx), cx);
                        let Some(target) =
                            review_method(index, methods, review.relation.method(), |line| {
                                current
                                    && review.relation.matches_location(
                                        source.tree,
                                        &source.path,
                                        line,
                                    )
                            })
                            .and_then(|target| {
                                this.data.rows.iter().position(|row| *row == target)
                            })
                        else {
                            return this
                                .error(ui::t("Java project changed. Refresh to continue."), cx);
                        };
                        this.select(target);
                        this.reviewed = Some(source);
                        return;
                    }
                    if !this.can_start_from_editor(&source, cx) {
                        return;
                    }
                    let Some(target) = declaration_at_line(index, class_line, methods, source.line)
                    else {
                        if command.is_some() {
                            this.selected = false;
                        }
                        return;
                    };
                    let Some(row) = this.data.rows.iter().position(|row| *row == target) else {
                        return;
                    };
                    this.select(row);
                    if let Some(command) = command {
                        this.execute(command, window, cx);
                    }
                }
            })
            .log_err();
        });
        self.data.requests.insert(index, task);
    }

    fn running(&self, cx: &App) -> bool {
        matches!(self.project.read(cx).java_tests(), TestState::Running { tree, .. } if Some(*tree) == self.tree)
    }

    fn install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        if !self.authorized(cx) {
            self.error(ui::t("Open a trusted, unshared local worktree"), cx);
            return;
        }
        self.loading = None;
        self.message = None;
        let answer = window.prompt(
            PromptLevel::Warning,
            ui::t("Download and install Java debug and test tools?"),
            Some(ui::t("Luma will download pinned VSIX packages and verify their checksums before loading the plugins in JDT LS.")),
            &[PromptButton::new(ui::t("Install")), PromptButton::cancel(ui::t("Cancel"))],
            cx,
        );
        let task = cx.spawn(async move |this, cx| {
            let confirmed = answer.await == Ok(0);
            let request = this.update(cx, |this, cx| {
                if !confirmed || !this.authorized(cx) {
                    this.pending = None;
                    cx.notify();
                    return None;
                }
                this.message = Some((
                    ui::t("Installing Java debug and test tools…").to_string(),
                    Color::Muted,
                ));
                cx.notify();
                Some(
                    this.project
                        .update(cx, |project, cx| project.install_java_debug_tools(cx)),
                )
            });
            let Some(request) = request.log_err().flatten() else {
                return;
            };
            let result = request.await;
            this.update(cx, |this, cx| {
                this.pending = None;
                match result {
                    Ok(_) => {
                        this.message = Some((
                            ui::t("Restart JDT LS to load the installed tools.").to_string(),
                            Color::Success,
                        ))
                    }
                    Err(error) => this.error(error, cx),
                }
                cx.notify();
            })
            .log_err();
        });
        self.pending = Some((Command::Install, task));
        cx.notify();
    }

    fn execute(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected || self.pending.is_some() || !self.current(cx) {
            return;
        }
        self.message = None;
        let (Some(node), Some(catalog)) = (self.data.rows.get(self.cursor), &self.catalog) else {
            return;
        };
        let scenario = match node {
            Node::Main(index) => {
                let Some(main) = catalog.applications.get(*index) else {
                    return;
                };
                let Some(snapshot) = self
                    .project
                    .read(cx)
                    .java_project(catalog.tree)
                    .and_then(|project| project.snapshot())
                else {
                    return self.invalidate(cx);
                };
                match main.application(snapshot) {
                    Ok(scenario) => scenario,
                    Err(error) => return self.error(error, cx),
                }
            }
            Node::Attach(module) => {
                let Some(port) = self
                    .port
                    .as_ref()
                    .and_then(|field| jdwp_port(&field.read(cx).text(cx)))
                else {
                    self.error(ui::t("Enter a local JDWP port from 1 to 65535"), cx);
                    if let Some(port) = &self.port {
                        port.focus_handle(cx).focus(window, cx);
                    }
                    return;
                };
                scenario(
                    format!("{module} · JDWP 127.0.0.1:{port}"),
                    json!({"request":"attach","projectName":module,"hostName":"127.0.0.1","port":port}),
                )
            }
            _ => {
                let Some((module, spec)) =
                    node.test_spec(&catalog.classes, &self.data.methods, self.integration)
                else {
                    return;
                };
                let label = test_label(&module, &spec);
                if command == Command::Run {
                    self.run_tests(module, spec, label, self.test_relation(), window, cx);
                    return;
                }
                scenario(
                    label,
                    json!({"request":"launch","projectName":module,"test":spec}),
                )
            }
        };
        self.dispatch(scenario, command, window, cx);
    }

    fn dispatch(
        &mut self,
        scenario: DebugScenario,
        command: Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tree) = self.tree else { return };
        if command == Command::Save && self.view == View::Main {
            let owner = self.workspace.clone();
            let current = cx.entity_id();
            window.defer(cx, move |window, cx| {
                owner
                    .update(cx, |workspace, cx| {
                        if workspace
                            .active_item(cx)
                            .is_some_and(|item| item.item_id() == current)
                        {
                            application::open(
                                workspace,
                                Some((tree, ApplicationSource::Main(scenario))),
                                window,
                                cx,
                            );
                        }
                    })
                    .log_err();
            });
            return;
        }
        if command == Command::Run && self.view == View::Main {
            let Some(owner) = self.workspace.upgrade() else {
                return;
            };
            let Some(bar) = toolbar(owner.read(cx)) else {
                return self.error(ui::t("Task failed to start"), cx);
            };
            // Capture the active item only after the current item update ends.
            let current = cx.entity_id();
            window.defer(cx, move |window, cx| {
                let workspace = owner.read(cx);
                if workspace
                    .active_item(cx)
                    .is_some_and(|item| item.item_id() == current)
                {
                    bar.update(cx, |bar, cx| bar.run_main(tree, scenario, window, cx));
                }
            });
            return;
        }
        let relation = if command == Command::Debug && self.view == View::Tests {
            self.test_relation()
        } else {
            None
        };
        let Some(panel) = self
            .workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).panel::<DebugPanel>(cx))
        else {
            self.error(ui::t("Java debugger is unavailable"), cx);
            return;
        };
        if command == Command::Save {
            let Some(root) = self.project.read(cx).worktree_for_id(tree, cx) else {
                return;
            };
            let path = paths::local_debug_file_relative_path();
            if path.ancestors().any(|part| {
                root.read(cx).entry_for_path(part).is_some_and(|entry| {
                    entry.is_external || entry.is_private || entry.canonical_path.is_some()
                })
            }) {
                self.error(ui::t("Failed to edit debug.json"), cx);
                return;
            }
        } else if DapRegistry::global(cx).adapter(&scenario.adapter).is_none() {
            self.error(ui::t("Java debugger is unavailable"), cx);
            return;
        } else if self.view == View::Tests {
            self.switch(View::Results, window, cx);
        }
        // Either panel operation can activate a different item. Let the pane
        // deactivate us after the JavaWorkspace update has finished.
        let task = cx.spawn_in(window, async move |this, cx| {
            if !this
                .update(cx, |this, cx| this.tree == Some(tree) && this.current(cx))
                .unwrap_or(false)
            {
                return;
            }
            let result = if command == Command::Save {
                match cx.update(|window, cx| {
                    panel.update(cx, |panel, cx| {
                        panel.save_scenario(scenario, tree, window, cx)
                    })
                }) {
                    Ok(save) => save.await,
                    Err(error) => Err(error),
                }
            } else {
                cx.update(|window, cx| {
                    panel.update(cx, |panel, cx| {
                        if let Some(relation) = relation {
                            panel.start_reviewed_java_test(scenario, tree, relation, window, cx);
                        } else {
                            panel.start_session(
                                scenario,
                                Default::default(),
                                None,
                                Some(tree),
                                window,
                                cx,
                            );
                        }
                    });
                })
            };
            this.update(cx, |this, cx| {
                this.pending = None;
                if let Err(error) = result {
                    this.error(error, cx);
                }
                cx.notify();
            })
            .log_err();
        });
        self.pending = Some((command, task));
        cx.notify();
    }

    fn run_tests(
        &mut self,
        module: String,
        spec: TestSpec,
        label: String,
        relation: Option<TestRelation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending.is_some() || self.running(cx) || !self.current(cx) {
            return;
        }
        let Some(catalog) = &self.catalog else { return };
        let run = catalog.run_with_relation(module, spec, label, relation, cx);
        self.follow_run(run, window, cx);
    }

    fn follow_run(
        &mut self,
        run: Task<anyhow::Result<()>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.message = None;
        self.switch(View::Results, window, cx);
        let task = cx.spawn(async move |this, cx| {
            let result = run.await;
            this.update(cx, |this, cx| {
                this.pending = None;
                if let Err(error) = result {
                    this.error(error, cx);
                } else {
                    this.sync_results(cx);
                }
                cx.notify();
            })
            .log_err();
        });
        self.pending = Some((Command::Run, task));
        cx.notify();
    }

    fn rerun(&mut self, scope: TestRerun, window: &mut Window, cx: &mut Context<Self>) {
        if self.view != View::Results
            || self.pending.is_some()
            || self.running(cx)
            || !self.current(cx)
        {
            return;
        }
        let (Some(catalog), Some(result)) = (&self.catalog, &self.data.result) else {
            return;
        };
        if !result.is_current(self.project.read(cx), cx)
            || (scope == TestRerun::Failed && result.failed_selection().is_none())
        {
            return;
        }
        let run = catalog.rerun(result.clone(), scope, cx);
        self.follow_run(run, window, cx);
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if matches!(self.pending, Some((Command::Run, _))) {
            self.pending = None;
        }
        if self.running(cx) && self.authorized(cx) {
            self.project
                .update(cx, |project, cx| project.cancel_java_tests(cx));
        }
        cx.notify();
    }

    fn location(&self, node: &Node) -> Option<(PathBuf, u32)> {
        let catalog = self.catalog.as_ref()?;
        match node {
            Node::Main(index) => Some((catalog.applications.get(*index)?.path.clone(), 1)),
            Node::Class(index) => {
                let class = catalog.classes.get(*index)?;
                Some((class.path.clone(), class.line))
            }
            Node::Method(index, method) => Some((
                catalog.classes.get(*index)?.path.clone(),
                self.data.methods.get(index)?.get(*method)?.line,
            )),
            Node::Case(index) => self.data.result.as_ref()?.locations.get(*index)?.clone(),
            _ => None,
        }
    }

    fn source_path(&self, path: &Path, cx: &App) -> Option<ProjectPath> {
        let project = self.project.read(cx);
        if !project.is_local()
            || project.is_shared()
            || !path.is_absolute()
            || path.extension()? != "java"
            || path
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            return None;
        }
        let location = project.find_project_path(path, cx)?;
        if location.worktree_id != self.tree? {
            return None;
        }
        let (root, relative) = project.find_worktree(path, cx)?;
        let root = root.read(cx);
        let settings = root.as_local()?.settings();
        if root.id() != location.worktree_id
            || settings.is_path_excluded(&relative)
            || settings.is_path_private(&relative)
            || !root.entry_for_path(&relative)?.is_file()
            || relative.ancestors().any(|part| {
                root.entry_for_path(part).is_some_and(|entry| {
                    entry.is_private || entry.is_external || entry.canonical_path.is_some()
                })
            })
        {
            return None;
        }
        Some(location)
    }

    fn open_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.current(cx) {
            return;
        }
        if self.view == View::Results
            && self
                .data
                .result
                .as_ref()
                .is_none_or(|result| !result.is_current(self.project.read(cx), cx))
        {
            self.error(ui::t("Test results are out of date"), cx);
            return;
        }
        let failure = ui::t("Java source is unavailable or outside this worktree");
        let Some((path, line)) = self
            .data
            .rows
            .get(self.cursor)
            .and_then(|row| self.location(row))
        else {
            self.error(failure, cx);
            return;
        };
        let Some(location) = self.source_path(&path, cx) else {
            self.error(failure, cx);
            return;
        };
        let request = self
            .project
            .update(cx, |project, cx| project.open_buffer(location, cx));
        self.navigation = Some(cx.spawn_in(window, async move |this, cx| {
            let result = request.await;
            cx.update(|window, cx| {
                let target = this.update(cx, |this, cx| {
                    this.navigation = None;
                    if !this.current(cx) {
                        return None;
                    }
                    let (Ok(buffer), Some(workspace), Some(row)) =
                        (result, this.workspace.upgrade(), line.checked_sub(1))
                    else {
                        this.error(failure, cx);
                        return None;
                    };
                    let text = buffer.read(cx);
                    if this.source_path(&path, cx).is_none()
                        || File::from_dyn(text.file()).is_none_or(|file| {
                            !file.is_local
                                || file.is_private
                                || Some(file.worktree_id(cx)) != this.tree
                                || file.abs_path(cx) != path
                        })
                        || row > text.max_point().row
                    {
                        this.error(failure, cx);
                        return None;
                    }
                    Some((workspace, buffer, row))
                });
                let Some((workspace, buffer, row)) = target.log_err().flatten() else {
                    return;
                };
                let editor = workspace.update(cx, |workspace, cx| {
                    workspace.open_project_item::<Editor>(
                        None, buffer, true, true, true, true, window, cx,
                    )
                });
                let point = Point::new(row, 0);
                editor.update(cx, |editor, cx| {
                    editor.change_selections(
                        SelectionEffects::scroll(Autoscroll::center()),
                        window,
                        cx,
                        |selections| selections.select_ranges([point..point]),
                    )
                });
            })
            .log_err();
        }));
    }

    fn toggle(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(node) = self.data.rows.get(index).cloned() else {
            return;
        };
        self.select(index);
        if node.expandable() {
            if !self.data.expanded.remove(&node) {
                self.data.expanded.insert(node.clone());
                if let Node::Class(index) = node {
                    self.load_methods(index, None, window, cx);
                }
            }
            self.rebuild();
        } else if self.location(&node).is_some() {
            self.open_source(window, cx);
        } else if matches!(node, Node::Attach(_))
            && let Some(port) = &self.port
        {
            port.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window) || event.keystroke.modifiers.modified() {
            return;
        }
        let Some(node) = self.data.rows.get(self.cursor) else {
            return;
        };
        let last = self.data.rows.len().saturating_sub(1);
        match event.keystroke.key.as_str() {
            "up" => self.select(self.cursor.saturating_sub(1)),
            "down" => self.select((self.cursor + 1).min(last)),
            "home" => self.select(0),
            "end" => self.select(last),
            "left" if self.data.expanded.contains(node) => self.toggle(self.cursor, window, cx),
            "left" => {
                if let Some(index) = self
                    .data
                    .rows
                    .iter()
                    .take(self.cursor)
                    .rposition(|row| row.depth() < node.depth())
                {
                    self.select(index);
                }
            }
            "right" if node.expandable() && !self.data.expanded.contains(node) => {
                self.toggle(self.cursor, window, cx)
            }
            "right" => {
                if self
                    .data
                    .rows
                    .get(self.cursor + 1)
                    .is_some_and(|row| row.depth() > node.depth())
                {
                    self.select(self.cursor + 1);
                }
            }
            "enter" | "space" => self.toggle(self.cursor, window, cx),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn row(&self, index: usize, window: &Window, cx: &Context<Self>) -> Option<AnyElement> {
        let catalog = self.catalog.as_ref()?;
        let node = self.data.rows.get(index)?;
        let (title, detail, icon, color) = match node {
            Node::Module(module) | Node::Attach(module) => (
                module.clone(),
                ui::t("Module").to_owned(),
                IconName::Box,
                Color::Accent,
            ),
            Node::Package(_, package) => (
                if package.is_empty() {
                    ui::t("Default package").to_string()
                } else {
                    package.clone()
                },
                String::new(),
                IconName::Folder,
                Color::Muted,
            ),
            Node::Main(index) => {
                let main = catalog.applications.get(*index)?;
                (
                    main.main_class.clone(),
                    main.module.clone(),
                    IconName::PlayOutlined,
                    Color::Success,
                )
            }
            Node::Class(index) => {
                let class = catalog.classes.get(*index)?;
                let detail = if self.data.requests.contains_key(index) {
                    ui::t("Loading…").to_owned()
                } else if self.data.methods.get(index).is_some_and(Vec::is_empty) {
                    ui::t("No test methods found").to_owned()
                } else {
                    class.engine.clone()
                };
                (
                    class_parts(class).1.to_owned(),
                    detail,
                    IconName::FileCode,
                    Color::Muted,
                )
            }
            Node::Method(class, method) => {
                let method = self.data.methods.get(class)?.get(*method)?;
                (
                    method.name.clone(),
                    format!(":{}", method.line),
                    IconName::Code,
                    Color::Muted,
                )
            }
            Node::Result(class) => {
                let group = self.data.summary.groups.get(class)?;
                let detail = format!(
                    "{} · {} ms",
                    group.engine.as_deref().unwrap_or_default(),
                    group.duration
                );
                (
                    class.clone(),
                    detail,
                    IconName::FileCode,
                    if group.failed > 0 {
                        Color::Error
                    } else {
                        Color::Muted
                    },
                )
            }
            Node::Case(index) => {
                let case = self.data.result.as_ref()?.report.cases.get(*index)?;
                let (status, icon, color) = match case.status {
                    TestStatus::Passed => {
                        let current = self
                            .data
                            .result
                            .as_ref()?
                            .is_current(self.project.read(cx), cx);
                        (
                            ui::t("Passed"),
                            IconName::Check,
                            if current {
                                Color::Success
                            } else {
                                Color::Muted
                            },
                        )
                    }
                    TestStatus::Failed => (ui::t("Failed"), IconName::XCircle, Color::Error),
                    TestStatus::Error => (ui::t("Error"), IconName::Warning, Color::Error),
                    TestStatus::Skipped => (ui::t("Skipped"), IconName::Dash, Color::Muted),
                };
                let detail = format!("{status} · {} ms", case.duration_ms);
                (results::case_title(case), detail, icon, color)
            }
        };
        let description = format!("{title}  {detail}");
        let active = self.cursor == index;
        let focused = active && self.focus.is_focused(window);
        Some(
            ListItem::new(("java-test-item", index))
                .height(rems_from_px(28_f32))
                .indent_level(node.depth() + 1)
                .indent_step_size(rems(1.).to_pixels(window.rem_size()))
                .toggle_state(active && (self.selected || focused))
                .when(focused, |item| item.aria_active_descendant())
                .aria_role(gpui::Role::Button)
                .aria_label(description.clone())
                .tooltip(Tooltip::text(description))
                .when(node.expandable(), |item| {
                    item.toggle(self.data.expanded.contains(node))
                        .always_show_disclosure_icon(true)
                        .on_toggle(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.focus.focus(window, cx);
                            this.toggle(index, window, cx);
                        }))
                })
                .start_slot(Icon::new(icon).size(IconSize::Small).color(color))
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .child(Label::new(title).truncate().size(LabelSize::Small))
                        .when(!detail.is_empty(), |row| {
                            row.child(Label::new(detail).truncate().size(LabelSize::Small).color(
                                if color == Color::Error {
                                    Color::Error
                                } else {
                                    Color::Muted
                                },
                            ))
                        }),
                )
                .on_click(
                    cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                        this.focus.focus(window, cx);
                        this.select(index);
                        if event.click_count() == 2
                            || this.data.rows.get(index).is_some_and(|node| {
                                node.expandable() && !this.data.expanded.contains(node)
                            })
                        {
                            this.toggle(index, window, cx);
                        }
                        cx.notify();
                    }),
                )
                .into_any_element(),
        )
    }

    fn worktrees(&self, cx: &Context<Self>) -> impl IntoElement {
        let project = self.project.read(cx);
        let mut choices = Vec::new();
        let mut label = ui::t("Choose a worktree").to_owned();
        if project.is_local() && !project.is_shared() {
            for worktree in project.visible_worktrees(cx) {
                let worktree = worktree.read(cx);
                let selected = self.tree == Some(worktree.id());
                if selected {
                    label = worktree.root_name().to_string();
                }
                choices.push((
                    worktree.id(),
                    worktree.abs_path().display().to_string(),
                    selected,
                ));
            }
        }
        let item = cx.weak_entity();
        PopoverMenu::new("java-worktrees")
            .trigger(
                Button::new("java-worktree", label)
                    .start_icon(Icon::new(IconName::Folder).size(IconSize::Small))
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                    .tab_index(0_isize)
                    .label_size(LabelSize::Small)
                    .truncate(true)
                    .disabled(choices.is_empty() || self.pending.is_some()),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for (id, path, selected) in choices.iter().cloned() {
                        let item = item.clone();
                        menu = menu.toggleable_entry(
                            path,
                            selected,
                            IconPosition::End,
                            None,
                            move |window, cx| {
                                item.update(cx, |this, cx| {
                                    if this.pending.is_none() {
                                        this.tree = Some(id);
                                        this.refresh(None, None, window, cx);
                                    }
                                })
                                .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn header(&self, cx: &Context<Self>) -> impl IntoElement {
        let running = self.running(cx) || matches!(self.pending, Some((Command::Run, _)));
        let waiting = self.pending.is_some() || self.tree.is_none();
        h_flex()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .flex_wrap()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                div()
                    .max_w(rems(16.))
                    .overflow_hidden()
                    .child(self.worktrees(cx)),
            )
            .child(
                IconButton::new("java-refresh", IconName::RotateCw)
                    .aria_label(ui::t("Refresh"))
                    .tooltip(Tooltip::text(ui::t("Refresh")))
                    .tab_index(0_isize)
                    .disabled(waiting || self.loading.is_some())
                    .on_click(
                        cx.listener(|this, _, window, cx| this.refresh(None, None, window, cx)),
                    ),
            )
            .children(
                [View::Tests, View::Results, View::Main, View::Attach]
                    .into_iter()
                    .enumerate()
                    .map(|(index, view)| {
                        Button::new(("java-view", index), view.label())
                            .toggle_state(self.view == view)
                            .tab_index(0_isize)
                            .label_size(LabelSize::Small)
                            .on_click(
                                cx.listener(move |this, _, window, cx| {
                                    this.switch(view, window, cx)
                                }),
                            )
                    }),
            )
            .child(div().flex_1())
            .when(running, |bar| {
                bar.child(
                    Button::new("java-stop", ui::t("Stop"))
                        .start_icon(
                            Icon::new(IconName::Stop)
                                .color(Color::Error)
                                .size(IconSize::Small),
                        )
                        .tab_index(0_isize)
                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                )
            })
            .child(
                IconButton::new("java-install", IconName::CloudDownload)
                    .aria_label(ui::t("Install Java debug and test tools"))
                    .tooltip(Tooltip::text(ui::t("Install Java debug and test tools")))
                    .tab_index(0_isize)
                    .disabled(waiting || running)
                    .on_click(cx.listener(|this, _, window, cx| this.install(window, cx))),
            )
    }

    fn actions(&self, cx: &Context<Self>) -> impl IntoElement {
        let running = self.running(cx);
        let busy = self.pending.is_some() || running;
        let disabled = !self.selected || busy;
        let open = self
            .data
            .rows
            .get(self.cursor)
            .and_then(|node| self.location(node))
            .is_some();
        let label = if self.view == View::Attach {
            ui::t("Attach")
        } else {
            ui::t("Debug")
        };
        h_flex()
            .w_full()
            .flex_wrap()
            .flex_shrink_0()
            .px_2()
            .py_1()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .when(self.view == View::Tests, |bar| {
                bar.children([(false, "Surefire"), (true, "Failsafe")].into_iter().map(
                    |(integration, runner)| {
                        Button::new(runner, runner)
                            .toggle_state(integration == self.integration)
                            .label_size(LabelSize::Small)
                            .tab_index(0_isize)
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.integration = integration;
                                cx.notify();
                            }))
                    },
                ))
            })
            .when(matches!(self.view, View::Tests | View::Main), |bar| {
                bar.child(
                    Button::new("java-run", ui::t("Run"))
                        .start_icon(
                            Icon::new(IconName::PlayFilled)
                                .color(Color::Success)
                                .size(IconSize::Small),
                        )
                        .tab_index(0_isize)
                        .disabled(disabled)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.execute(Command::Run, window, cx)
                        })),
                )
            })
            .when(self.view == View::Attach, |bar| {
                bar.child(Label::new("127.0.0.1").size(LabelSize::Small))
                    .child(div().w(rems(13.)).children(self.port.clone()))
            })
            .when(self.view != View::Results, |bar| {
                bar.child(
                    Button::new("java-debug", label)
                        .start_icon(Icon::new(IconName::Debug).size(IconSize::Small))
                        .tab_index(0_isize)
                        .disabled(disabled)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.execute(Command::Debug, window, cx)
                        })),
                )
                .child(
                    Button::new("java-save", ui::t("Save Configuration…"))
                        .tab_index(0_isize)
                        .disabled(disabled)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.execute(Command::Save, window, cx)
                        })),
                )
            })
            .when(self.view == View::Results, |bar| {
                self.result_actions(bar, busy, cx)
            })
            .when(open && self.view != View::Results, |bar| {
                bar.child(
                    Button::new("java-source", ui::t("Open source"))
                        .tab_index(0_isize)
                        .on_click(cx.listener(|this, _, window, cx| this.open_source(window, cx))),
                )
            })
    }

    fn status(&self, cx: &App) -> Option<(String, Color)> {
        if self.loading.is_some() {
            return Some((ui::t("Loading…").to_owned(), Color::Muted));
        }
        if let Some(message) = &self.message {
            return Some(message.clone());
        }
        let project = self.project.read(cx);
        if !project.is_local()
            || project.is_shared()
            || project.visible_worktrees(cx).next().is_none()
        {
            return Some((
                ui::t("Open a trusted, unshared local worktree").to_owned(),
                Color::Warning,
            ));
        }
        if self.tree.is_none() {
            return Some((ui::t("Choose a worktree").to_owned(), Color::Muted));
        }
        let catalog = self.catalog.as_ref()?;
        if matches!(self.pending, Some((Command::Run, _))) {
            return Some((ui::t("Running tests…").to_owned(), Color::Accent));
        }
        match project.java_tests() {
            TestState::Running { tree, label } if *tree == catalog.tree => {
                return Some((
                    format!("{}  {label}", ui::t("Running tests…")),
                    Color::Accent,
                ));
            }
            TestState::Failed { tree, message }
                if *tree == catalog.tree && self.view == View::Results =>
            {
                return Some((ui::t(message).to_owned(), Color::Error));
            }
            _ => {}
        }
        if self.view == View::Results
            && let Some(result) = &self.data.result
        {
            let current = result.is_current(project, cx);
            if current
                && matches!(
                    result.report.completed_outcome(),
                    Some(TestOutcome::Passed | TestOutcome::Failed | TestOutcome::AllSkipped)
                )
            {
                return None;
            }
            let (status, color) = test_status(result.report.outcome(), current);
            let error = result
                .report
                .error
                .as_deref()
                .map(ui::t)
                .filter(|error| *error != status);
            let text = match error {
                Some(error) if current => format!("{status} · {error}"),
                _ => status.to_owned(),
            };
            return Some((text, color));
        }
        if !catalog.warnings.is_empty() {
            let warnings = catalog
                .warnings
                .iter()
                .map(|warning| ui::t(warning))
                .collect::<Vec<_>>();
            return Some((warnings.join(" · "), Color::Warning));
        }
        if self.data.rows.is_empty() {
            let label = match self.view {
                View::Tests => ui::t("No Java tests found"),
                View::Results => ui::t("No test results yet"),
                View::Main => ui::t("No main classes found"),
                View::Attach => ui::t("No Results"),
            };
            return Some((label.to_owned(), Color::Muted));
        }
        None
    }
}

impl Render for JavaWorkspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let current = self.current(cx);
        let status = self.status(cx);
        v_flex()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .bg(cx.theme().colors().editor_background)
            .track_focus(&self.focus)
            .key_context(if self.view == View::Results {
                "JavaDebugTests JavaTestResults"
            } else {
                "JavaDebugTests"
            })
            .when(self.view == View::Results, |body| {
                body.when(self.can_filter_results(), |body| {
                    body.on_action(cx.listener(|this, _: &ToggleFailedJavaTests, window, cx| {
                        this.toggle_failed(window, cx)
                    }))
                })
                .on_action(cx.listener(|this, _: &RerunJavaTests, window, cx| {
                    this.rerun(TestRerun::Selection, window, cx)
                }))
                .on_action(cx.listener(
                    |this, _: &RerunFailedJavaTests, window, cx| {
                        this.rerun(TestRerun::Failed, window, cx)
                    },
                ))
            })
            .on_key_down(cx.listener(Self::key_down))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                if this.view == View::Attach
                    && this.selected
                    && this
                        .port
                        .as_ref()
                        .is_some_and(|port| port.focus_handle(cx).contains_focused(window, cx))
                {
                    this.execute(Command::Debug, window, cx);
                    cx.stop_propagation();
                } else {
                    cx.propagate();
                }
            }))
            .child(self.header(cx))
            .when(current, |body| body.child(self.actions(cx)))
            .when(status.is_none() && self.view == View::Results, |body| {
                body.when_some(self.data.result.as_deref(), |body, result| {
                    body.child(self.test_summary(result))
                })
            })
            .when_some(status, |body, (message, color)| {
                body.child(
                    h_flex()
                        .id("java-status")
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .tooltip(Tooltip::text(message.clone()))
                        .child(
                            Label::new(message)
                                .size(LabelSize::Small)
                                .color(color)
                                .truncate(),
                        ),
                )
            })
            .when(
                !current
                    && self.loading.is_none()
                    && self.tree.is_some()
                    && self.pending.is_none()
                    && self.project.read(cx).is_local()
                    && !self.project.read(cx).is_shared(),
                |body| {
                    body.child(
                        h_flex()
                            .px_2()
                            .gap_1()
                            .child(
                                Button::new("java-retry", ui::t("Retry"))
                                    .tab_index(0_isize)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.refresh(None, None, window, cx)
                                    })),
                            )
                            .child(
                                Button::new(
                                    "java-install-tools",
                                    ui::t("Install Java debug and test tools"),
                                )
                                .tab_index(0_isize)
                                .style(ButtonStyle::Filled)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.install(window, cx)),
                                ),
                            ),
                    )
                },
            )
            .when(current && !self.data.rows.is_empty(), |body| {
                let list = uniform_list(
                    "java-tree",
                    self.data.rows.len(),
                    cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                        range
                            .filter_map(|index| this.row(index, window, cx))
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.scroll)
                .w_full()
                .min_h_0()
                .flex_1();
                body.child(self.with_test_details(list, cx))
            })
    }
}

impl Focusable for JavaWorkspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<()> for JavaWorkspace {}

impl Item for JavaWorkspace {
    type Event = ();

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        ui::t("Java Debug & Tests").into()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Debug))
    }

    fn show_toolbar(&self) -> bool {
        false
    }
}

#[cfg(feature = "test-support")]
pub fn selected_test(workspace: &Workspace, cx: &App) -> anyhow::Result<Option<TestSpec>> {
    let Some(item) = workspace.active_item_as::<JavaWorkspace>(cx) else {
        return Ok(None);
    };
    let item = item.read(cx);
    if let Some((message, Color::Error)) = &item.message {
        anyhow::bail!("{message}");
    }
    if item.loading.is_some() || !item.data.requests.is_empty() || !item.selected {
        return Ok(None);
    }
    Ok(item.catalog.as_ref().and_then(|catalog| {
        let node = item.data.rows.get(item.cursor)?;
        node.test_spec(&catalog.classes, &item.data.methods, item.integration)
            .map(|(_, spec)| spec)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn java_review_survives_selecting_the_same_test(cx: &mut gpui::TestAppContext) {
        crate::tests::init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        let root = Path::new(util::path!("/shop"));
        fs.insert_tree(root, json!({"OrderTest.java":"class OrderTest {}"}))
            .await;
        let project = Project::test(fs, [root], cx).await;
        let path = root.join("OrderTest.java");
        let buffer = project
            .update(cx, |project, cx| project.open_local_buffer(&path, cx))
            .await
            .expect("test file");
        let workspace = crate::tests::init_test_workspace(&project, cx).await;
        workspace
            .update(cx, |multi, _, cx| {
                let owner = multi.workspace().downgrade();
                let tree = project
                    .read(cx)
                    .find_project_path(&path, cx)
                    .expect("test path")
                    .worktree_id;
                let view = cx.new(|cx| JavaWorkspace::new(owner, project.clone(), cx));
                view.update(cx, |view, cx| {
                    view.data.rows = vec![Node::Class(0), Node::Method(0, 0)];
                    view.select(1);
                    view.reviewed = Some(Source {
                        tree,
                        path,
                        line: 1,
                        snapshot: buffer.read(cx).text_snapshot(),
                        buffer,
                        review: None,
                    });
                    view.select(1);
                    assert!(
                        view.reviewed.is_some(),
                        "a second click must keep the review"
                    );
                    view.select((view.cursor + 1).min(view.data.rows.len() - 1));
                    assert!(
                        view.reviewed.is_some(),
                        "Down on the final row must keep the review"
                    );
                    view.data.selections.insert(View::Tests, Node::Method(0, 0));
                    view.view = View::Results;
                    view.reset_cursor();
                    view.select(0);
                    view.view = View::Tests;
                    view.reset_cursor();
                    view.select(1);
                    assert!(
                        view.reviewed.is_some(),
                        "restoring the test must keep the review"
                    );
                    view.select(0);
                    assert!(
                        view.reviewed.is_none(),
                        "another target cannot inherit a review"
                    );
                });
            })
            .expect("workspace update");
    }

    #[test]
    fn java_review_matches_module_path_class_and_method_without_widening() {
        let class = TestClass {
            module: "shop".into(),
            class: "shop.OrderTest".into(),
            path: "shop/OrderTest.java".into(),
            line: 1,
            engine: "JUnit 5".into(),
        };
        let classes = std::slice::from_ref(&class);
        assert_eq!(
            review_class(classes, &class.path, "shop", &class.class),
            Some(0)
        );
        assert!(review_class(classes, Path::new("other.java"), "shop", &class.class).is_none());
        assert!(review_class(classes, &class.path, "inventory", &class.class).is_none());
        assert!(review_class(classes, &class.path, "shop", "other.OrderTest").is_none());
        let duplicate = TestClass {
            module: "inventory".into(),
            ..class.clone()
        };
        assert!(
            review_class(
                &[class.clone(), duplicate],
                &class.path,
                "shop",
                &class.class
            )
            .is_none()
        );
        let methods = [
            TestMethod {
                name: "total".into(),
                line: 4,
            },
            TestMethod {
                name: "price".into(),
                line: 4,
            },
        ];
        assert_eq!(
            review_method(0, &methods, "price", |line| line == 4),
            Some(Node::Method(0, 1))
        );
        assert!(review_method(0, &methods, "price", |line| line == 5).is_none());
        assert!(review_method(0, &methods, "missing", |_| true).is_none());
        let duplicate = [methods[0].clone(), methods[0].clone()];
        assert!(review_method(0, &duplicate, "total", |_| true).is_none());
    }

    #[test]
    fn java_test_run_requires_current_results_for_success() {
        for outcome in [
            TestOutcome::Failed,
            TestOutcome::NoTarget,
            TestOutcome::MissingReport,
            TestOutcome::Truncated,
            TestOutcome::AllSkipped,
            TestOutcome::Cancelled,
        ] {
            assert!(!matches!(test_status(outcome, true).1, Color::Success));
        }
        assert!(matches!(
            test_status(TestOutcome::Passed, true).1,
            Color::Success
        ));
        assert!(matches!(
            test_status(TestOutcome::Passed, false).1,
            Color::Warning
        ));
    }

    #[gpui::test]
    async fn java_workspace_requires_an_unambiguous_worktree(cx: &mut gpui::TestAppContext) {
        crate::tests::init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        let first = Path::new(util::path!("/first"));
        let second = Path::new(util::path!("/second"));
        for root in [first, second] {
            fs.insert_tree(
                root,
                json!({"Example.java": "class Example {}", "other.txt": "text"}),
            )
            .await;
        }
        let project = Project::test(fs, [first, second], cx).await;
        let workspace = crate::tests::init_test_workspace(&project, cx).await;
        cx.dispatch_action(workspace.into(), ShowJavaTests);
        cx.dispatch_action(workspace.into(), ShowJavaTests);
        workspace
            .update(cx, |multi, _, cx| {
                let workspace = multi.workspace().read(cx);
                assert_eq!(workspace.items_of_type::<JavaWorkspace>(cx).count(), 1);
                let item = workspace
                    .active_item_as::<JavaWorkspace>(cx)
                    .expect("Java workspace");
                let tree = project
                    .read(cx)
                    .find_project_path(first.join("Example.java"), cx)
                    .expect("first root")
                    .worktree_id;
                item.update(cx, |item, cx| {
                    assert!(item.tree.is_none());
                    item.tree = Some(tree);
                    assert!(item.source_path(&first.join("Example.java"), cx).is_some());
                    assert!(item.source_path(&first.join("other.txt"), cx).is_none());
                    assert!(item.source_path(&second.join("Example.java"), cx).is_none());
                    assert!(
                        item.source_path(&first.join("../second/Example.java"), cx)
                            .is_none()
                    );
                });
            })
            .expect("workspace update");
    }

    #[test]
    fn jdwp_requires_a_single_explicit_local_port() {
        assert_eq!(jdwp_port(" 5005 "), Some(5005));
        assert_eq!(jdwp_port("65535"), Some(65535));
        for port in ["", "0", "-1", "+80", "65536", "127.0.0.1:5005", "5005/udp"] {
            assert_eq!(jdwp_port(port), None);
        }
    }

    #[gpui::test]
    async fn cancelling_java_tools_install_does_not_start_the_download(
        cx: &mut gpui::TestAppContext,
    ) {
        use project::trusted_worktrees::{self, PathTrust};

        crate::tests::init_test(cx);
        cx.update(|cx| trusted_worktrees::init(Default::default(), cx));
        let fs = project::FakeFs::new(cx.executor());
        let root = Path::new(util::path!("/project"));
        fs.insert_tree(root, json!({"Main.java": "class Main {}"}))
            .await;
        let project = Project::test_with_worktree_trust(fs, [root], cx).await;
        let (store, tree) = project.read_with(cx, |project, cx| {
            let tree = project.visible_worktrees(cx).next().expect("local project");
            (project.worktree_store(), tree.read(cx).id())
        });
        let trust = cx.update(|cx| TrustedWorktrees::try_get_global(cx).expect("trust store"));
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
                cx,
            );
        });
        let workspace = crate::tests::init_test_workspace(&project, cx).await;
        cx.dispatch_action(workspace.into(), InstallJavaDebugTools);
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer(ui::t("Cancel"));
        cx.run_until_parked();
        workspace
            .read_with(cx, |multi, cx| {
                let item = multi
                    .active_item_as::<JavaWorkspace>(cx)
                    .expect("Java workspace");
                assert!(item.read(cx).pending.is_none());
                assert!(item.read(cx).message.is_none());
            })
            .expect("read workspace");
    }

    #[test]
    fn java_test_scope_keeps_the_selected_module_and_runner() {
        let classes = [TestClass {
            class: "p.CheckIT".into(),
            module: "service".into(),
            path: PathBuf::from("CheckIT.java"),
            line: 5,
            engine: "JUnit 5".into(),
        }];
        let methods = BTreeMap::from([(
            0,
            vec![TestMethod {
                name: "works".into(),
                line: 9,
            }],
        )]);
        for (node, scope, names) in [
            (Node::Module("service".into()), TestScope::Module, vec![]),
            (
                Node::Package("service".into(), "p".into()),
                TestScope::Package,
                vec!["p".to_owned()],
            ),
            (
                Node::Class(0),
                TestScope::Class,
                vec!["p.CheckIT".to_owned()],
            ),
            (
                Node::Method(0, 0),
                TestScope::Method,
                vec!["p.CheckIT#works".to_owned()],
            ),
        ] {
            assert_eq!(
                node.test_spec(&classes, &methods, true),
                Some((
                    "service".to_owned(),
                    TestSpec {
                        scope,
                        names,
                        integration: true
                    }
                ))
            );
        }
        assert_eq!(
            Node::Method(0, 1).test_spec(&classes, &methods, false),
            None
        );
    }

    #[test]
    fn java_editor_command_requires_an_exact_declaration() {
        let methods = [
            TestMethod {
                name: "first".into(),
                line: 8,
            },
            TestMethod {
                name: "second".into(),
                line: 10,
            },
            TestMethod {
                name: "third".into(),
                line: 10,
            },
        ];
        assert_eq!(declaration_at_line(2, 5, &methods, 5), Some(Node::Class(2)));
        assert_eq!(
            declaration_at_line(2, 5, &methods, 8),
            Some(Node::Method(2, 0))
        );
        assert_eq!(declaration_at_line(2, 5, &methods, 9), None);
        assert_eq!(declaration_at_line(2, 5, &methods, 10), None);
        assert_eq!(declaration_at_line(2, 8, &methods, 8), None);
    }

    #[test]
    fn java_test_result_groups_preserve_original_case_locations() {
        let case = |class: &str, status| TestCase {
            class: class.into(),
            name: "test".into(),
            status,
            duration_ms: 14,
            message: None,
            line: None,
        };
        let summary = Results::from_cases(&[
            case("p.A", TestStatus::Failed),
            case("p.B", TestStatus::Passed),
            case("p.A", TestStatus::Skipped),
            case("p.B", TestStatus::Error),
        ]);
        assert_eq!(summary.failures.len(), 2);
        assert_eq!(summary.failures, BTreeSet::from([0, 3]));
        assert_eq!(summary.first_error, Some(3));
        assert_eq!(summary.skipped, 1);
        assert_eq!(
            summary
                .groups
                .get("p.A")
                .map(|group| group.cases.as_slice()),
            Some([0, 2].as_slice())
        );
        assert_eq!(
            summary.groups.get("p.B").map(|group| group.duration),
            Some(28)
        );
    }
}
