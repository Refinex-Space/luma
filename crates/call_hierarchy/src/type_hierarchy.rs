use std::{any::TypeId, marker::PhantomData, path::Path, sync::Arc};

use anyhow::{Context as _, Result, ensure};
use editor::{
    Editor, SelectionEffects,
    actions::{ShowSubtypes, ShowSupertypes},
    scroll::Autoscroll,
};
use gpui::{
    Action, App, AsyncWindowContext, Context, DismissEvent, DispatchPhase, Entity, EventEmitter,
    FocusHandle, Focusable, Render, Subscription, Task, WeakEntity, Window,
};
use language::{
    Bias, Buffer, BufferEvent, TextBufferSnapshot, ToPointUtf16, point_from_lsp, point_to_lsp,
};
use lsp::{LanguageServer, Uri, request::Request};
use picker::{Picker, PickerDelegate};
use project::{
    LspStoreEvent, Project,
    java_project::{JavaSymbol, parse_java_uri},
    project_settings::ProjectSettings,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use serde_json::{Value, json};
use settings::Settings;
use ui::{KeyBinding, ListItem, ListItemSpacing, prelude::*};
use workspace::{DismissDecision, ModalView, Workspace};

use super::{BASE_MODAL_WIDTH, CallHierarchySettings, ToggleDirection};

pub(super) fn register(editor: &mut Editor, _: Option<&mut Window>, _: &mut Context<Editor>) {
    if !editor.mode().is_full() {
        return;
    }
    editor
        .register_action_renderer(|editor, window, cx| {
            if !editor.lsp_data_enabled()
                || !editor
                    .language_at(editor.selections.newest_anchor().head(), cx)
                    .is_some_and(|language| language.name() == "Java")
            {
                return;
            }
            for (action, direction) in [
                (TypeId::of::<ShowSupertypes>(), Direction::Supertypes),
                (TypeId::of::<ShowSubtypes>(), Direction::Subtypes),
            ] {
                let editor = cx.weak_entity();
                window.on_action(action, move |_, phase, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && let Some(editor) = editor.upgrade()
                    {
                        show_hierarchy(editor, direction, window, cx);
                    }
                });
            }
        })
        .detach();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Supertypes,
    Subtypes,
}

impl Direction {
    fn opposite(self) -> Self {
        match self {
            Self::Supertypes => Self::Subtypes,
            Self::Subtypes => Self::Supertypes,
        }
    }

    fn label(self) -> &'static str {
        match self {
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
    uri: Uri,
    selection: lsp::Range,
}

impl TypeItem {
    fn parse(raw: Value) -> Result<Self> {
        let name = raw["name"]
            .as_str()
            .filter(|name| !name.is_empty())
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
            detail: raw["detail"].as_str().map(SharedString::new),
            uri,
            selection,
            raw,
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
    project: Entity<Project>,
    buffer: Entity<Buffer>,
    snapshot: TextBufferSnapshot,
    symbol: JavaSymbol,
    position: lsp::Position,
}

impl Source {
    fn new(editor: &Editor, project: Entity<Project>, cx: &mut App) -> Option<Self> {
        let (buffer, anchor) = editor
            .buffer()
            .read(cx)
            .text_anchor_for_position(editor.selections.newest_anchor().head(), cx)?;
        let symbol = project.update(cx, |project, cx| {
            project.java_symbol(buffer.clone(), anchor, cx).ok()
        })?;
        parse_java_uri(symbol.uri().as_str())?;
        let snapshot = buffer.read(cx).text_snapshot();
        Some(Self {
            project,
            buffer,
            symbol,
            position: point_to_lsp(anchor.to_point_utf16(&snapshot)),
            snapshot,
        })
    }

    fn current_server(&self, cx: &mut App) -> Option<Arc<LanguageServer>> {
        if self.buffer.read(cx).as_text_snapshot().version() != self.snapshot.version() {
            return None;
        }
        self.project.update(cx, |project, cx| {
            self.symbol.current_server(project, cx).ok()
        })
    }

    fn trusted_root(&self, path: &Path, cx: &mut App) -> Option<Arc<Path>> {
        self.current_server(cx)?;
        let (tree, relative) = self.project.read(cx).find_worktree(path, cx)?;
        let tree = tree.read(cx);
        if tree.id() != self.symbol.worktree_id()
            || tree
                .entry_for_path(&relative)
                .is_some_and(|entry| entry.is_external)
        {
            return None;
        }
        Some(tree.abs_path())
    }

    async fn validate_target(&self, uri: &Uri, cx: &mut AsyncWindowContext) -> Result<()> {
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
        let (server, timeout) = cx.update(|_, cx| {
            (
                self.current_server(cx),
                ProjectSettings::get_global(cx)
                    .global_lsp_settings
                    .get_request_timeout(),
            )
        })?;
        let items = server
            .context("JDT LS changed")?
            .request::<R>(params, timeout)
            .await
            .into_response()?
            .unwrap_or_default();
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
            self.validate_target(self.symbol.uri(), cx).await?;
            let mut roots = self
                .request::<Prepare>(
                    json!({"textDocument": {"uri": self.symbol.uri()}, "position": self.position}),
                    cx,
                )
                .await?;
            if roots.len() != 1 {
                return Ok((None, roots));
            }
            roots.pop().context("Missing Java type")?
        };
        self.validate_target(&root.uri, cx).await?;
        let params = json!({"item": root.raw});
        let items = match direction {
            Direction::Supertypes => self.request::<Supertypes>(params, cx).await?,
            Direction::Subtypes => self.request::<Subtypes>(params, cx).await?,
        };
        Ok((Some(root), items))
    }

    async fn open(&self, item: &TypeItem, cx: &mut AsyncWindowContext) -> Result<Entity<Buffer>> {
        self.validate_target(&item.uri, cx).await?;
        cx.update(|_, cx| {
            self.current_server(cx).map(|_| {
                self.project.update(cx, |project, cx| {
                    project.open_local_buffer_via_lsp(item.uri.clone(), self.symbol.server_id(), cx)
                })
            })
        })?
        .context("JDT LS changed")?
        .await
    }
}

fn show_hierarchy(editor: Entity<Editor>, direction: Direction, window: &mut Window, cx: &mut App) {
    let Some(workspace) = editor.read(cx).workspace() else {
        return;
    };
    let project = workspace.read(cx).project().clone();
    let source = editor.update(cx, |editor, cx| Source::new(editor, project, cx));
    let handle = workspace.downgrade();
    workspace.update(cx, |workspace, cx| {
        workspace.toggle_modal(window, cx, |window, cx| {
            TypeHierarchyView::new(source, handle, direction, window, cx)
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = Vec::new();
        if let Some(source) = &source {
            let id = source.symbol.server_id();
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

        let delegate = TypeHierarchyDelegate {
            view: cx.weak_entity(),
            workspace,
            direction,
            source,
            state: State::Loading,
            task: None,
            root: None,
            parents: Vec::new(),
            items: Vec::new(),
            matches: Vec::new(),
            selected: 0,
        };
        let width = CallHierarchySettings::get_global(cx)
            .modal_max_width
            .to_pixels(
                BASE_MODAL_WIDTH.to_pixels(window.rem_size()),
                window.viewport_size().width,
            );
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
        picker.update(cx, |picker, cx| picker.delegate.load(None, window, cx));
        Self {
            picker,
            _subscriptions: subscriptions,
        }
    }

    fn invalidate(&self, cx: &mut App) {
        self.picker
            .update(cx, |picker, cx| picker.delegate.invalidate(cx));
    }

    fn change_direction(&self, direction: Direction, window: &mut Window, cx: &mut App) {
        self.picker.update(cx, |picker, cx| {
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
            .key_context("CallHierarchyPicker")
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
        self.state = State::Loading;
        self.items.clear();
        self.matches.clear();
        self.selected = 0;
        cx.notify();
        self.task = Some(cx.spawn_in(window, async move |picker, cx| {
            let result = source.fetch(root, direction, cx).await;
            picker
                .update_in(cx, |picker, window, cx| {
                    if source.current_server(cx).is_none() {
                        picker.delegate.invalidate(cx);
                        return;
                    }
                    match result {
                        Ok((root, items)) => {
                            picker.delegate.root = root;
                            picker.delegate.items = items;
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
        let prompt = match self.direction {
            Direction::Supertypes => ui::t("Search supertypes…"),
            Direction::Subtypes => ui::t("Search subtypes…"),
        };
        if let Some(root) = &self.root {
            format!("{prompt}  {}", root.name).into()
        } else {
            prompt.into()
        }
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
                State::Unavailable => {
                    ui::t("Type hierarchy requires a trusted local Java project and JDT LS")
                }
                State::Stale => ui::t("Type hierarchy is out of date"),
                State::Loading => ui::t("Fetching type hierarchy…"),
                State::Failed => ui::t("Could not load type hierarchy"),
                State::Unsupported => ui::t("This JDT LS server does not support type hierarchy"),
                State::Cancelled => ui::t("Operation cancelled"),
                _ if !self.items.is_empty() => ui::t("No matches"),
                _ if self.root.is_none() => ui::t("No type under the cursor"),
                _ => match self.direction {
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
        let query = query.trim().to_lowercase();
        self.matches = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                (query.is_empty()
                    || item.name.to_lowercase().contains(&query)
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
        let item = self.item(self.selected)?.clone();
        self.parents.push((self.root.replace(item), self.direction));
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

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        let item = self.item(index)?;
        let path = item
            .uri
            .to_file_path()
            .ok()
            .and_then(|path| {
                let (tree, relative) = self
                    .source
                    .as_ref()?
                    .project
                    .read(cx)
                    .find_worktree(&path, cx)?;
                Some(format!(
                    "{}/{}",
                    tree.read(cx).root_name_str(),
                    relative.as_unix_str()
                ))
            })
            .unwrap_or_else(|| item.uri.path().to_owned());
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    v_flex()
                        .min_w_0()
                        .child(
                            h_flex()
                                .gap_2()
                                .overflow_x_hidden()
                                .child(Label::new(item.name.clone()).truncate())
                                .when_some(item.detail.clone(), |row, detail| {
                                    row.child(Label::new(detail).color(Color::Muted).truncate())
                                }),
                        )
                        .child(
                            Label::new(format!(
                                "{}:{}",
                                path,
                                item.selection.start.line.saturating_add(1)
                            ))
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate_start(),
                        ),
                ),
        )
    }

    fn render_footer(
        &self,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<gpui::AnyElement> {
        if matches!(self.state, State::Stale | State::Unavailable) {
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
                    row.child(Label::new(ui::t("Opening type declaration…")).color(Color::Muted))
                })
                .when(self.state == State::OpenFailed, |row| {
                    row.child(
                        Label::new(ui::t("Could not open type declaration")).color(Color::Error),
                    )
                })
                .when(!self.parents.is_empty(), |row| {
                    row.child(button("back-type", ui::t("Back"), &menu::SelectParent))
                })
                .when(
                    matches!(self.state, State::Failed | State::Cancelled),
                    |row| {
                        let action: &dyn Action = match self.direction {
                            Direction::Supertypes => &ShowSupertypes,
                            Direction::Subtypes => &ShowSubtypes,
                        };
                        row.child(button("retry-type", ui::t("Retry"), action))
                    },
                )
                .when(!self.matches.is_empty(), |row| {
                    row.child(button(
                        "expand-type",
                        self.direction.label(),
                        &menu::SelectChild,
                    ))
                })
                .child(button(
                    "switch-type",
                    ui::t("Switch Direction"),
                    &ToggleDirection,
                ))
                .into_any_element(),
        )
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

    async fn setup<'a>(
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
                "app": {"Main.java": format!("{PREFIX}Main extends Parent {{}}")},
                "lib": {"Parent.java": format!("{PREFIX}Parent {{}}")},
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
                            |_, _| async { Ok(Some(json!([]))) },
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
                .text_anchor_for_position(editor.selections.newest_anchor().head(), cx)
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
                    return Ok(Some(json!([])));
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
