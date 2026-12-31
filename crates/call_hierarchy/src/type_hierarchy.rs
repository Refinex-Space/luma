mod declaration;
mod method_hierarchy;
#[cfg(test)]
mod method_hierarchy_tests;
use method_hierarchy::{Budget, Page};

use std::{any::TypeId, marker::PhantomData, path::Path, sync::Arc};

use anyhow::{Context as _, Result, ensure};
use editor::{
    Editor, SelectionEffects,
    actions::{GoToSuper, ShowMethodHierarchy, ShowSubtypes, ShowSupertypes},
    scroll::Autoscroll,
    semantic_results,
};
use gpui::{
    Action, App, AsyncWindowContext, Context, DismissEvent, DispatchPhase, Entity, EventEmitter,
    FocusHandle, Focusable, Render, Subscription, Task, WeakEntity, Window,
};
use language::{
    Bias, Buffer, BufferEvent, BufferSnapshot, ToPointUtf16, point_from_lsp, point_to_lsp,
};
use lsp::{LanguageServer, Uri, request::Request};
use picker::{Picker, PickerDelegate};
use project::{
    LspStoreEvent, Project,
    java_project::{JavaHierarchyQuery, parse_java_uri},
    project_settings::ProjectSettings,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use serde_json::{Value, json};
use settings::Settings;
use ui::{KeyBinding, ListItem, ListItemSpacing, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{DismissDecision, ModalView, Toast, Workspace, notifications::NotificationId};

use super::{BASE_MODAL_WIDTH, CallHierarchySettings, ToggleDirection};

pub(super) fn register(editor: &mut Editor, _: Option<&mut Window>, _: &mut Context<Editor>) {
    if !editor.mode().is_full() {
        return;
    }
    editor
        .register_action_renderer(|editor, window, cx| {
            if !editor.lsp_data_enabled()
                || !editor
                    .language_at(editor.selections.newest_anchor().start, cx)
                    .is_some_and(|language| language.name() == "Java")
            {
                return;
            }
            for (action, direction, mode) in [
                (
                    TypeId::of::<ShowSupertypes>(),
                    Direction::Supertypes,
                    Mode::Types,
                ),
                (
                    TypeId::of::<ShowSubtypes>(),
                    Direction::Subtypes,
                    Mode::Types,
                ),
                (
                    TypeId::of::<GoToSuper>(),
                    Direction::Supertypes,
                    Mode::Super,
                ),
                (
                    TypeId::of::<ShowMethodHierarchy>(),
                    Direction::Both,
                    Mode::Methods,
                ),
            ] {
                let editor = cx.weak_entity();
                window.on_action(action, move |_, phase, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && let Some(editor) = editor.upgrade()
                    {
                        show_hierarchy(editor, direction, mode, window, cx);
                    }
                });
            }
        })
        .detach();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Types,
    Super,
    Methods,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Both,
    Supertypes,
    Subtypes,
}

impl Direction {
    fn opposite(self) -> Self {
        match self {
            Self::Supertypes | Self::Both => Self::Subtypes,
            Self::Subtypes => Self::Supertypes,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Both => ui::t("Method Hierarchy"),
            Self::Supertypes => ui::t("Show Supertypes"),
            Self::Subtypes => ui::t("Show Subtypes"),
        }
    }
}

// lsp-types currently expects a scalar tag, while JDT LS sends an array. Round-trip the
// complete item, including the original URI, tags and opaque data, to the issuing server.
struct HierarchyRequest<R>(PhantomData<R>);

impl<R: Request> Request for HierarchyRequest<R> {
    type Params = Value;
    type Result = Option<Vec<Value>>;
    const METHOD: &'static str = R::METHOD;
}

type Prepare = HierarchyRequest<lsp::request::TypeHierarchyPrepare>;
type Supertypes = HierarchyRequest<lsp::request::TypeHierarchySupertypes>;
type Subtypes = HierarchyRequest<lsp::request::TypeHierarchySubtypes>;

#[derive(Clone)]
struct TypeItem {
    raw: Value,
    name: SharedString,
    detail: Option<SharedString>,
    signature: Option<SharedString>,
    uri: Uri,
    selection: lsp::Range,
}

impl TypeItem {
    fn parse(raw: Value) -> Result<Self> {
        let name = raw["name"]
            .as_str()
            .filter(|name| {
                !name.is_empty() && name.len() <= 512 && !name.chars().any(char::is_control)
            })
            .context("Missing type name")?;
        let uri = raw["uri"]
            .as_str()
            .and_then(parse_java_uri)
            .context("Invalid Java type URI")?;
        let range: lsp::Range = serde_json::from_value(raw["range"].clone())?;
        let selection: lsp::Range = serde_json::from_value(raw["selectionRange"].clone())?;
        ensure!(
            range.start <= selection.start
                && selection.start <= selection.end
                && selection.end <= range.end,
            "Invalid type selection range"
        );
        Ok(Self {
            name: SharedString::new(name),
            signature: None,
            detail: raw["detail"]
                .as_str()
                .filter(|value| value.len() <= 512 && !value.chars().any(char::is_control))
                .map(SharedString::new),
            uri,
            selection,
            raw,
        })
    }

    fn title(&self) -> String {
        if let Some(method) = self.method()
            && method != self.name.as_ref()
        {
            format!("{}.{}", self.name, method)
        } else {
            self.name.to_string()
        }
    }

    fn display_title(&self) -> String {
        if let Some(signature) = &self.signature {
            format!("{}.{signature}", self.name)
        } else {
            self.title()
        }
    }

    fn location(&self, buffer: Entity<Buffer>, cx: &App) -> Option<project::Location> {
        let document = buffer.read(cx);
        self.position(document)?;
        let start = point_from_lsp(self.selection.start).0;
        let end = point_from_lsp(self.selection.end).0;
        if start >= end {
            return None;
        }
        let start = document.anchor_after(start);
        let end = document.anchor_before(end);
        let text = document.text_for_range(start..end).collect::<String>();
        if let Some(method) = self.method() {
            if text != method && !(self.name.contains('$') && text.contains("->")) {
                return None;
            }
        } else if self.name.rsplit(['.', '$']).next() != Some(text.as_str()) {
            return None;
        }
        Some(project::Location {
            buffer,
            range: start..end,
        })
    }

    fn position(&self, buffer: &Buffer) -> Option<language::Point> {
        let start = point_from_lsp(self.selection.start);
        let end = point_from_lsp(self.selection.end);
        if buffer.clip_point_utf16(start, Bias::Left) != start.0
            || buffer.clip_point_utf16(end, Bias::Right) != end.0
        {
            return None;
        }
        Some(buffer.point_utf16_to_point(start.0))
    }
}

#[derive(Clone)]
struct Source {
    budget: Budget,
    project: Entity<Project>,
    buffer: Entity<Buffer>,
    snapshot: BufferSnapshot,
    query: JavaHierarchyQuery,
    position: lsp::Position,
}

impl Source {
    fn new(editor: &Editor, project: Entity<Project>, cx: &mut App) -> Option<Self> {
        let (buffer, anchor) = editor
            .buffer()
            .read(cx)
            .text_anchor_for_position(editor.selections.newest_anchor().start, cx)?;
        let query = project.update(cx, |project, cx| {
            project
                .java_hierarchy_query(buffer.clone(), anchor, cx)
                .ok()
        })?;
        parse_java_uri(query.symbol().uri().as_str())?;
        let snapshot = buffer.read(cx).snapshot();
        Some(Self {
            budget: Budget::default(),
            project,
            buffer,
            query,
            position: point_to_lsp(anchor.to_point_utf16(&snapshot)),
            snapshot,
        })
    }

    fn current_server(&self, cx: &mut App) -> Option<Arc<LanguageServer>> {
        if self.buffer.read(cx).as_text_snapshot().version() != self.snapshot.version() {
            return None;
        }
        self.project.update(cx, |project, cx| {
            self.query.current_server(project, cx).ok()
        })
    }

    fn trusted_root(&self, path: &Path, cx: &mut App) -> Option<Arc<Path>> {
        self.current_server(cx)?;
        let (tree, relative) = self.project.read(cx).find_worktree(path, cx)?;
        let tree = tree.read(cx);
        if tree.id() != self.query.symbol().worktree_id()
            || tree
                .entry_for_path(&relative)
                .is_some_and(|entry| entry.is_external)
        {
            return None;
        }
        Some(tree.abs_path())
    }

    async fn validate_target(&self, uri: &Uri, cx: &mut AsyncWindowContext) -> Result<()> {
        ensure!(
            cx.update(|_, cx| self
                .query
                .target(self.project.read(cx), uri, lsp::Range::default(), cx)
                .is_some())?,
            "Java hierarchy target is unavailable"
        );
        if uri.scheme() == "file" {
            let path = uri.to_file_path().ok().context("Invalid file URI")?;
            let (root, fs) = cx.update(|_, cx| {
                (
                    self.trusted_root(&path, cx),
                    self.project.read(cx).fs().clone(),
                )
            })?;
            let root = root.context("Untrusted Java source")?;
            // The tree index may not have observed a newly created symlink yet.
            let canonical_root = fs.canonicalize(&root).await?;
            ensure!(
                fs.canonicalize(&path).await?.starts_with(canonical_root),
                "External Java source"
            );
            ensure!(
                cx.update(|_, cx| self.trusted_root(&path, cx))? == Some(root),
                "Java worktree changed"
            );
        }
        Ok(())
    }

    async fn request<R: Request<Params = Value, Result = Option<Vec<Value>>>>(
        &self,
        params: Value,
        cx: &mut AsyncWindowContext,
    ) -> Result<Vec<TypeItem>> {
        let items = self.wire::<R>(params, cx).await?;
        cx.background_spawn(async move { items.into_iter().map(TypeItem::parse).collect() })
            .await
    }

    async fn fetch(
        &self,
        root: Option<TypeItem>,
        direction: Direction,
        cx: &mut AsyncWindowContext,
    ) -> Result<(Option<TypeItem>, Vec<TypeItem>)> {
        let root = if let Some(root) = root {
            root
        } else {
            self.validate_target(self.query.symbol().uri(), cx).await?;
            let mut roots = self
                .request::<Prepare>(
                    json!({"textDocument": {"uri": self.query.symbol().uri()}, "position": self.position}),
                    cx,
                )
                .await?;
            if roots.len() != 1 {
                return Ok((None, roots));
            }
            roots.pop().context("Missing Java type")?
        };
        self.validate_target(&root.uri, cx).await?;
        let root = if root.method().is_some() {
            self.enclosing_class(cx)
                .await?
                .context("No enclosing type")?
        } else {
            root
        };
        let items = self.edge_items(&root, direction, cx).await?;
        Ok((Some(root), items))
    }

    async fn open(&self, item: &TypeItem, cx: &mut AsyncWindowContext) -> Result<Entity<Buffer>> {
        self.validate_target(&item.uri, cx).await?;
        let target = cx
            .update(|_, cx| {
                self.current_server(cx)?;
                self.query
                    .target(self.project.read(cx), &item.uri, item.selection, cx)
            })?
            .context("Java target unavailable")?;
        self.project
            .update(cx, |project, cx| {
                project.open_java_usage(self.query.symbol(), target, cx)
            })
            .await
    }
}

fn notice(workspace: &mut Workspace, text: &'static str, cx: &mut Context<Workspace>) {
    workspace.show_toast(
        Toast::new(NotificationId::unique::<GoToSuper>(), text).autohide(),
        cx,
    );
}

fn go_to_super(
    editor: Entity<Editor>,
    source: Option<Source>,
    workspace: Entity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    workspace.update(cx, |workspace, cx| {
        let Some(source) = source else {
            notice(
                workspace,
                ui::t("Java navigation requires a trusted local project and JDT LS"),
                cx,
            );
            return;
        };
        workspace.dismiss_toast(&NotificationId::unique::<GoToSuper>(), cx);
        let editor = editor.downgrade();
        let progress = cx.spawn(async move |workspace, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(180))
                .await;
            workspace
                .update(cx, |workspace, cx| {
                    semantic_results::show_progress(
                        workspace,
                        ui::t("Finding parent declarations…"),
                        cx,
                    )
                })
                .log_err();
        });
        let task = cx.spawn_in(window, {
            let editor = editor.clone();
            async move |workspace, cx| {
                let result = source
                    .page(None, Direction::Supertypes, Mode::Super, cx)
                    .await;
                let target = match &result {
                    Ok(page) if !page.partial && page.items.len() == 1 => {
                        if let Some(item) = page.items.first() {
                            Some(source.open(item, cx).await)
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                drop(progress);
                workspace
                    .update_in(cx, |owner, window, cx| {
                        semantic_results::dismiss_progress(owner, cx);
                        let Some(editor) = editor.upgrade() else {
                            return;
                        };
                        if owner.active_item_as::<Editor>(cx).as_ref() != Some(&editor)
                            || owner.has_active_modal(window, cx)
                            || !editor.focus_handle(cx).contains_focused(window, cx)
                        {
                            return;
                        }
                        if source.current_server(cx).is_none() {
                            notice(owner, ui::t("Java hierarchy is out of date"), cx);
                            return;
                        }
                        let page = match result {
                            Ok(page) => page,
                            Err(error) => {
                                let message = match State::request_error(&error) {
                                    State::Unsupported => {
                                        ui::t("This JDT LS server does not support type hierarchy")
                                    }
                                    State::Cancelled => ui::t("Operation cancelled"),
                                    State::Stale => ui::t("Java hierarchy is out of date"),
                                    _ => ui::t("Could not find parent declarations"),
                                };
                                notice(owner, message, cx);
                                return;
                            }
                        };
                        if page.items.is_empty() {
                            notice(
                                owner,
                                if page.partial {
                                    ui::t("No matches in the available results")
                                } else {
                                    ui::t("No parent declaration found")
                                },
                                cx,
                            );
                        } else if let Some(target) = target {
                            let location = target
                                .ok()
                                .and_then(|buffer| page.items.first()?.location(buffer, cx));
                            if let Some(location) = location
                                && semantic_results::open(owner, location, false, window, cx)
                                    == editor::Navigated::Yes
                            {
                                return;
                            }
                            notice(owner, ui::t("Could not open the Java declaration"), cx);
                        } else {
                            let workspace = cx.weak_entity();
                            owner.toggle_modal(window, cx, |window, cx| {
                                TypeHierarchyView::new(
                                    Some(source),
                                    workspace,
                                    Direction::Supertypes,
                                    Mode::Super,
                                    Some(page),
                                    window,
                                    cx,
                                )
                            });
                        }
                    })
                    .log_err();
            }
        });
        semantic_results::track(workspace, task, Some(editor), window, cx);
    });
}

fn show_hierarchy(
    editor: Entity<Editor>,
    direction: Direction,
    mode: Mode,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace) = editor.read(cx).workspace() else {
        return;
    };
    let project = workspace.read(cx).project().clone();
    let source = editor.update(cx, |editor, cx| Source::new(editor, project, cx));
    let handle = workspace.downgrade();
    if mode == Mode::Super {
        go_to_super(editor, source, workspace, window, cx);
        return;
    }
    workspace.update(cx, |workspace, cx| {
        workspace.toggle_modal(window, cx, |window, cx| {
            TypeHierarchyView::new(source, handle, direction, mode, None, window, cx)
        });
    });
}

struct TypeHierarchyView {
    picker: Entity<Picker<TypeHierarchyDelegate>>,
    _subscriptions: Vec<Subscription>,
}

impl TypeHierarchyView {
    fn new(
        source: Option<Source>,
        workspace: WeakEntity<Workspace>,
        direction: Direction,
        mode: Mode,
        preset: Option<Page>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = Vec::new();
        if let Some(source) = &source {
            let id = source.query.symbol().server_id();
            subscriptions.push(cx.subscribe(&source.buffer, |view, _, event, cx| {
                if matches!(
                    event,
                    BufferEvent::Edited { .. }
                        | BufferEvent::LanguageChanged(_)
                        | BufferEvent::FileHandleChanged
                ) {
                    view.invalidate(cx);
                }
            }));
            subscriptions.push(cx.observe_global::<settings::SettingsStore>(|view, cx| {
                view.revalidate(cx);
            }));
            subscriptions.push(cx.observe(&source.project, |view, _, cx| {
                view.revalidate(cx);
            }));
            let store = source.project.read(cx).lsp_store();
            subscriptions.push(cx.subscribe(&store, move |view, _, event, cx| {
                if let LspStoreEvent::LanguageServerRemoved(removed) = event
                    && *removed == id
                {
                    view.invalidate(cx);
                }
            }));
            if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
                let store = source.project.read(cx).worktree_store().downgrade();
                subscriptions.push(cx.subscribe(&trust, move |view, _, event, cx| {
                    if let TrustedWorktreesEvent::Restricted(changed, _) = event
                        && *changed == store
                    {
                        view.invalidate(cx);
                    }
                }));
            }
        }

        let ready = preset.is_some();
        let page = preset.unwrap_or_default();
        let delegate = TypeHierarchyDelegate {
            mode,
            partial: page.partial,
            above: page.above,
            generation: 0,
            view: cx.weak_entity(),
            workspace,
            direction,
            source,
            state: if ready { State::Ready } else { State::Loading },
            task: None,
            root: page.root,
            parents: Vec::new(),
            items: page.items,
            matches: Vec::new(),
            selected: 0,
        };
        let width = CallHierarchySettings::get_global(cx)
            .modal_max_width
            .to_pixels(
                BASE_MODAL_WIDTH.to_pixels(window.rem_size()),
                window.viewport_size().width,
            );
        let width = width.min(window.viewport_size().width * 0.9);
        let picker = cx.new(|cx| {
            Picker::uniform_list(delegate, window, cx)
                .initial_width(Rems::from_pixels(width, window))
                .max_height(Rems::from_pixels(
                    window.viewport_size().height * 0.75,
                    window,
                ))
                .show_scrollbar(true)
                .reopenable(false, cx)
        });
        if !ready {
            picker.update(cx, |picker, cx| picker.delegate.load(None, window, cx));
        }
        Self {
            picker,
            _subscriptions: subscriptions,
        }
    }

    fn revalidate(&self, cx: &mut App) {
        let delegate = &self.picker.read(cx).delegate;
        let Some(source) = delegate.source.clone() else {
            return;
        };
        let hidden = delegate
            .root
            .iter()
            .chain(
                delegate
                    .parents
                    .iter()
                    .filter_map(|(root, _)| root.as_ref()),
            )
            .chain(&delegate.items)
            .any(|item| !source.visible(item, cx));
        if hidden || source.current_server(cx).is_none() {
            self.invalidate(cx);
        }
    }

    fn invalidate(&self, cx: &mut App) {
        self.picker
            .update(cx, |picker, cx| picker.delegate.invalidate(cx));
    }

    fn change_direction(&self, direction: Direction, window: &mut Window, cx: &mut App) {
        self.picker.update(cx, |picker, cx| {
            if picker.delegate.mode == Mode::Super
                || (direction == Direction::Both && picker.delegate.mode != Mode::Methods)
            {
                return;
            }
            picker.delegate.direction = direction;
            picker.delegate.load(None, window, cx);
            picker.set_query("", window, cx);
            picker.refresh_placeholder(window, cx);
        });
    }
}

impl Focusable for TypeHierarchyView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for TypeHierarchyView {}

impl ModalView for TypeHierarchyView {
    fn on_before_dismiss(&mut self, _: &mut Window, cx: &mut Context<Self>) -> DismissDecision {
        self.picker
            .update(cx, |picker, _| picker.delegate.task = None);
        DismissDecision::Dismiss(true)
    }
}

impl Render for TypeHierarchyView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("JavaHierarchyPicker")
            .on_action(cx.listener(|view, _: &ShowMethodHierarchy, window, cx| {
                view.change_direction(Direction::Both, window, cx)
            }))
            .on_action(cx.listener(|view, _: &ShowSupertypes, window, cx| {
                view.change_direction(Direction::Supertypes, window, cx);
            }))
            .on_action(cx.listener(|view, _: &ShowSubtypes, window, cx| {
                view.change_direction(Direction::Subtypes, window, cx);
            }))
            .on_action(cx.listener(|view, _: &ToggleDirection, window, cx| {
                let opposite = view.picker.read(cx).delegate.direction.opposite();
                view.change_direction(opposite, window, cx);
            }))
            .child(self.picker.clone())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Unavailable,
    Unsupported,
    Cancelled,
    Loading,
    Ready,
    Failed,
    Stale,
    Opening,
    OpenFailed,
}

impl State {
    fn request_error(error: &anyhow::Error) -> Self {
        match error
            .downcast_ref::<lsp::ResponseError>()
            .map(|error| error.code)
        {
            Some(lsp::ResponseErrorCode::ContentModified) => Self::Stale,
            Some(lsp::ResponseErrorCode::MethodNotFound) => Self::Unsupported,
            Some(
                lsp::ResponseErrorCode::ServerCancelled
                | lsp::ResponseErrorCode::Other(lsp::error_codes::REQUEST_CANCELLED),
            ) => Self::Cancelled,
            _ => Self::Failed,
        }
    }
}

struct TypeHierarchyDelegate {
    mode: Mode,
    partial: bool,
    above: usize,
    generation: usize,
    view: WeakEntity<TypeHierarchyView>,
    workspace: WeakEntity<Workspace>,
    direction: Direction,
    source: Option<Source>,
    state: State,
    task: Option<Task<()>>,
    root: Option<TypeItem>,
    parents: Vec<(Option<TypeItem>, Direction)>,
    items: Vec<TypeItem>,
    matches: Vec<usize>,
    selected: usize,
}

impl TypeHierarchyDelegate {
    fn invalidate(&mut self, cx: &mut Context<Picker<Self>>) {
        self.task = None;
        self.source = None;
        self.partial = false;
        self.generation = self.generation.wrapping_add(1);
        self.root = None;
        self.parents.clear();
        self.items.clear();
        self.matches.clear();
        self.state = State::Stale;
        cx.notify();
    }

    fn load(
        &mut self,
        reselect: Option<TypeItem>,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let Some(source) = self.source.clone() else {
            if self.state != State::Stale {
                self.state = State::Unavailable;
            }
            cx.notify();
            return;
        };
        let root = self.root.clone();
        let direction = self.direction;
        let mode = self.mode;
        self.state = State::Loading;
        self.generation = self.generation.wrapping_add(1);
        self.partial = false;
        self.above = 0;
        self.items.clear();
        self.matches.clear();
        self.selected = 0;
        cx.notify();
        self.task = Some(cx.spawn_in(window, async move |picker, cx| {
            let result = source.page(root, direction, mode, cx).await;
            picker
                .update_in(cx, |picker, window, cx| {
                    if source.current_server(cx).is_none() {
                        picker.delegate.invalidate(cx);
                        return;
                    }
                    match result {
                        Ok(page) => {
                            picker.delegate.partial = page.partial;
                            picker.delegate.above = page.above;
                            picker.delegate.root = page.root;
                            picker.delegate.items = page.items;
                            picker.delegate.state = State::Ready;
                        }
                        Err(error) => {
                            picker.delegate.state = State::request_error(&error);
                            if picker.delegate.state == State::Stale {
                                picker.delegate.invalidate(cx);
                            }
                        }
                    }
                    picker.refresh_placeholder(window, cx);
                    picker.refresh(window, cx);
                    if let Some(child) = reselect
                        && let Some(index) = (0..picker.delegate.match_count()).find(|&index| {
                            picker.delegate.item(index).is_some_and(|item| {
                                item.uri == child.uri && item.selection == child.selection
                            })
                        })
                    {
                        picker.set_selected_index(index, None, true, window, cx);
                    }
                })
                .ok();
        }));
    }

    fn item(&self, index: usize) -> Option<&TypeItem> {
        self.items.get(*self.matches.get(index)?)
    }

    fn relation(&self, index: usize) -> Direction {
        match self.direction {
            Direction::Both if self.matches.get(index).is_some_and(|&id| id < self.above) => {
                Direction::Supertypes
            }
            Direction::Both => Direction::Subtypes,
            direction => direction,
        }
    }

    fn navigate(
        &mut self,
        item: TypeItem,
        secondary: bool,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let Some(source) = self.source.clone() else {
            return;
        };
        self.state = State::Opening;
        cx.notify();
        self.task = Some(cx.spawn_in(window, async move |picker, cx| {
            let result = source.open(&item, cx).await;
            picker
                .update_in(cx, |picker, window, cx| {
                    if source.current_server(cx).is_none() {
                        picker.delegate.invalidate(cx);
                        return;
                    }
                    if picker.delegate.mode != Mode::Types {
                        let Some(location) =
                            result.ok().and_then(|buffer| item.location(buffer, cx))
                        else {
                            picker.delegate.state = State::OpenFailed;
                            cx.notify();
                            return;
                        };
                        let opened = picker.delegate.workspace.update(cx, |workspace, cx| {
                            semantic_results::open(workspace, location, secondary, window, cx)
                        });
                        if matches!(opened, Ok(editor::Navigated::Yes)) {
                            picker.delegate.dismissed(window, cx);
                        } else {
                            picker.delegate.state = State::OpenFailed;
                            cx.notify();
                        }
                        return;
                    }
                    let Some((buffer, position)) = result.ok().and_then(|buffer| {
                        let position = item.position(buffer.read(cx))?;
                        Some((buffer, position))
                    }) else {
                        picker.delegate.state = State::OpenFailed;
                        cx.notify();
                        return;
                    };
                    picker
                        .delegate
                        .workspace
                        .update(cx, |workspace, cx| {
                            let pane = if secondary {
                                workspace.adjacent_pane(window, cx)
                            } else {
                                workspace.active_pane().clone()
                            };
                            let editor = workspace.open_project_item::<Editor>(
                                Some(pane),
                                buffer,
                                true,
                                true,
                                true,
                                true,
                                window,
                                cx,
                            );
                            editor.update(cx, |editor, cx| {
                                editor.change_selections(
                                    SelectionEffects::scroll(Autoscroll::center()),
                                    window,
                                    cx,
                                    |selections| selections.select_ranges([position..position]),
                                );
                            });
                        })
                        .ok();
                    picker.delegate.dismissed(window, cx);
                })
                .ok();
        }));
    }
}

impl PickerDelegate for TypeHierarchyDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "java type hierarchy"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        let prompt = match self.mode {
            Mode::Super => ui::t("Choose a parent declaration…"),
            Mode::Methods => ui::t("Search method hierarchy…"),
            Mode::Types if self.direction == Direction::Supertypes => ui::t("Search supertypes…"),
            Mode::Types => ui::t("Search subtypes…"),
        };
        prompt.into()
    }

    fn match_revision(&self) -> Option<usize> {
        Some(self.generation)
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected = index;
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(
            match self.state {
                State::Unavailable if self.mode != Mode::Types => {
                    ui::t("Java navigation requires a trusted local project and JDT LS")
                }
                State::Stale if self.mode != Mode::Types => ui::t("Java hierarchy is out of date"),
                State::Loading if self.mode != Mode::Types => ui::t("Fetching method hierarchy…"),
                State::Failed if self.mode != Mode::Types => {
                    ui::t("Could not load method hierarchy")
                }
                State::Unavailable => {
                    ui::t("Type hierarchy requires a trusted local Java project and JDT LS")
                }
                State::Stale => ui::t("Type hierarchy is out of date"),
                State::Loading => ui::t("Fetching type hierarchy…"),
                State::Failed => ui::t("Could not load type hierarchy"),
                State::Unsupported => ui::t("This JDT LS server does not support type hierarchy"),
                State::Cancelled => ui::t("Operation cancelled"),
                _ if !self.items.is_empty() => ui::t("No matches"),
                _ if self.mode != Mode::Types && self.root.is_none() => {
                    ui::t("No overridable method at the cursor")
                }
                _ if self.root.is_none() => ui::t("No type under the cursor"),
                _ if self.partial => ui::t("No matches in the available results"),
                _ if self.mode == Mode::Methods => ui::t("No related methods found"),
                _ => match self.direction {
                    Direction::Both => ui::t("No related methods found"),
                    Direction::Supertypes => ui::t("No supertypes found"),
                    Direction::Subtypes => ui::t("No subtypes found"),
                },
            }
            .into(),
        )
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.selected = 0;
        self.generation = self.generation.wrapping_add(1);
        let query = query.trim().to_lowercase();
        self.matches = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                (query.is_empty()
                    || item.display_title().to_lowercase().contains(&query)
                    || item
                        .detail
                        .as_ref()
                        .is_some_and(|detail| detail.to_lowercase().contains(&query))
                    || item.uri.path().to_lowercase().contains(&query))
                .then_some(index)
            })
            .collect();
        Task::ready(())
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if self.partial && self.items.is_empty() {
            self.state = State::OpenFailed;
            cx.notify();
            return;
        }
        if self.state != State::Opening
            && let Some(item) = self.item(self.selected).cloned()
        {
            self.navigate(item, secondary, window, cx);
        }
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.view.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }

    fn select_child(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<String> {
        if self.mode == Mode::Super || self.state == State::Opening {
            return None;
        }
        if self.partial && self.items.is_empty() {
            self.state = State::Failed;
            cx.notify();
            return None;
        }
        let item = self.item(self.selected)?.clone();
        if !self.source.as_ref()?.visible(&item, cx) {
            self.invalidate(cx);
            return None;
        }
        let direction = self.relation(self.selected);
        self.parents.push((self.root.replace(item), self.direction));
        self.direction = direction;
        self.load(None, window, cx);
        Some(String::new())
    }

    fn select_parent(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<String> {
        let (root, direction) = self.parents.pop()?;
        let child = std::mem::replace(&mut self.root, root);
        self.direction = direction;
        self.load(child, window, cx);
        Some(String::new())
    }

    fn separators_after_indices(&self) -> Vec<usize> {
        if self.direction != Direction::Both {
            return Vec::new();
        }
        let count = self.matches.partition_point(|&id| id < self.above);
        if count > 0 && count < self.match_count() {
            vec![count - 1]
        } else {
            Vec::new()
        }
    }

    fn render_header(
        &self,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<gpui::AnyElement> {
        let root = self.root.as_ref();
        let title = match self.mode {
            Mode::Types => self.direction.label(),
            Mode::Super => ui::t("Go to Super Method or Class"),
            Mode::Methods => ui::t("Method Hierarchy"),
        };
        let root_path = self
            .parents
            .iter()
            .filter_map(|(root, _)| root.as_ref().map(|item| item.name.as_ref()))
            .chain(root.map(|item| item.name.as_ref()))
            .collect::<Vec<_>>()
            .join("  ›  ");
        let controls = if self.mode == Mode::Methods {
            let direction_button = |id, label, direction, action: &dyn Action| {
                let action = action.boxed_clone();
                Button::new(id, label)
                    .size(ButtonSize::Compact)
                    .toggle_state(self.direction == direction)
                    .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
            };
            Some(
                h_flex()
                    .gap_0p5()
                    .child(direction_button(
                        "methods-all",
                        ui::t("All"),
                        Direction::Both,
                        &ShowMethodHierarchy,
                    ))
                    .child(direction_button(
                        "methods-up",
                        ui::t("Parent Methods"),
                        Direction::Supertypes,
                        &ShowSupertypes,
                    ))
                    .child(direction_button(
                        "methods-down",
                        ui::t("Implementations"),
                        Direction::Subtypes,
                        &ShowSubtypes,
                    )),
            )
        } else {
            None
        };
        Some(
            v_flex()
                .w_full()
                .min_w_0()
                .px_2()
                .py_1p5()
                .gap_1()
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .flex_wrap()
                        .justify_between()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_1()
                                .child(
                                    Icon::new(IconName::ListTree)
                                        .size(IconSize::Small)
                                        .color(Color::Accent),
                                )
                                .child(Label::new(title).size(LabelSize::Small)),
                        )
                        .children(controls),
                )
                .when(!root_path.is_empty(), |header| {
                    header.child(
                        h_flex()
                            .min_w_0()
                            .gap_1()
                            .child(
                                Label::new(root_path)
                                    .color(Color::Muted)
                                    .size(LabelSize::Small)
                                    .truncate_start(),
                            )
                            .when_some(
                                root.and_then(|item| {
                                    item.signature.as_deref().or_else(|| item.method())
                                }),
                                |row, name| {
                                    row.child(
                                        Label::new(format!("·  {name}"))
                                            .size(LabelSize::Small)
                                            .truncate(),
                                    )
                                },
                            ),
                    )
                })
                .into_any_element(),
        )
    }

    fn searchbar_trailer(
        &self,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<gpui::AnyElement> {
        if matches!(
            self.state,
            State::Loading | State::Unavailable | State::Stale
        ) {
            return None;
        }
        let count = format!("{}/{}", self.match_count(), self.items.len());
        Some(
            Label::new(if self.partial {
                format!("{}  {count}", ui::t("Partial results"))
            } else {
                count
            })
            .size(LabelSize::Small)
            .color(if self.partial {
                Color::Warning
            } else {
                Color::Muted
            })
            .into_any_element(),
        )
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        let item = self.item(index)?;
        let source = self.source.as_ref()?;
        let target = source
            .query
            .target(source.project.read(cx), &item.uri, item.selection, cx);
        let (location, available) = if let Some(target) = target {
            let module = target.module.as_deref().unwrap_or_else(|| {
                if target.uri().scheme() == "jdt" {
                    ui::t("Library")
                } else {
                    ui::t("Project")
                }
            });
            let label = target.label.rsplit('/').next().unwrap_or(&target.label);
            (
                format!(
                    "{module}  ·  {label}:{}",
                    item.selection.start.line.saturating_add(1)
                ),
                true,
            )
        } else {
            (ui::t("Java declaration is unavailable").to_owned(), false)
        };
        let direction = self.relation(index);
        let (role, icon, color) = match (self.mode, direction) {
            (Mode::Methods, Direction::Supertypes) => (
                ui::t("Parent method"),
                IconName::ArrowUpRight,
                Color::Accent,
            ),
            (Mode::Methods, _) => (
                ui::t("Implementation"),
                IconName::ArrowDownRight,
                Color::Success,
            ),
            (_, _) if item.raw["kind"].as_u64() == Some(11) => {
                (ui::t("Interface"), IconName::Code, Color::Success)
            }
            _ => (ui::t("Class"), IconName::Box, Color::Accent),
        };
        let title = if available {
            item.display_title()
        } else {
            ui::t("Java declaration is unavailable").to_owned()
        };
        let description = format!("{title}  ·  {role}\n{location}");
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .aria_role(gpui::Role::Button)
                .aria_label(description.clone())
                .when(selected, |row| row.aria_active_descendant())
                .tooltip(Tooltip::text(description))
                .start_slot(Icon::new(icon).size(IconSize::Small).color(color))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .child(
                            h_flex()
                                .min_w_0()
                                .gap_2()
                                .overflow_x_hidden()
                                .child(Label::new(title).truncate())
                                .when_some(
                                    item.detail.clone().filter(|_| available),
                                    |row, detail| {
                                        row.child(
                                            Label::new(detail)
                                                .size(LabelSize::Small)
                                                .color(Color::Muted)
                                                .truncate(),
                                        )
                                    },
                                ),
                        )
                        .child(
                            Label::new(location)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate_start(),
                        ),
                )
                .end_slot(Label::new(role).size(LabelSize::Small).color(Color::Muted)),
        )
    }

    fn render_footer(
        &self,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<gpui::AnyElement> {
        if matches!(self.state, State::Stale | State::Unavailable)
            || (self.mode == Mode::Super
                && !matches!(self.state, State::Opening | State::OpenFailed))
        {
            return None;
        }
        let button = |id, label, action: &dyn Action| {
            let action = action.boxed_clone();
            Button::new(id, label)
                .key_binding(
                    KeyBinding::for_action(action.as_ref(), cx)
                        .map(|key| key.size(rems_from_px(12_f32))),
                )
                .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
        };
        Some(
            h_flex()
                .w_full()
                .p_1p5()
                .gap_0p5()
                .justify_end()
                .flex_wrap()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .when(self.state == State::Opening, |row| {
                    row.child(Label::new(ui::t("Opening Java declaration…")).color(Color::Muted))
                })
                .when(self.state == State::OpenFailed, |row| {
                    row.child(
                        Label::new(ui::t("Could not open the Java declaration"))
                            .color(Color::Error),
                    )
                })
                .when(!self.parents.is_empty(), |row| {
                    row.child(button("back-type", ui::t("Back"), &menu::SelectParent))
                })
                .when(
                    matches!(self.state, State::Failed | State::Cancelled),
                    |row| {
                        let action: &dyn Action = match self.direction {
                            Direction::Both => &ShowMethodHierarchy,
                            Direction::Supertypes => &ShowSupertypes,
                            Direction::Subtypes => &ShowSubtypes,
                        };
                        row.child(button("retry-type", ui::t("Retry"), action))
                    },
                )
                .when(
                    !self.matches.is_empty() && self.mode != Mode::Super,
                    |row| row.child(button("expand-type", ui::t("Expand"), &menu::SelectChild)),
                )
                .when(self.mode == Mode::Types, |row| {
                    row.child(button(
                        "switch-type",
                        ui::t("Switch Direction"),
                        &ToggleDirection,
                    ))
                })
                .when(
                    self.mode == Mode::Methods
                        && !self.matches.is_empty()
                        && self.state != State::Opening,
                    |row| {
                        row.child(button(
                            "open-method",
                            ui::t("Jump to Source"),
                            &menu::Confirm,
                        ))
                    },
                )
                .into_any_element(),
        )
    }
}

#[cfg(feature = "test-support")]
#[derive(Debug)]
pub struct JavaHierarchyPreview {
    pub root: Option<String>,
    pub rows: Vec<(String, u32, bool)>,
    pub selected: usize,
    pub partial: bool,
}

#[cfg(feature = "test-support")]
impl JavaHierarchyPreview {
    pub fn read(workspace: &Workspace, cx: &App) -> Result<Option<Self>> {
        let Some(view) = workspace.active_modal::<TypeHierarchyView>(cx) else {
            return Ok(None);
        };
        let delegate = &view.read(cx).picker.read(cx).delegate;
        if matches!(delegate.state, State::Loading | State::Opening) {
            return Ok(None);
        }
        ensure!(
            delegate.state == State::Ready,
            "Java hierarchy state {:?}",
            delegate.state
        );
        Ok(Some(Self {
            root: delegate.root.as_ref().map(TypeItem::title),
            rows: (0..delegate.match_count())
                .filter_map(|index| {
                    let item = delegate.item(index)?;
                    Some((
                        item.title(),
                        item.selection.start.line + 1,
                        delegate.relation(index) == Direction::Supertypes,
                    ))
                })
                .collect(),
            selected: delegate.selected,
            partial: delegate.partial,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;
    use gpui::{TestAppContext, VisualTestContext};
    use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher, Point};
    use project::{
        FakeFs,
        trusted_worktrees::{self, PathTrust},
    };
    use util::{path, rel_path::rel_path};
    use workspace::{AppState, MultiWorkspace};

    const PREFIX: &str = "/*😀*/ class ";

    fn java_model(params: &lsp::ExecuteCommandParams) -> Value {
        let root = Path::new(path!("/test"));
        let module = |name: &str| Uri::from_file_path(root.join(name)).expect("module URI");
        match params.command.as_str() {
            "java.project.getAll" => json!([module("app"), module("lib")]),
            "java.project.listSourcePaths" => json!({"status":true,"data":[
                {"projectName":"application","path":root.join("app")},
                {"projectName":"library","path":root.join("lib")}
            ]}),
            "java.project.getSettings" => {
                let application = params.arguments.first() == Some(&json!(module("app")));
                let mut entries = vec![
                    json!({"kind":3,"path":root.join(if application {"app"} else {"lib"})}),
                    json!({"kind":1,"path":root.join("classes.jar")}),
                ];
                if application {
                    entries.push(json!({"kind":2,"path":"/library"}));
                }
                json!({
                    "org.eclipse.jdt.ls.core.natureIds":["org.eclipse.jdt.core.javanature"],
                    "org.eclipse.jdt.ls.core.classpathEntries":entries
                })
            }
            _ => json!([]),
        }
    }

    fn item(name: &str, uri: &str) -> Value {
        let start = PREFIX.encode_utf16().count();
        let end = start + name.encode_utf16().count();
        json!({
            "name": name, "kind": 5, "tags": [1], "detail": "demo",
            "uri": uri,
            "range": {"start":{"line":0,"character":0},"end":{"line":0,"character":end + 3}},
            "selectionRange": {"start":{"line":0,"character":start},"end":{"line":0,"character":end}},
            "data": {"opaque":[42, {"origin":name}]}
        })
    }

    fn main_item() -> Value {
        let uri = Uri::from_file_path(path!("/test/app/Main.java")).expect("source URI");
        item("Main", uri.as_str())
    }

    fn parent_item() -> Value {
        let uri = Uri::from_file_path(path!("/test/lib/Parent.java")).expect("parent URI");
        item("Parent", uri.as_str())
    }

    #[test]
    fn service_failures_are_distinct_from_an_empty_hierarchy() {
        for (code, state) in [
            (lsp::ResponseErrorCode::MethodNotFound, State::Unsupported),
            (lsp::ResponseErrorCode::ServerCancelled, State::Cancelled),
            (lsp::ResponseErrorCode::ContentModified, State::Stale),
            (lsp::ResponseErrorCode::RequestFailed, State::Failed),
        ] {
            let error = lsp::ResponseError::new(code, "JDT LS");
            assert_eq!(State::request_error(&error.into()), state);
        }
    }

    #[test]
    fn preserves_jdt_uri_and_rejects_remote_or_inverted_locations() {
        for suffix in ["java", "class"] {
            let uri = format!(
                "jdt://contents/classes.jar/demo/Base.{suffix}?=workspace/classes.jar%3Cdemo%28Base.class"
            );
            let raw = item("Base", &uri);
            assert_eq!(TypeItem::parse(raw.clone()).expect("JDT type").raw, raw);
        }
        for uri in [
            "https://example.org/Base.java",
            "file://example.org/Base.java",
            "file:////example.org/share/Base.java",
            "file:///%2Fexample.org/share/Base.java",
            "file:///%5Cexample.org/share/Base.java",
            "file:///\\example.org/share/Base.java",
            "jdt://example.org/Base.class",
            "jdt://user@contents/Base.class",
            "file:///project/Base.java?redirect=elsewhere",
        ] {
            assert!(TypeItem::parse(item("Base", uri)).is_err(), "{uri}");
        }
        let mut invalid = main_item();
        invalid["selectionRange"]["end"]["character"] = json!(1);
        assert!(TypeItem::parse(invalid).is_err());
    }

    pub(super) async fn setup<'a>(
        server_name: &'static str,
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<Workspace>,
        Entity<Editor>,
        lsp::FakeLanguageServer,
        &'a mut VisualTestContext,
    ) {
        cx.update(|cx| {
            let _state = AppState::test(cx);
            trusted_worktrees::init(Default::default(), cx);
            crate::init(cx);
            editor::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/test"),
            json!({
                "app": {
                    "Main.java": format!("{PREFIX}Main extends Parent {{}}"),
                    "ReportFormatter.java":include_str!("../fixtures/java/application/src/main/java/sample/ReportFormatter.java"),
                    "DetailFormatter.java":include_str!("../fixtures/java/application/src/main/java/sample/DetailFormatter.java")
                },
                "lib": {
                    "Parent.java": format!("{PREFIX}Parent {{}}"),
                    "TextFormatter.java":include_str!("../fixtures/java/library/src/main/java/sample/TextFormatter.java"),
                    "AbstractFormatter.java":include_str!("../fixtures/java/library/src/main/java/sample/AbstractFormatter.java"),
                    "Formatter.java":include_str!("../fixtures/java/library/src/main/java/sample/Formatter.java"),
                    "Audit.java":include_str!("../fixtures/java/library/src/main/java/sample/Audit.java")
                },
                "classes.jar": "",
                "sources.jar": ""
            }),
        )
        .await;
        let project = Project::test_with_worktree_trust(fs, [path!("/test").as_ref()], cx).await;
        let (tree, mut servers) = project.read_with(cx, |project, cx| {
            project.languages().add(Arc::new(Language::new(
                LanguageConfig {
                    name: "Java".into(),
                    matcher: Arc::new(LanguageMatcher {
                        path_suffixes: vec!["java".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                None,
            )));
            let servers = project.languages().register_fake_lsp(
                "Java",
                FakeLspAdapter {
                    name: server_name,
                    initializer: Some(Box::new(|server| {
                        server.set_request_handler::<lsp::request::ExecuteCommand, _, _>(
                            |params, _| async move { Ok(Some(java_model(&params))) },
                        );
                    })),
                    ..Default::default()
                },
            );
            (
                project
                    .worktrees(cx)
                    .next()
                    .expect("worktree")
                    .read(cx)
                    .id(),
                servers,
            )
        });
        let store = project.read_with(cx, |project, _| project.worktree_store());
        let trust = cx.update(|cx| TrustedWorktrees::try_get_global(cx).expect("worktree trust"));
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            );
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        let editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path((tree, rel_path("app/Main.java")), None, true, window, cx)
            })
            .await
            .expect("open Main.java")
            .downcast::<Editor>()
            .expect("Java editor");
        editor.update_in(cx, |editor, window, cx| {
            let point = Point::new(0, PREFIX.len() as u32);
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                selections.select_ranges([point..point]);
            });
        });
        let server = servers.next().await.expect("fake server");
        cx.executor().run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(350));
        cx.executor().run_until_parked();
        if server_name == "jdtls" {
            workspace.read_with(cx, |workspace, cx| {
                let state = workspace
                    .project()
                    .read(cx)
                    .java_project(tree)
                    .expect("Java import");
                assert_eq!(
                    state.status(),
                    &project::java_project::JavaImportStatus::Ready
                );
            });
        }
        (workspace, editor, server, cx)
    }

    fn show(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<Picker<TypeHierarchyDelegate>> {
        cx.dispatch_action(ShowSupertypes);
        cx.executor().run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<TypeHierarchyView>(cx)
                .expect("hierarchy picker")
                .read(cx)
                .picker
                .clone()
        })
    }

    #[gpui::test]
    async fn navigates_on_demand_using_utf16_and_original_items(cx: &mut TestAppContext) {
        let (workspace, _, server, cx) = setup("jdtls", cx).await;
        server.set_request_handler::<Prepare, _, _>(|params, _| async move {
            assert_eq!(params["textDocument"]["uri"], main_item()["uri"]);
            assert_eq!(params["position"], main_item()["selectionRange"]["start"]);
            Ok(Some(vec![main_item()]))
        });
        server.set_request_handler::<Supertypes, _, _>(|params, _| async move {
            if params["item"] == main_item() {
                Ok(Some(vec![
                    item("Base", "jdt://contents/classes.jar/demo/Base.class?=demo"),
                    parent_item(),
                ]))
            } else {
                assert_eq!(params["item"], parent_item());
                Ok(None)
            }
        });
        server.set_request_handler::<Subtypes, _, _>(|params, _| async move {
            assert_eq!(params["item"], parent_item());
            Ok(Some(vec![main_item()]))
        });
        let picker = show(&workspace, cx);
        cx.simulate_input("parent");
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.state, State::Ready);
            assert_eq!(picker.delegate.match_count(), 1);
            assert_eq!(picker.delegate.item(0).expect("parent").raw, parent_item());
        });
        cx.dispatch_action(menu::SelectChild);
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.state, State::Ready);
            assert_eq!(picker.delegate.match_count(), 0);
        });
        cx.dispatch_action(ToggleDirection);
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.item(0).expect("subtype").raw, main_item());
        });
        cx.dispatch_action(menu::SelectParent);
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.match_count(), 2);
            assert_eq!(picker.delegate.selected, 1);
        });
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.project().read(cx).opened_buffers(cx).len(), 1);
        });
        cx.dispatch_action(menu::Confirm);
        cx.executor().run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<TypeHierarchyView>(cx).is_none());
            let editor = workspace
                .active_item_as::<Editor>(cx)
                .expect("parent editor");
            let editor = editor.read(cx);
            let (buffer, anchor) = editor
                .buffer()
                .read(cx)
                .text_anchor_for_position(editor.selections.newest_anchor().start, cx)
                .expect("cursor");
            assert_eq!(
                buffer.read(cx).file().expect("parent file").file_name(cx),
                "Parent.java"
            );
            assert_eq!(
                anchor.to_point_utf16(buffer.read(cx)).column,
                PREFIX.encode_utf16().count() as u32
            );
        });
    }

    #[gpui::test]
    async fn reuses_original_jdt_uri_when_querying_an_opened_library_class(
        cx: &mut TestAppContext,
    ) {
        static RESPONSES: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
            serde_json::from_str(include_str!(
                "../../project/src/java_project/jdt_responses.json"
            ))
            .expect("JDT LS responses")
        });
        enum ClassFileContents {}
        impl Request for ClassFileContents {
            type Params = lsp::TextDocumentIdentifier;
            type Result = Option<String>;
            const METHOD: &'static str = "java/classFileContents";
        }
        let (workspace, _, server, cx) = setup("jdtls", cx).await;
        let eclipse = &RESPONSES["eclipse"];
        let class_uri = eclipse["classUri"].as_str().expect("JDT class URI");
        server.set_request_handler::<Prepare, _, _>(move |params, _| async move {
            if params["textDocument"]["uri"] == main_item()["uri"] {
                Ok(Some(vec![main_item()]))
            } else {
                assert_eq!(params["textDocument"]["uri"], class_uri);
                Ok(Some(vec![item("Factory", class_uri)]))
            }
        });
        server.set_request_handler::<Supertypes, _, _>(move |params, _| async move {
            if params["item"] == main_item() {
                Ok(Some(vec![item("Factory", class_uri)]))
            } else {
                assert_eq!(params["item"], item("Factory", class_uri));
                Ok(None)
            }
        });
        server.set_request_handler::<lsp::request::ExecuteCommand, _, _>(
            move |params, _| async move {
                if params.command != "java.project.resolveSourceAttachment" {
                    return Ok(Some(java_model(&params)));
                }
                assert_eq!(params.arguments, vec![json!({"classFileUri": class_uri})]);
                let mut attachment = eclipse["attachment"].clone();
                attachment["attributes"]["jarPath"] = json!(path!("/test/classes.jar"));
                if cfg!(windows) {
                    attachment["attributes"]["sourceAttachmentPath"] =
                        json!(path!("/test/sources.jar"));
                }
                Ok(Some(attachment))
            },
        );
        server.set_request_handler::<ClassFileContents, _, _>(move |params, _| async move {
            assert_eq!(params.uri.as_str(), class_uri);
            Ok(Some(format!("{PREFIX}Factory {{}}")))
        });
        let picker = show(&workspace, cx);
        assert_eq!(
            picker.read_with(cx, |picker, _| picker.delegate.match_count()),
            1
        );
        cx.dispatch_action(menu::Confirm);
        cx.executor().run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<TypeHierarchyView>(cx).is_none());
            let editor = workspace
                .active_item_as::<Editor>(cx)
                .expect("archive editor");
            let buffer = editor.read(cx).active_buffer(cx).expect("archive buffer");
            assert!(buffer.read(cx).read_only());
            assert!(buffer.read(cx).file().is_none());
        });
        let picker = show(&workspace, cx);
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.state, State::Ready);
            assert_eq!(
                picker
                    .delegate
                    .root
                    .as_ref()
                    .expect("library root")
                    .uri
                    .as_str(),
                class_uri
            );
            assert_eq!(picker.delegate.match_count(), 0);
        });
    }

    #[gpui::test]
    async fn type_hierarchy_excludes_unavailable_targets_from_search_and_trail(
        cx: &mut TestAppContext,
    ) {
        let (workspace, _, server, cx) = setup("jdtls", cx).await;
        server.set_request_handler::<Prepare, _, _>(|_, _| async { Ok(Some(vec![main_item()])) });
        server.set_request_handler::<Supertypes, _, _>(|params, _| async move {
            assert_eq!(params["item"], main_item());
            let outside = Uri::from_file_path(path!("/sibling/Hidden.java")).expect("outside URI");
            Ok(Some(vec![item("Hidden", outside.as_str()), parent_item()]))
        });
        let picker = show(&workspace, cx);
        cx.simulate_input("Hidden");
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.match_count(), 0);
            assert!(picker.delegate.partial);
            assert_eq!(picker.delegate.items.len(), 1);
        });
        cx.dispatch_action(menu::SelectChild);
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, _| {
            assert!(picker.delegate.parents.is_empty());
            assert_eq!(
                picker
                    .delegate
                    .root
                    .as_ref()
                    .map(TypeItem::title)
                    .as_deref(),
                Some("Main")
            );
        });
    }

    #[gpui::test]
    async fn type_hierarchy_caps_large_service_replies(cx: &mut TestAppContext) {
        let (workspace, _, server, cx) = setup("jdtls", cx).await;
        server.set_request_handler::<Prepare, _, _>(|_, _| async { Ok(Some(vec![main_item()])) });
        server.set_request_handler::<Supertypes, _, _>(|_, _| async {
            let uri = Uri::from_file_path(path!("/test/lib/Parent.java")).expect("parent URI");
            let items = (0..600)
                .map(|index| {
                    let mut target = item("Parent", uri.as_str());
                    for field in ["range", "selectionRange"] {
                        target[field]["start"]["line"] = json!(index);
                        target[field]["end"]["line"] = json!(index);
                    }
                    target
                })
                .collect();
            Ok(Some(items))
        });
        let picker = show(&workspace, cx);
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.match_count(), 256);
            assert!(picker.delegate.partial);
        });
    }

    #[gpui::test]
    async fn outside_worktree_cannot_be_opened_or_expanded(cx: &mut TestAppContext) {
        let (workspace, _, server, cx) = setup("jdtls", cx).await;
        server.set_request_handler::<Prepare, _, _>(|_, _| async { Ok(Some(vec![main_item()])) });
        server.set_request_handler::<Supertypes, _, _>(|params, _| async move {
            assert_eq!(params["item"], main_item());
            let outside =
                Uri::from_file_path(path!("/sibling/External.java")).expect("outside URI");
            Ok(Some(vec![item("External", outside.as_str())]))
        });
        let picker = show(&workspace, cx);
        cx.dispatch_action(menu::Confirm);
        cx.executor().run_until_parked();
        assert_eq!(
            picker.read_with(cx, |picker, _| picker.delegate.state),
            State::OpenFailed
        );
        cx.dispatch_action(menu::SelectChild);
        cx.executor().run_until_parked();
        assert_eq!(
            picker.read_with(cx, |picker, _| picker.delegate.state),
            State::Failed
        );
        workspace.read_with(cx, |workspace, cx| {
            let project = workspace.project().read(cx);
            assert_eq!(project.opened_buffers(cx).len(), 1);
            assert_eq!(project.worktrees(cx).count(), 1);
        });
    }

    #[gpui::test]
    async fn revoking_trust_clears_results_and_disallows_navigation(cx: &mut TestAppContext) {
        let (workspace, _, server, cx) = setup("jdtls", cx).await;
        server.set_request_handler::<Prepare, _, _>(|_, _| async { Ok(Some(vec![main_item()])) });
        server.set_request_handler::<Supertypes, _, _>(|_, _| async {
            Ok(Some(vec![parent_item()]))
        });
        let picker = show(&workspace, cx);
        assert_eq!(
            picker.read_with(cx, |picker, _| picker.delegate.match_count()),
            1
        );
        let (store, tree, trust) = workspace.read_with(cx, |workspace, cx| {
            let project = workspace.project().read(cx);
            (
                project.worktree_store(),
                project
                    .worktrees(cx)
                    .next()
                    .expect("worktree")
                    .read(cx)
                    .id(),
                TrustedWorktrees::try_get_global(cx).expect("worktree trust"),
            )
        });
        trust.update(cx, |trust, cx| {
            trust.restrict(
                store.downgrade(),
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            );
        });
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.state, State::Stale);
            assert!(picker.delegate.source.is_none());
            assert_eq!(picker.delegate.match_count(), 0);
        });
    }

    #[gpui::test]
    async fn closing_the_picker_drops_an_inflight_request(cx: &mut TestAppContext) {
        let (workspace, _, server, cx) = setup("jdtls", cx).await;
        server.set_request_handler::<Prepare, _, _>(|_, _| std::future::pending());
        let picker = show(&workspace, cx);
        assert!(picker.read_with(cx, |picker, _| picker.delegate.task.is_some()));
        cx.dispatch_action(menu::Cancel);
        cx.executor().run_until_parked();
        assert!(picker.read_with(cx, |picker, _| picker.delegate.task.is_none()));
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<TypeHierarchyView>(cx).is_none());
        });
    }

    #[gpui::test]
    async fn invalidates_pending_request_after_edit(cx: &mut TestAppContext) {
        let (workspace, editor, server, cx) = setup("jdtls", cx).await;
        server.set_request_handler::<Prepare, _, _>(|_, _| std::future::pending());
        let picker = show(&workspace, cx);
        assert_eq!(
            picker.read_with(cx, |picker, _| picker.delegate.state),
            State::Loading
        );
        let buffer = editor.read_with(cx, |editor, cx| editor.active_buffer(cx).expect("source"));
        buffer.update(cx, |buffer, cx| buffer.edit([(0..0, " ")], None, cx));
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.state, State::Stale);
            assert!(picker.delegate.task.is_none());
            assert_eq!(picker.delegate.match_count(), 0);
        });
    }

    #[gpui::test]
    async fn refuses_other_java_servers(cx: &mut TestAppContext) {
        let (workspace, _, _server, cx) = setup("other-java", cx).await;
        let picker = show(&workspace, cx);
        assert_eq!(
            picker.read_with(cx, |picker, _| picker.delegate.state),
            State::Unavailable
        );
    }
}
