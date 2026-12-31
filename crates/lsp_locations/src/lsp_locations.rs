mod java_usages;
pub mod spring;
mod symbol_trace;
mod value_flow;

use std::any::TypeId;
use std::ops::Range;
use std::sync::Arc;

use collections::HashMap;
use editor::actions::{
    FindAllReferences, GoToDeclaration, GoToDefinition, GoToImplementation, GoToTypeDefinition,
};
use editor::hover_links::{HoverLink, OpenDefinitionLocations};
use editor::{Editor, EditorSettings, GotoDefinitionKind, OpenResultsIn};
use file_icons::FileIcons;
use fuzzy::StringMatchCandidate;
use gpui::{
    AnyElement, App, AppContext, AsyncWindowContext, Context, DismissEvent, DispatchPhase, Entity,
    EventEmitter, FocusHandle, Focusable, HighlightStyle, StyledText, Subscription, Task,
    TextStyle, WeakEntity, prelude::*,
};
use language::{Buffer, HighlightId, LanguageAwareStyling};
use picker::{Picker, PickerDelegate};
use project::{
    Location, LocationLink, Project, ProjectPath,
    navigation::{NavigationKind, NavigationQuery, NavigationResults, NavigationScope},
};
use settings::{GoToDefinitionFallback, Settings as _};
use text::{Anchor, Point};
use theme_settings::ThemeSettings;
use ui::{Divider, FluentBuilder, Tooltip};
use ui::{ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::item::ItemSettings;
use workspace::notifications::NotificationId;
use workspace::pane::NavigationEntry;
use workspace::{ModalView, Toast, Workspace};

gpui::actions!(lsp_locations, [CycleNavigationScope, PinNavigationResults]);

gpui::actions!(
    editor,
    [
        /// Previews a definition without leaving the current editor.
        QuickDefinition,
        /// Shows the symbol's usages in a popup.
        ShowUsages,
        /// Shows the symbol's usages in the current document only.
        FindUsagesInFile
    ]
);

fn scope_label(scope: NavigationScope) -> &'static str {
    match scope {
        NavigationScope::Project => ui::t("Project"),
        NavigationScope::Worktree => ui::t("Worktree"),
        NavigationScope::File => ui::t("Current File"),
    }
}

fn next_scope(scope: NavigationScope) -> NavigationScope {
    match scope {
        NavigationScope::Project => NavigationScope::Worktree,
        NavigationScope::Worktree => NavigationScope::File,
        NavigationScope::File => NavigationScope::Project,
    }
}

pub fn init(cx: &mut App) {
    spring::init(cx);
    value_flow::init(cx);
    cx.observe_new(|workspace: &mut Workspace, _, cx| {
        if !workspace.project().read(cx).is_local() {
            return;
        }
        workspace.register_action(
            |workspace, _: &editor::actions::RestartSpringLanguageServer, _, cx| {
                let project = workspace.project().clone();
                let tree = workspace
                    .active_item(cx)
                    .and_then(|item| item.project_path(cx))
                    .map(|path| path.worktree_id)
                    .or_else(|| {
                        let mut trees = project.read(cx).visible_worktrees(cx);
                        let tree = trees.next()?.read(cx).id();
                        trees.next().is_none().then_some(tree)
                    });
                if let Some(tree) = tree {
                    project.update(cx, |project, cx| project.restart_spring_tools(tree, cx));
                }
            },
        );
        workspace.register_action(
            |workspace, _: &editor::actions::SelectSpringLanguageServer, _, cx| {
                select_spring_tools(workspace, cx);
            },
        );
    })
    .detach();
    cx.observe_new(register).detach();
    cx.observe_new(java_usages::register).detach();
}

fn select_spring_tools(workspace: &Workspace, cx: &mut Context<Workspace>) {
    use project::spring::{update_server_jar, user_server_jar, validate_server_jar};
    use project::trusted_worktrees::TrustedWorktrees;
    use std::sync::atomic::{AtomicBool, Ordering};

    let project = workspace.project().clone();
    let fs = project.read(cx).fs().clone();
    let previous = user_server_jar(cx);
    let roots = |project: &Project, cx: &App| {
        let trust = TrustedWorktrees::try_get_global(cx);
        let store = project.worktree_store();
        project
            .worktrees(cx)
            .filter_map(|handle| {
                let tree = handle.read(cx);
                if !tree.is_local() {
                    return None;
                }
                let grant = trust
                    .as_ref()
                    .and_then(|trust| trust.read(cx).worktree_trust_version(&store, tree.id(), cx));
                Some((tree.abs_path().to_path_buf(), tree.id(), grant))
            })
            .collect::<Vec<_>>()
    };
    let excluded = roots(project.read(cx), cx);
    let selection = cx.prompt_for_paths(gpui::PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some(ui::t("Use trusted Spring Tools JAR").into()),
    });
    cx.spawn(async move |workspace, cx| {
        let result = async {
            let Some(jar) = selection.await??.and_then(|paths| paths.into_iter().next()) else {
                return anyhow::Ok(true);
            };
            let paths = excluded
                .iter()
                .map(|(path, ..)| path.clone())
                .collect::<Vec<_>>();
            let selected = validate_server_jar(fs.as_ref(), &jar, &paths).await?;
            let applied = Arc::new(AtomicBool::new(false));
            let saved = cx.update({
                let applied = applied.clone();
                let workspace = workspace.clone();
                move |cx| {
                    settings::update_settings_file_with_completion(fs, cx, move |settings, cx| {
                        let Some(workspace) = workspace.upgrade() else {
                            return;
                        };
                        if workspace.read(cx).project() != &project
                            || roots(project.read(cx), cx) != excluded
                        {
                            return;
                        }
                        if update_server_jar(settings, previous.as_deref(), Some(&selected)).is_ok()
                        {
                            applied.store(true, Ordering::Release);
                        }
                    })
                }
            });
            saved.await??;
            Ok(applied.load(Ordering::Acquire))
        }
        .await;
        let message = match result {
            Ok(true) => return,
            Ok(false) => {
                ui::t("Spring Tools settings changed. Review the current JAR and select again.")
            }
            Err(error) => {
                log::warn!("Spring Tools selection failed: {error}");
                ui::t("Could not select Spring Tools. Choose a trusted JAR outside the workspace.")
            }
        };
        workspace
            .update(cx, |workspace, cx| {
                let owner = cx.weak_entity();
                let toast = Toast::new(
                    NotificationId::unique::<editor::actions::SelectSpringLanguageServer>(),
                    message,
                )
                .on_click(ui::t("Select Spring Tools JAR"), move |_, cx| {
                    owner
                        .update(cx, |workspace, cx| select_spring_tools(workspace, cx))
                        .log_err();
                });
                workspace.show_toast(toast, cx);
            })
            .log_err();
    })
    .detach();
}

/// Registers handlers for the navigation actions on each full editor. When the
/// action resolves to [`OpenResultsIn::Picker`], we open the filterable picker;
/// otherwise we `cx.propagate()` so the editor's own handler runs and builds a
/// multibuffer.
fn register(editor: &mut Editor, _window: Option<&mut Window>, cx: &mut Context<Editor>) {
    if !editor.mode().is_full() {
        return;
    }
    java_usages::register_editor(editor);
    symbol_trace::register(editor, cx);
    editor
        .register_action_renderer(|editor, window, _| {
            if editor.lsp_data_enabled() {
                window.on_action(
                    TypeId::of::<OpenDefinitionLocations>(),
                    |action, phase, window, cx| {
                        if phase == DispatchPhase::Bubble {
                            handle_definition_locations(
                                action.downcast_ref().expect("definition action"),
                                window,
                                cx,
                            );
                        }
                    },
                );
            }
        })
        .detach();
    let handle = cx.entity().downgrade();
    register_popup::<QuickDefinition>(editor, &handle, LspPickerKind::QuickDefinition);
    register_popup::<ShowUsages>(editor, &handle, LspPickerKind::ShowUsages);
    register_popup::<FindUsagesInFile>(editor, &handle, LspPickerKind::FindUsagesInFile);
    editor
        .register_action({
            let editor = handle.clone();
            move |_: &editor::actions::Cancel, _, cx| {
                if let Some(workspace) = editor
                    .upgrade()
                    .and_then(|editor| editor.read(cx).workspace())
                    && workspace.update(cx, |workspace, cx| {
                        LocationTasks::cancel_popup(workspace, &editor, cx)
                    })
                {
                    return;
                }
                cx.propagate();
            }
        })
        .detach();
    editor
        .register_action({
            let handle = handle.clone();
            move |action: &GoToDefinition, window, cx| {
                handle_nav_action(
                    action.open_results_in,
                    LspPickerKind::Definition,
                    &handle,
                    window,
                    cx,
                );
            }
        })
        .detach();
    editor
        .register_action({
            let handle = handle.clone();
            move |action: &GoToDeclaration, window, cx| {
                handle_nav_action(
                    action.open_results_in,
                    LspPickerKind::Declaration,
                    &handle,
                    window,
                    cx,
                );
            }
        })
        .detach();
    editor
        .register_action({
            let handle = handle.clone();
            move |action: &GoToImplementation, window, cx| {
                handle_nav_action(
                    action.open_results_in,
                    LspPickerKind::Implementation,
                    &handle,
                    window,
                    cx,
                );
            }
        })
        .detach();
    editor
        .register_action({
            let handle = handle.clone();
            move |action: &GoToTypeDefinition, window, cx| {
                handle_nav_action(
                    action.open_results_in,
                    LspPickerKind::TypeDefinition,
                    &handle,
                    window,
                    cx,
                );
            }
        })
        .detach();
    editor
        .register_action(move |action: &FindAllReferences, window, cx| {
            handle_nav_action(
                action.open_results_in,
                LspPickerKind::References,
                &handle,
                window,
                cx,
            );
        })
        .detach();
}

fn register_popup<A: gpui::Action>(
    editor: &mut Editor,
    handle: &WeakEntity<Editor>,
    kind: LspPickerKind,
) {
    let handle = handle.clone();
    editor
        .register_action(move |_: &A, window, cx| {
            LspLocationsPicker::open_for_editor(kind, handle.clone(), window, cx);
        })
        .detach();
}

/// Either opens the picker for the editor, or propagates the action so the
/// editor's built-in (multibuffer) handler runs. A `None` argument falls back to
/// the `lsp_results_location` setting.
fn handle_nav_action(
    open_results_in: Option<OpenResultsIn>,
    kind: LspPickerKind,
    editor: &WeakEntity<Editor>,
    window: &mut Window,
    cx: &mut App,
) {
    let open_results_in =
        open_results_in.unwrap_or_else(|| EditorSettings::get_global(cx).lsp_results_location);
    if open_results_in != OpenResultsIn::Picker {
        cx.propagate();
        return;
    }
    LspLocationsPicker::open_for_editor(kind, editor.clone(), window, cx);
}

fn handle_definition_locations(
    action: &OpenDefinitionLocations,
    window: &mut Window,
    cx: &mut App,
) {
    let action = &action.0;
    let Some(editor) = action.editor.upgrade() else {
        return;
    };
    if !editor.read(cx).lsp_data_enabled()
        || !editor
            .read(cx)
            .buffer()
            .read(cx)
            .snapshot(cx)
            .can_resolve(&action.position)
    {
        return;
    }
    let Some(workspace) = editor.read(cx).workspace() else {
        cx.propagate();
        return;
    };
    if EditorSettings::get_global(cx).lsp_results_location != OpenResultsIn::Picker
        || action
            .locations
            .iter()
            .any(|location| location.buffer.read(cx).file().is_none())
    {
        cx.propagate();
        return;
    }
    let project = workspace.read(cx).project().clone();
    let matches = if let Some(proof) = &action.navigation {
        let results = proof.read(cx);
        if !results.belongs_to(&project) {
            return;
        }
        let Some(selected) = results.select(action.locations.clone(), cx) else {
            return;
        };
        let Some(locations) = selected.checked(cx) else {
            return;
        };
        Matches {
            items: build_location_matches(locations, cx),
            navigation: Some(selected),
        }
    } else {
        let Some((buffer, position)) = editor
            .read(cx)
            .buffer()
            .read(cx)
            .text_anchor_for_position(action.position, cx)
        else {
            return;
        };
        let Some(request) = LocationRequest::at(&editor, &project, buffer, position, cx) else {
            return;
        };
        let Some(matches) = request.resolve(action.locations.clone(), cx) else {
            return;
        };
        matches
    };
    if matches.items.len() < 2 && matches.omitted() == 0 {
        cx.propagate();
        return;
    }
    if matches.items.is_empty() {
        workspace.update(cx, |workspace, cx| notify_changed(workspace, cx));
        return;
    }
    let kind = match action.kind {
        GotoDefinitionKind::Symbol => LspPickerKind::Definition,
        GotoDefinitionKind::Type => LspPickerKind::TypeDefinition,
        GotoDefinitionKind::Declaration => LspPickerKind::Declaration,
        GotoDefinitionKind::Implementation => LspPickerKind::Implementation,
    };
    workspace.update(cx, |workspace, cx| {
        let project = workspace.project().clone();
        workspace.toggle_modal(window, cx, |window, cx| {
            let mut delegate = LspLocationsDelegate::new(
                kind,
                matches.items,
                project,
                action.editor.clone(),
                action.origin.clone(),
            );
            delegate.navigation = matches.navigation;
            delegate.requested_split = action.split;
            LspLocationsPicker::with_delegate(delegate, window, cx)
        });
    });
}

/// Runs the LSP query for `kind` and returns the raw locations. Returns `None`
/// (and reports any error) when there is nothing to query, so the caller stops
/// without an empty-results toast. Deduplication and dropping fileless results
/// happen later in [`build_location_matches`].
async fn run_picker_query(
    kind: LspPickerKind,
    editor: &WeakEntity<Editor>,
    workspace: &WeakEntity<Workspace>,
    project: &Entity<Project>,
    cx: &mut AsyncWindowContext,
) -> Option<Vec<Location>> {
    let query = editor
        .update(cx, |editor, cx| kind.run_query(editor, project, cx))
        .ok()
        .flatten()?;
    match query.await {
        Ok(locations) => Some(locations),
        Err(error) => {
            log::error!("LSP {kind:?} query failed: {error:#}");
            workspace
                .update(cx, |workspace, cx| workspace.show_error(error, cx))
                .log_err();
            None
        }
    }
}

fn notify_changed(workspace: &mut Workspace, cx: &mut Context<Workspace>) {
    struct LocationsChanged;
    workspace.show_toast(
        Toast::new(
            NotificationId::unique::<LocationsChanged>(),
            ui::t("Results changed. Run the query again."),
        )
        .autohide(),
        cx,
    );
}

struct Matches {
    items: Vec<LocationMatch>,
    navigation: Option<NavigationResults>,
}

impl Matches {
    fn omitted(&self) -> usize {
        self.navigation
            .as_ref()
            .map_or(0, NavigationResults::omitted)
    }
}

struct PendingLocation {
    task: Task<()>,
    popup: Option<WeakEntity<Editor>>,
}

#[derive(Default)]
struct LocationTasks(HashMap<WeakEntity<Workspace>, PendingLocation>);
impl gpui::Global for LocationTasks {}

struct NavigationProgress;

impl LocationTasks {
    fn dismiss_progress(workspace: &mut Workspace, cx: &mut Context<Workspace>) {
        workspace.dismiss_toast(&NotificationId::unique::<NavigationProgress>(), cx);
    }

    fn cancel_popup(
        workspace: &mut Workspace,
        editor: &WeakEntity<Editor>,
        cx: &mut Context<Workspace>,
    ) -> bool {
        let owner = cx.weak_entity();
        let Some(pending) = cx.default_global::<LocationTasks>().0.get_mut(&owner) else {
            return false;
        };
        if pending.task.is_ready() || pending.popup.as_ref() != Some(editor) {
            return false;
        }
        pending.task = Task::ready(());
        pending.popup = None;
        Self::dismiss_progress(workspace, cx);
        true
    }

    fn track(
        workspace: &mut Workspace,
        task: Task<()>,
        popup: Option<WeakEntity<Editor>>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        // Even the same cursor and document version can have a newer navigation request.
        Self::dismiss_progress(workspace, cx);
        let owner = cx.weak_entity();
        // Returning to the same caret cannot restore a request abandoned
        // during lookup or after confirmation. The picker owns focus in between.
        let task = if let Some(editor) = popup.as_ref().and_then(WeakEntity::upgrade) {
            let selection = *editor.read(cx).selections.newest_anchor();
            let blurred = cx.subscribe(
                &editor,
                move |workspace, editor, event: &editor::EditorEvent, cx| {
                    if matches!(event, editor::EditorEvent::Blurred)
                        || (matches!(
                            event,
                            editor::EditorEvent::SelectionsChanged { local: true }
                        ) && *editor.read(cx).selections.newest_anchor() != selection)
                    {
                        Self::cancel_popup(workspace, &editor.downgrade(), cx);
                    }
                },
            );
            let changed = cx.subscribe_self({
                let editor = editor.downgrade();
                move |workspace, event: &workspace::Event, cx| {
                    if matches!(event, workspace::Event::ActiveItemChanged)
                        && workspace.active_item_as::<Editor>(cx) != editor.upgrade()
                    {
                        Self::cancel_popup(workspace, &editor, cx);
                    }
                }
            });
            let deactivated = cx.observe_window_activation(window, {
                let editor = editor.downgrade();
                move |workspace, window, cx| {
                    if !window.is_window_active() {
                        Self::cancel_popup(workspace, &editor, cx);
                    }
                }
            });
            cx.spawn(async move |_, _| {
                let _subscriptions = (blurred, changed, deactivated);
                task.await;
            })
        } else {
            task
        };
        if cx
            .default_global::<LocationTasks>()
            .0
            .insert(owner.clone(), PendingLocation { task, popup })
            .is_none()
        {
            cx.on_release(move |_, cx| {
                cx.default_global::<LocationTasks>().0.remove(&owner);
            })
            .detach();
        }
    }
}

struct LocationRequest {
    editor: WeakEntity<Editor>,
    buffer: Entity<Buffer>,
    position: Anchor,
    query: Option<NavigationQuery>,
}

impl LocationRequest {
    fn capture(editor: &Entity<Editor>, project: &Entity<Project>, cx: &App) -> Option<Self> {
        let (buffer, position) = symbol_trace::cursor(editor.read(cx), cx)?;
        Self::at(editor, project, buffer, position, cx)
    }

    fn at(
        editor: &Entity<Editor>,
        project: &Entity<Project>,
        buffer: Entity<Buffer>,
        position: Anchor,
        cx: &App,
    ) -> Option<Self> {
        let query = if project.read(cx).is_local() && !project.read(cx).is_shared() {
            Some(NavigationQuery::capture(project, &buffer, cx)?)
        } else {
            None
        };
        Some(Self {
            editor: editor.downgrade(),
            buffer,
            position,
            query,
        })
    }

    fn current(&self, workspace: &Workspace, cx: &App) -> bool {
        let Some(editor) = self.editor.upgrade() else {
            return false;
        };
        workspace.active_item_as::<Editor>(cx).as_ref() == Some(&editor)
            && symbol_trace::cursor(editor.read(cx), cx).is_some_and(|(buffer, position)| {
                self.buffer == buffer && self.position == position
            })
            && self.query.as_ref().is_none_or(|query| query.current(cx))
    }

    fn resolve(&self, locations: Vec<Location>, cx: &App) -> Option<Matches> {
        if let Some(query) = &self.query {
            let proof = query.resolve_for_editor(locations, cx)?;
            Some(Matches {
                items: build_location_matches(proof.checked(cx)?, cx),
                navigation: Some(proof),
            })
        } else {
            Some(Matches {
                items: build_location_matches(&locations, cx),
                navigation: None,
            })
        }
    }

    async fn run(
        &self,
        kind: LspPickerKind,
        workspace: &WeakEntity<Workspace>,
        project: &Entity<Project>,
        cx: &mut AsyncWindowContext,
    ) -> Option<Matches> {
        if !workspace
            .read_with(cx, |workspace, cx| self.current(workspace, cx))
            .ok()?
        {
            return None;
        }
        let request = self
            .editor
            .update(cx, |editor, cx| {
                let query = self.query.as_ref()?;
                let head = if kind.references() {
                    self.position
                } else {
                    let provider = editor.semantics_provider()?;
                    if provider.navigation_project().as_ref() != Some(project) {
                        return None;
                    }
                    let (source, position) = editor.definition_query_position(cx)?;
                    if source != self.buffer {
                        return None;
                    }
                    position
                };
                Some((head, query.request(kind.method(), head, cx)))
            })
            .ok()?;
        if let Some((position, task)) = request {
            let mut response = match task.await {
                Ok(response) => response,
                Err(error) => {
                    workspace
                        .update(cx, |owner, cx| {
                            if self.current(owner, cx) {
                                owner.show_error(error, cx);
                            }
                        })
                        .log_err();
                    return None;
                }
            };
            return workspace
                .read_with(cx, |workspace, cx| {
                    if !self.current(workspace, cx) {
                        return None;
                    }
                    response.links.retain(|link| {
                        kind.references()
                            || kind == LspPickerKind::QuickDefinition
                            || editor::hover_links::exclude_link_to_position(
                                &self.buffer,
                                &position,
                                link,
                                cx,
                            )
                    });
                    let proof = response.verify(self.query.as_ref()?, cx)?;
                    let locations = proof.checked(cx)?;
                    let attachment = match locations {
                        [only] if kind.popup() && only.buffer.read(cx).file().is_none() => project
                            .read(cx)
                            .lsp_store()
                            .read(cx)
                            .java_class_title(&only.buffer)
                            .map(SharedString::from),
                        _ => None,
                    };
                    Some(Matches {
                        items: build_location_matches_with_attachment(locations, attachment, cx),
                        navigation: Some(proof),
                    })
                })
                .ok()?;
        }
        if kind.popup() {
            show_no_results_toast(workspace, kind, cx);
            return None;
        }
        let locations = run_picker_query(kind, &self.editor, workspace, project, cx).await?;
        workspace
            .read_with(cx, |workspace, cx| {
                if !self.current(workspace, cx) {
                    return None;
                }
                self.resolve(locations, cx)
            })
            .ok()?
    }
}

fn show_no_results_toast(
    workspace: &WeakEntity<Workspace>,
    kind: LspPickerKind,
    cx: &mut AsyncWindowContext,
) {
    workspace
        .update(cx, |workspace, cx| {
            struct NoLspResults;
            workspace.show_toast(
                Toast::new(
                    NotificationId::unique::<NoLspResults>(),
                    kind.empty_message(),
                )
                .autohide(),
                cx,
            );
        })
        .log_err();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LspPickerKind {
    References,
    Definition,
    Declaration,
    Implementation,
    TypeDefinition,
    QuickDefinition,
    ShowUsages,
    FindUsagesInFile,
}

impl LspPickerKind {
    fn popup(self) -> bool {
        matches!(
            self,
            Self::QuickDefinition | Self::ShowUsages | Self::FindUsagesInFile
        )
    }

    fn references(self) -> bool {
        matches!(
            self,
            Self::References | Self::ShowUsages | Self::FindUsagesInFile
        )
    }

    fn method(self) -> NavigationKind {
        match self {
            Self::References | Self::ShowUsages => NavigationKind::References,
            Self::FindUsagesInFile => NavigationKind::ReferencesInFile,
            Self::Definition | Self::QuickDefinition => NavigationKind::Definition,
            Self::Declaration => NavigationKind::Declaration,
            Self::Implementation => NavigationKind::Implementation,
            Self::TypeDefinition => NavigationKind::TypeDefinition,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::QuickDefinition => ui::t("Quick Definition"),
            Self::ShowUsages => ui::t("Show Usages"),
            Self::FindUsagesInFile => ui::t("Find Usages in File"),
            Self::References => ui::t("References"),
            Self::Declaration => ui::t("Declarations"),
            Self::Definition => ui::t("Definitions"),
            Self::Implementation => ui::t("Implementations"),
            Self::TypeDefinition => ui::t("Types"),
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            Self::ShowUsages | Self::FindUsagesInFile => ui::t("Filter usages…"),
            LspPickerKind::References => ui::t("Filter references…"),
            LspPickerKind::Definition | Self::QuickDefinition => ui::t("Filter definitions…"),
            LspPickerKind::Declaration => ui::t("Filter declarations…"),
            LspPickerKind::Implementation => ui::t("Filter implementations…"),
            LspPickerKind::TypeDefinition => ui::t("Filter type definitions…"),
        }
    }

    /// Message shown when the query produces no results, so the command does not
    /// appear to silently do nothing.
    fn empty_message(self) -> &'static str {
        match self {
            Self::ShowUsages | Self::FindUsagesInFile => ui::t("No usages found"),
            LspPickerKind::References => ui::t("No references found"),
            LspPickerKind::Definition | Self::QuickDefinition => ui::t("No definitions found"),
            LspPickerKind::Declaration => ui::t("No declarations found"),
            LspPickerKind::Implementation => ui::t("No implementations found"),
            LspPickerKind::TypeDefinition => ui::t("No type definitions found"),
        }
    }

    /// Runs the query for this kind against the active editor, returning the raw
    /// locations to populate the picker.
    fn run_query(
        self,
        editor: &mut Editor,
        project: &Entity<Project>,
        cx: &mut Context<Editor>,
    ) -> Option<Task<anyhow::Result<Vec<Location>>>> {
        match self {
            Self::ShowUsages | Self::FindUsagesInFile | Self::QuickDefinition => None,
            LspPickerKind::References => editor.find_all_references_locations(project, cx),
            LspPickerKind::Definition => {
                editor.definition_locations_of_kind(GotoDefinitionKind::Symbol, cx)
            }
            LspPickerKind::Declaration => {
                editor.definition_locations_of_kind(GotoDefinitionKind::Declaration, cx)
            }
            LspPickerKind::Implementation => {
                editor.definition_locations_of_kind(GotoDefinitionKind::Implementation, cx)
            }
            LspPickerKind::TypeDefinition => {
                editor.definition_locations_of_kind(GotoDefinitionKind::Type, cx)
            }
        }
    }
}

pub struct LspLocationsPicker {
    picker: Entity<Picker<LspLocationsDelegate>>,
    _subscriptions: Vec<Subscription>,
}

impl LspLocationsPicker {
    fn open_for_editor(
        kind: LspPickerKind,
        editor: WeakEntity<Editor>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(editor) = editor.upgrade() else {
            return;
        };
        let Some(workspace) = editor.read(cx).workspace() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            Self::open(kind, editor, workspace, window, cx);
        });
    }

    /// Opens the picker for `kind`: runs a fresh LSP query and shows the
    /// results. An empty definitions query falls back to references when the
    /// `go_to_definition_fallback` setting calls for it, matching
    /// [`Editor::go_to_definition`].
    fn open(
        kind: LspPickerKind,
        editor: Entity<Editor>,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let project = workspace.project().clone();
        let fallback = EditorSettings::get_global(cx).go_to_definition_fallback;
        if kind.popup()
            && (!editor.read(cx).lsp_data_enabled()
                || !project.read(cx).is_local()
                || project.read(cx).is_shared())
        {
            struct UnavailableNavigation;
            workspace.show_toast(
                Toast::new(
                    NotificationId::unique::<UnavailableNavigation>(),
                    ui::t("Semantic navigation is unavailable for this file."),
                )
                .autohide(),
                cx,
            );
            return;
        }
        let Some(request) = LocationRequest::capture(&editor, &project, cx) else {
            notify_changed(workspace, cx);
            return;
        };
        let editor = editor.downgrade();
        let popup = kind.popup().then(|| editor.clone());
        let task = cx.spawn_in(window, async move |workspace, cx| {
            // The kind the user invoked, kept for user-facing messages even if
            // the query below falls back to references.
            let invoked_kind = kind;
            let mut kind = kind;

            // Decide whether to jump only after duplicate and unverified
            // ranges have been removed. An explicit preview always stays put.
            let Some(mut matches) = request.run(kind, &workspace, &project, cx).await else {
                return;
            };
            // Ordinary navigation can jump straight to a verified JDT attachment.
            if !kind.popup()
                && matches.items.is_empty()
                && matches.omitted() == 0
                && let Some(proof) = &matches.navigation
                && let Some(target) = workspace
                    .read_with(cx, |owner, cx| {
                        if !request.current(owner, cx) {
                            return None;
                        }
                        let [target] = proof.checked(cx)? else {
                            return None;
                        };
                        target
                            .buffer
                            .read(cx)
                            .file()
                            .is_none()
                            .then(|| target.clone())
                    })
                    .ok()
                    .flatten()
            {
                if let Ok(task) = editor.update_in(cx, |editor, window, cx| {
                    editor.open_semantic_location(target, proof.clone(), false, window, cx)
                }) {
                    task.await.log_err();
                }
                return;
            }

            if matches.items.is_empty()
                && matches.omitted() == 0
                && kind == LspPickerKind::Definition
                && fallback == GoToDefinitionFallback::FindAllReferences
            {
                kind = LspPickerKind::References;
                let Some(references) = request.run(kind, &workspace, &project, cx).await else {
                    return;
                };
                matches = references;
            }

            if matches.items.is_empty() {
                if matches.omitted() > 0 {
                    workspace
                        .update(cx, |owner, cx| notify_changed(owner, cx))
                        .log_err();
                } else {
                    show_no_results_toast(&workspace, invoked_kind, cx);
                }
                return;
            }

            if !workspace
                .update_in(cx, |workspace, window, cx| {
                    request.current(workspace, cx)
                        && !workspace.has_active_modal(window, cx)
                        && (!kind.popup()
                            || editor.upgrade().is_some_and(|editor| {
                                editor.focus_handle(cx).contains_focused(window, cx)
                            }))
                })
                .unwrap_or(false)
            {
                return;
            }
            // A single surviving candidate is not necessarily unique when
            // another location was filtered or changed during the query.
            if !kind.popup() && matches.items.len() == 1 && matches.omitted() == 0 {
                if let Some(item) = matches.items.into_iter().next()
                    && let Ok(task) = editor.update_in(cx, |editor, window, cx| {
                        let location = item.location();
                        if let Some(results) = matches.navigation {
                            editor.open_semantic_location(location, results, false, window, cx)
                        } else {
                            editor.open_location(location, false, window, cx)
                        }
                    })
                {
                    task.await.log_err();
                }
                return;
            }
            workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.toggle_modal(window, cx, |window, cx| {
                        Self::new(kind, matches, project, editor, None, window, cx)
                    });
                })
                .log_err();
        });
        LocationTasks::track(workspace, task, popup, window, cx);
    }

    fn new(
        kind: LspPickerKind,
        matches: Matches,
        project: Entity<Project>,
        editor: WeakEntity<Editor>,
        origin: Option<NavigationEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut delegate = LspLocationsDelegate::new(kind, matches.items, project, editor, origin);
        delegate.navigation = matches.navigation;
        if kind.popup() {
            delegate.popup_source = delegate
                .editor
                .upgrade()
                .and_then(|editor| symbol_trace::cursor(editor.read(cx), cx));
        }
        if kind == LspPickerKind::FindUsagesInFile {
            delegate.scope = NavigationScope::File;
            delegate.rebuild_entries();
        }
        Self::with_delegate(delegate, window, cx)
    }

    fn with_delegate(
        delegate: LspLocationsDelegate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let quick_definition = delegate.kind == LspPickerKind::QuickDefinition;
        let preview = if quick_definition {
            picker_preview::definition_preview(delegate.project.clone(), window, cx)
        } else {
            picker_preview::editor_preview(delegate.project.clone(), window, cx)
        };
        let reopenable = delegate.trace.is_none() && !delegate.kind.popup();
        let owner = delegate.project.clone();
        let guarded = delegate.navigation.is_some() && delegate.trace.is_none();
        let picker = cx.new(|cx| {
            Picker::list_with_preview(delegate, preview, window, cx)
                .when(quick_definition, |picker| {
                    picker.preview_minimums(
                        gpui::size(rems(18.), rems(11.)),
                        gpui::size(rems(22.), rems(8.)),
                    )
                })
                .reopenable(reopenable, cx)
        });
        let subscription = cx.subscribe_in(
            &picker,
            window,
            |_, picker, _: &DismissEvent, window, cx| {
                // The picker is a child of this modal. Hand off focus only after
                // the parent has notified the workspace that it is closing.
                cx.emit(DismissEvent);
                if let Some((owner, title, results)) =
                    picker.update(cx, |picker, _| picker.delegate.pending_pin.take())
                    && let Some(workspace) = owner.upgrade()
                {
                    editor::semantic_results::pin(&workspace, title, results, window, cx);
                }
            },
        );
        let mut subscriptions = vec![subscription];
        if guarded {
            let check = |this: &Self, cx: &mut Context<Self>| {
                if !this.picker.read(cx).delegate.current(cx) {
                    this.picker.update(cx, |picker, cx| {
                        let delegate = &mut picker.delegate;
                        delegate.filter_sequence += 1;
                        delegate.pending_pin = None;
                        delegate.all_matches.clear();
                        delegate.matches.clear();
                        delegate.entries.clear();
                        delegate.candidates = Arc::default();
                        picker.retire(cx);
                    });
                }
            };
            let delegate = &picker.read(cx).delegate;
            let source = delegate
                .navigation
                .as_ref()
                .and_then(|results| owner.read(cx).get_open_buffer(results.source_path(), cx));
            let buffers = delegate
                .all_matches
                .iter()
                .map(|item| item.buffer.clone())
                .chain(source)
                .collect::<collections::HashSet<_>>();
            if delegate.kind.popup()
                && let Some(editor) = delegate.editor.upgrade()
            {
                subscriptions.push(cx.subscribe(&editor, move |this, _, event, cx| {
                    if matches!(event, editor::EditorEvent::SelectionsChanged { .. }) {
                        check(this, cx);
                    }
                }));
            }
            for buffer in buffers {
                subscriptions.push(cx.subscribe(
                    &buffer,
                    move |this, _, event: &language::BufferEvent, cx| {
                        if matches!(
                            event,
                            language::BufferEvent::Edited { .. }
                                | language::BufferEvent::LanguageChanged(_)
                                | language::BufferEvent::Reloaded
                                | language::BufferEvent::FileHandleChanged
                        ) {
                            check(this, cx);
                        }
                    },
                ));
            }
            subscriptions.push(
                cx.subscribe(&owner, move |this, _, _: &project::Event, cx| {
                    check(this, cx)
                }),
            );
            subscriptions.push(cx.observe(&owner, move |this, _, cx| check(this, cx)));
            subscriptions.push(
                cx.observe_global::<settings::SettingsStore>(move |this, cx| check(this, cx)),
            );
            if let Some(trust) = project::trusted_worktrees::TrustedWorktrees::try_get_global(cx) {
                subscriptions.push(cx.subscribe(
                    &trust,
                    move |this, _, _: &project::trusted_worktrees::TrustedWorktreesEvent, cx| {
                        check(this, cx)
                    },
                ));
            }
        }
        Self {
            picker,
            _subscriptions: subscriptions,
        }
    }
}

impl ModalView for LspLocationsPicker {
    fn on_before_dismiss(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> workspace::DismissDecision {
        self.picker
            .update(cx, |picker, cx| picker.on_before_dismiss(window, cx))
    }
}

impl EventEmitter<DismissEvent> for LspLocationsPicker {}

impl Focusable for LspLocationsPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for LspLocationsPicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .debug_selector(|| "lsp-locations-picker".into())
            .key_context("LspLocationsPicker")
            .on_action(cx.listener(|this, _: &CycleNavigationScope, window, cx| {
                this.picker
                    .update(cx, |picker, cx| picker.delegate.change_scope(window, cx));
            }))
            .on_action(cx.listener(|this, _: &PinNavigationResults, _, cx| {
                this.picker.update(cx, |picker, cx| picker.delegate.pin(cx));
            }))
            .child(self.picker.clone())
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum LocationSource {
    File(ProjectPath),
    Class(SharedString),
}

impl LocationSource {
    fn label(&self) -> &str {
        match self {
            Self::File(path) => path.path.as_unix_str(),
            Self::Class(title) => title.as_str(),
        }
    }
}

struct LocationMatch {
    source: LocationSource,
    buffer: Entity<Buffer>,
    anchor_range: Range<Anchor>,
    range: Range<usize>,
    display_text: String,
    syntax_highlights: Vec<(Range<usize>, HighlightId)>,
    match_range: Range<usize>,
    line_number: u32,
}

/// A row in the grouped display list: a non-selectable file header, a match, or
/// a separator between file groups. `selected_index` indexes into this list.
enum Entry {
    Header(LocationSource),
    Match(usize),
    Separator,
}

impl LocationMatch {
    fn location(&self) -> Location {
        Location {
            buffer: self.buffer.clone(),
            range: self.anchor_range.clone(),
        }
    }
}

struct LspLocationsDelegate {
    kind: LspPickerKind,
    popup_source: Option<(Entity<Buffer>, Anchor)>,
    navigation: Option<NavigationResults>,
    scope: NavigationScope,
    requested_split: bool,
    filter_sequence: u64,
    filtering: bool,
    pending_pin: Option<(WeakEntity<Workspace>, SharedString, NavigationResults)>,
    trace: Option<symbol_trace::Trace>,
    project: Entity<Project>,
    editor: WeakEntity<Editor>,
    origin: Option<NavigationEntry>,
    all_matches: Vec<LocationMatch>,
    candidates: Arc<[StringMatchCandidate]>,
    matches: Vec<usize>,
    entries: Vec<Entry>,
    selected_index: usize,
    max_line_number: u32,
}

impl LspLocationsDelegate {
    fn new(
        kind: LspPickerKind,
        all_matches: Vec<LocationMatch>,
        project: Entity<Project>,
        editor: WeakEntity<Editor>,
        origin: Option<NavigationEntry>,
    ) -> Self {
        // Match against the line text and the file path, mirroring the fuzzy
        // matching every other Zed picker uses.
        let candidates = all_matches
            .iter()
            .enumerate()
            .map(|(index, location_match)| {
                StringMatchCandidate::new(
                    index,
                    &format!(
                        "{} {}",
                        location_match.display_text,
                        location_match.source.label()
                    ),
                )
            })
            .collect();
        let matches = (0..all_matches.len()).collect();
        let mut this = Self {
            kind,
            popup_source: None,
            navigation: None,
            scope: NavigationScope::Project,
            requested_split: false,
            filter_sequence: 0,
            filtering: false,
            pending_pin: None,
            trace: None,
            project,
            editor,
            origin,
            all_matches,
            candidates,
            matches,
            entries: Vec::new(),
            selected_index: 0,
            max_line_number: 0,
        };
        this.rebuild_entries();
        this
    }

    fn current(&self, cx: &App) -> bool {
        self.trace_current(cx)
            && (!self.kind.popup()
                || self.editor.upgrade().is_some_and(|editor| {
                    let editor = editor.read(cx);
                    editor.lsp_data_enabled()
                        && self.popup_source.as_ref().is_some_and(|source| {
                            symbol_trace::cursor(editor, cx).as_ref() == Some(source)
                        })
                }))
    }

    fn change_scope(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if self.kind == LspPickerKind::FindUsagesInFile
            || !self
                .navigation
                .as_ref()
                .is_some_and(NavigationResults::can_pin)
            || !self.current(cx)
        {
            return;
        }
        self.scope = next_scope(self.scope);
        self.rebuild_entries();
        cx.defer_in(window, |picker, window, cx| picker.refresh(window, cx));
        cx.notify();
    }

    fn pin(&mut self, cx: &mut Context<Picker<Self>>) {
        if !editor::semantic_results::available(cx) || self.filtering || !self.current(cx) {
            return;
        }
        let Some(results) = self.navigation.as_ref() else {
            return;
        };
        let Some(workspace) = self
            .editor
            .upgrade()
            .and_then(|editor| editor.read(cx).workspace())
        else {
            return;
        };
        let targets = self.entries.iter().filter_map(|entry| {
            let Entry::Match(index) = entry else {
                return None;
            };
            self.all_matches.get(*index).map(LocationMatch::location)
        });
        let Some(selected) = results.select(targets, cx) else {
            return;
        };
        if selected.checked(cx).is_none_or(|items| items.is_empty()) {
            return;
        }
        let title = if self.trace.is_some() {
            ui::t("Trace Symbol Origins")
        } else {
            self.kind.title()
        };
        let title = selected
            .source_path()
            .path
            .file_name()
            .map(|file| format!("{title} · {file}"))
            .unwrap_or_else(|| title.to_owned());
        self.pending_pin = Some((workspace.downgrade(), title.into(), selected));
        cx.emit(DismissEvent);
    }

    /// Rebuilds the grouped [`Self::entries`] from the filtered [`Self::matches`]:
    /// one header per file, its matches, and a separator before every group
    /// after the first. Selection snaps to the first selectable row.
    fn rebuild_entries(&mut self) {
        let mut entries = Vec::with_capacity(self.matches.len());
        let mut last_source: Option<&LocationSource> = None;
        let mut max_line_number = 0;
        for &match_index in &self.matches {
            let Some(location_match) = self.all_matches.get(match_index) else {
                continue;
            };
            if let Some(results) = &self.navigation
                && let LocationSource::File(path) = &location_match.source
            {
                let origin = results.source_path();
                match self.scope {
                    NavigationScope::File if origin != path => continue,
                    NavigationScope::Worktree if origin.worktree_id != path.worktree_id => {
                        continue;
                    }
                    _ => {}
                }
            }
            if last_source != Some(&location_match.source) {
                if last_source.is_some() {
                    entries.push(Entry::Separator);
                }
                entries.push(Entry::Header(location_match.source.clone()));
                last_source = Some(&location_match.source);
            }
            max_line_number = max_line_number.max(location_match.line_number);
            entries.push(Entry::Match(match_index));
        }
        self.entries = entries;
        self.max_line_number = max_line_number;
        self.selected_index = self.first_selectable_index().unwrap_or(0);
    }

    fn first_selectable_index(&self) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| matches!(entry, Entry::Match(_)))
    }

    fn selected_location_match(&self) -> Option<&LocationMatch> {
        match self.entries.get(self.selected_index)? {
            Entry::Match(match_index) => self.all_matches.get(*match_index),
            Entry::Header(_) | Entry::Separator => None,
        }
    }

    fn open_selected(&mut self, split: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let split = split || self.requested_split;
        if self.filtering {
            return;
        }
        if !self.current(cx) {
            cx.emit(DismissEvent);
            return;
        }
        let Some(location_match) = self.selected_location_match() else {
            return;
        };
        if let Some(trace) = &self.trace {
            trace.open(self.editor.clone(), location_match, split, window, cx);
            cx.emit(DismissEvent);
            return;
        }
        let location = Location {
            buffer: location_match.buffer.clone(),
            range: location_match.anchor_range.clone(),
        };
        let Some(editor) = self.editor.upgrade() else {
            return;
        };
        editor
            .update(cx, |editor, cx| {
                if let Some(results) = &self.navigation {
                    editor.open_semantic_location_from(
                        location,
                        results.clone(),
                        self.origin.take(),
                        split,
                        window,
                        cx,
                    )
                } else if let Some(origin) = self.origin.take() {
                    editor.navigate_to_hover_links(
                        None,
                        vec![HoverLink::Text(LocationLink {
                            origin: None,
                            target: location,
                        })],
                        Some(origin),
                        split,
                        window,
                        cx,
                    )
                } else {
                    editor.open_location(location, split, window, cx)
                }
            })
            .detach_and_log_err(cx);
        cx.emit(DismissEvent);
    }
}

fn build_location_matches(locations: &[Location], cx: &App) -> Vec<LocationMatch> {
    build_location_matches_with_attachment(locations, None, cx)
}

fn build_location_matches_with_attachment(
    locations: &[Location],
    attachment: Option<SharedString>,
    cx: &App,
) -> Vec<LocationMatch> {
    use gpui::EntityId;
    let mut snapshots: HashMap<EntityId, language::BufferSnapshot> = HashMap::default();
    let mut matches = Vec::with_capacity(locations.len());

    for location in locations {
        let snapshot = snapshots
            .entry(location.buffer.entity_id())
            .or_insert_with(|| location.buffer.read(cx).snapshot());

        let source = match snapshot.file() {
            Some(file) => LocationSource::File(ProjectPath {
                worktree_id: file.worktree_id(cx),
                path: file.path().clone(),
            }),
            None => {
                let Some(title) = &attachment else { continue };
                LocationSource::Class(title.clone())
            }
        };

        let start_offset: usize = snapshot.summary_for_anchor(&location.range.start);
        let end_offset: usize = snapshot.summary_for_anchor(&location.range.end);
        let row = snapshot.offset_to_point(start_offset).row;
        let line_start = snapshot.point_to_offset(Point::new(row, 0));
        let line_end = snapshot.point_to_offset(Point::new(row, snapshot.line_len(row)));
        let full_line: String = snapshot.text_for_range(line_start..line_end).collect();

        // The row shows the line with leading indentation trimmed. Offsets below
        // are relative to that displayed text.
        let display_text = full_line.trim_start().to_string();
        let visible_start = line_end.saturating_sub(display_text.len());
        let visible_end = line_end;

        // Precompute syntax highlights for the displayed text so rendering a row
        // never re-snapshots the buffer or re-runs highlighting.
        let mut syntax_highlights = Vec::new();
        let mut offset = 0;
        for chunk in snapshot.chunks(
            visible_start..visible_end,
            LanguageAwareStyling {
                tree_sitter: true,
                diagnostics: false,
            },
        ) {
            let chunk_len = chunk.text.len();
            if let Some(id) = chunk.syntax_highlight_id {
                syntax_highlights.push((offset..offset + chunk_len, id));
            }
            offset += chunk_len;
        }

        // The match span, clamped into the displayed text. `clamp` bounds each
        // endpoint to the line; `min`/`max` then keep the range well-ordered even
        // for a malformed/inverted LSP range (clamping alone preserves bounds but
        // not `start <= end`).
        let clamped_start = start_offset.clamp(visible_start, visible_end) - visible_start;
        let clamped_end = end_offset.clamp(visible_start, visible_end) - visible_start;
        let match_range = clamped_start.min(clamped_end)..clamped_start.max(clamped_end);

        matches.push(LocationMatch {
            source,
            buffer: location.buffer.clone(),
            anchor_range: location.range.clone(),
            range: start_offset..end_offset,
            display_text,
            syntax_highlights,
            match_range,
            line_number: row + 1,
        });
    }

    // Group by file and order by position so the grouped display list is stable,
    // then drop exact-duplicate ranges a server may report more than once.
    matches.sort_by(|a, b| {
        a.source
            .cmp(&b.source)
            .then(a.range.start.cmp(&b.range.start))
            .then(a.range.end.cmp(&b.range.end))
    });
    matches.dedup_by(|a, b| a.source == b.source && a.range == b.range);
    matches
}

impl PickerDelegate for LspLocationsDelegate {
    type ListItem = AnyElement;

    fn name() -> &'static str {
        "lsp locations picker"
    }

    fn show_preview_on_open(&self) -> bool {
        self.kind == LspPickerKind::QuickDefinition
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> std::sync::Arc<str> {
        if self.trace.is_some() {
            return ui::t("Filter symbol origins…").into();
        }
        self.kind.placeholder().into()
    }

    fn render_header(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        if !self.current(cx) {
            return None;
        }
        let header = self.trace.as_ref().map(|trace| trace.header(cx));
        let Some(results) = self.navigation.as_ref() else {
            return header;
        };
        let count = self
            .entries
            .iter()
            .filter(|entry| matches!(entry, Entry::Match(_)))
            .count();
        let pin = ui::t("Show in Find Window");
        let omitted = results.omitted();
        let actions = h_flex()
            .w_full()
            .px_2()
            .py_1()
            .gap_1()
            .min_w_0()
            .child(
                div().flex_1().min_w_0().child(
                    Label::new(format!("{}  {count}", self.kind.title()))
                        .size(LabelSize::Small)
                        .truncate(),
                ),
            )
            .when(omitted > 0, |bar| {
                bar.child(
                    Icon::new(IconName::Warning)
                        .color(Color::Warning)
                        .size(IconSize::Small),
                )
                .child(
                    Label::new(ui::t("Partial results"))
                        .color(Color::Warning)
                        .size(LabelSize::Small),
                )
            })
            .when(self.kind == LspPickerKind::FindUsagesInFile, |bar| {
                bar.child(
                    Label::new(scope_label(self.scope))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .when(
                self.kind != LspPickerKind::FindUsagesInFile && results.can_pin(),
                |bar| {
                    bar.child(
                        Button::new("navigation-scope", scope_label(self.scope))
                            .label_size(LabelSize::Small)
                            .tooltip(|_, cx| {
                                Tooltip::for_action(
                                    ui::t("Change Scope"),
                                    &CycleNavigationScope,
                                    cx,
                                )
                            })
                            .on_click(cx.listener(|picker, _, window, cx| {
                                picker.delegate.change_scope(window, cx)
                            })),
                    )
                },
            )
            .when(
                results.can_pin() && editor::semantic_results::available(cx),
                |bar| {
                    bar.child(
                        IconButton::toolbar("pin-navigation-results", IconName::Pin, pin)
                            .disabled(count == 0 || self.filtering)
                            .tooltip(move |_, cx| {
                                Tooltip::for_action(pin, &PinNavigationResults, cx)
                            })
                            .on_click(cx.listener(|picker, _, _, cx| picker.delegate.pin(cx))),
                    )
                },
            );
        Some(
            v_flex()
                .w_full()
                .children(header)
                .child(actions)
                .into_any_element(),
        )
    }

    fn match_count(&self) -> usize {
        self.entries.len()
    }

    fn can_select(&self, ix: usize, _window: &mut Window, _cx: &mut Context<Picker<Self>>) -> bool {
        !self.filtering && matches!(self.entries.get(ix), Some(Entry::Match(_)))
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn select_on_hover(&self) -> bool {
        false
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) {
        self.selected_index = ix;
    }

    fn update_matches(
        &mut self,
        query: String,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.filter_sequence += 1;
        self.filtering = true;
        let revision = self.filter_sequence;
        let query = query.trim().to_owned();
        let candidates = self.candidates.clone();
        cx.spawn(async move |picker, cx| {
            let matches = if query.is_empty() {
                (0..candidates.len()).collect()
            } else {
                let string_matches = fuzzy::match_strings(
                    &candidates,
                    &query,
                    false,
                    true,
                    candidates.len(),
                    &Default::default(),
                    cx.background_executor().clone(),
                )
                .await;
                let mut indices = string_matches
                    .into_iter()
                    .map(|string_match| string_match.candidate_id)
                    .collect::<Vec<_>>();
                // Restore the file-grouped, positional order (fuzzy returns by score).
                indices.sort_unstable();
                indices
            };
            picker
                .update(cx, |picker, cx| {
                    let delegate = &mut picker.delegate;
                    if delegate.filter_sequence == revision {
                        delegate.filtering = false;
                        delegate.matches = matches;
                        delegate.rebuild_entries();
                        cx.notify();
                    }
                })
                .log_err();
        })
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.open_selected(secondary, window, cx);
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }

    fn try_get_preview_data_for_match(&self, cx: &App) -> Option<picker::PreviewUpdate> {
        if self.filtering || !self.current(cx) {
            return None;
        }
        let location_match = self.selected_location_match()?;
        Some(picker::PreviewUpdate::from_buffer(
            location_match.buffer.clone(),
            picker::MatchLocation {
                anchor_range: location_match.anchor_range.clone(),
                range: location_match.range.clone(),
            },
        ))
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        if !self.current(cx) {
            return None;
        }
        match self.entries.get(ix)? {
            Entry::Separator => Some(
                div()
                    .py(DynamicSpacing::Base04.rems(cx))
                    .child(Divider::horizontal())
                    .into_any_element(),
            ),
            Entry::Header(LocationSource::Class(title)) => Some(
                h_flex()
                    .px_2()
                    .py_1()
                    .min_w_0()
                    .gap_1p5()
                    .child(
                        Icon::new(IconName::Lock)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(title.clone())
                            .size(LabelSize::Small)
                            .truncate_middle(),
                    )
                    .into_any_element(),
            ),
            Entry::Header(LocationSource::File(path)) => {
                let path_style = self.project.read(cx).path_style(cx);
                let file_name = path
                    .path
                    .file_name()
                    .map(|name| name.to_string())
                    .unwrap_or_default();
                let project = self.project.read(cx);
                let parent = path
                    .path
                    .parent()
                    .map(|parent| parent.display(path_style))
                    .unwrap_or_default();
                let directory = if project.visible_worktrees(cx).nth(1).is_some()
                    && let Some(root) = project.worktree_for_id(path.worktree_id, cx)
                {
                    let root = root.read(cx);
                    let duplicate = project.visible_worktrees(cx).any(|other| {
                        let other = other.read(cx);
                        other.id() != root.id() && other.root_name() == root.root_name()
                    });
                    let name = if duplicate {
                        root.abs_path().display().to_string()
                    } else {
                        root.root_name_str().to_owned()
                    };
                    SharedString::from(if parent.is_empty() {
                        name
                    } else {
                        format!("{name} · {parent}")
                    })
                } else {
                    SharedString::new(parent)
                };
                let file_icon = ItemSettings::get_global(cx)
                    .file_icons
                    .then(|| FileIcons::get_icon(path.path.as_std_path(), cx))
                    .flatten()
                    .map(|icon| {
                        Icon::from_path(icon)
                            .color(Color::Muted)
                            .size(IconSize::Small)
                    });
                Some(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .px(DynamicSpacing::Base06.rems(cx))
                        .py_1()
                        .gap_1p5()
                        .children(file_icon)
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(
                                    Label::new(file_name)
                                        .size(LabelSize::Small)
                                        .truncate_middle(),
                                )
                                .when(!directory.is_empty(), |this| {
                                    this.child(
                                        Label::new(directory)
                                            .size(LabelSize::Small)
                                            .color(Color::Muted)
                                            .truncate_start(),
                                    )
                                }),
                        )
                        .into_any_element(),
                )
            }
            Entry::Match(match_index) => {
                let location_match = self.all_matches.get(*match_index)?;
                let origin = self
                    .trace
                    .as_ref()
                    .and_then(|trace| trace.labels.get(*match_index));
                Some(
                    ListItem::new(ix)
                        .aria_role(gpui::Role::ListBoxOption)
                        .aria_label(format!(
                            "{}:{} {:.180}",
                            location_match.source.label(),
                            location_match.line_number,
                            location_match.display_text
                        ))
                        .when(selected, |item| item.aria_active_descendant())
                        .spacing(ListItemSpacing::Sparse)
                        .inset(true)
                        .toggle_state(selected)
                        .child(
                            h_flex()
                                .debug_selector(move || format!("lsp-location-{ix}"))
                                .w_full()
                                .min_w_0()
                                .gap_2p5()
                                .text_sm()
                                .when_some(origin, |row, origin| {
                                    row.child(
                                        Label::new(origin.clone())
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    )
                                })
                                .child(
                                    h_flex()
                                        .w(rems(
                                            (self.max_line_number.max(1).ilog10() + 1) as f32 * 0.5,
                                        ))
                                        .justify_end()
                                        .child(
                                            Label::new(location_match.line_number.to_string())
                                                .color(Color::Custom(
                                                    cx.theme().colors().text_muted.opacity(0.5),
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .child(render_matched_line(location_match, cx)),
                                ),
                        )
                        .into_any_element(),
                )
            }
        }
    }
}

/// Renders the precomputed displayed line, resolving the stored syntax highlight
/// ids against the current theme and overlaying the match with a highlighted
/// background and bold weight.
fn render_matched_line(location_match: &LocationMatch, cx: &App) -> StyledText {
    render_source_match(
        location_match.display_text.clone().into(),
        location_match.match_range.clone(),
        &location_match.syntax_highlights,
        cx,
    )
}

fn render_source_match(
    text: SharedString,
    range: Range<usize>,
    syntax: &[(Range<usize>, HighlightId)],
    cx: &App,
) -> StyledText {
    let settings = ThemeSettings::get_global(cx);
    let text_style = TextStyle {
        color: cx.theme().colors().text,
        font_family: settings.buffer_font.family.clone(),
        font_features: settings.buffer_font.features.clone(),
        font_fallbacks: settings.buffer_font.fallbacks.clone(),
        font_size: settings.buffer_font_size(cx).into(),
        font_weight: settings.buffer_font.weight,
        line_height: relative(1.),
        ..Default::default()
    };

    let syntax_theme = cx.theme().syntax();
    let syntax_highlights = syntax
        .iter()
        .filter_map(|(range, id)| Some((range.clone(), syntax_theme.get(*id).copied()?)))
        .collect::<Vec<_>>();

    let match_style = HighlightStyle {
        background_color: Some(cx.theme().colors().search_match_background),
        font_weight: Some(gpui::FontWeight::BOLD),
        ..Default::default()
    };
    let match_highlight = (range, match_style);

    let highlights = gpui::combine_highlights(syntax_highlights, [match_highlight]);
    StyledText::new(text).with_default_highlights(&text_style, highlights)
}

#[cfg(test)]
mod tests {
    use super::*;
    use editor::test::editor_lsp_test_context::EditorLspTestContext;
    use gpui::{Modifiers, TestAppContext};
    use indoc::indoc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::{sync::Mutex, time::Duration};
    use text::OffsetRangeExt as _;
    use workspace::Item as _;

    async fn rust_cx(
        capabilities: lsp::ServerCapabilities,
        cx: &mut TestAppContext,
    ) -> EditorLspTestContext {
        EditorLspTestContext::new_rust(capabilities, cx).await
    }

    fn open(cx: &mut EditorLspTestContext, kind: LspPickerKind) {
        let editor = cx.editor.clone();
        let workspace = cx.workspace.clone();
        cx.update(|window, cx| {
            workspace.update(cx, |workspace, cx| {
                LspLocationsPicker::open(kind, editor, workspace, window, cx);
            });
        });
        cx.run_until_parked();
    }

    fn active_picker(cx: &mut EditorLspTestContext) -> Option<Entity<LspLocationsPicker>> {
        let workspace = cx.workspace.clone();
        cx.update(|_window, cx| workspace.read(cx).active_modal::<LspLocationsPicker>(cx))
    }

    fn references(uri: lsp::Uri, ranges: &[(u32, u32, u32)]) -> Vec<lsp::Location> {
        ranges
            .iter()
            .map(|&(row, start, end)| lsp::Location {
                uri: uri.clone(),
                range: lsp::Range::new(
                    lsp::Position::new(row, start),
                    lsp::Position::new(row, end),
                ),
            })
            .collect()
    }

    const SOURCE: &str = indoc! {r#"
        fn main() {
            let aˇbc = 123;
            let xyz = abc;
        }
    "#};

    fn dispatch(cx: &mut EditorLspTestContext, name: &str) {
        cx.update(|window, cx| {
            let action = cx
                .build_action(name, None)
                .expect("registered navigation action");
            window.dispatch_action(action, cx);
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn spring_setup_late_jar_choice_keeps_the_other_windows_binding(cx: &mut TestAppContext) {
        cx.update(crate::init);
        let mut cx = rust_cx(Default::default(), cx).await;
        let workspace = cx.workspace.clone();
        let fs = cx.update(|_, cx| workspace.read(cx).project().read(cx).fs().clone());
        let late = std::path::Path::new(util::path!("/tools/late.jar"));
        let current = util::path!("/tools/current.jar");
        fs.create_dir(late.parent().expect("installation directory"))
            .await
            .expect("create directory");
        fs.as_fake().insert_file(late, Vec::new()).await;
        dispatch(&mut cx, "spring::SelectSpringLanguageServer");
        cx.update(|_, cx| {
            settings::update_settings_file_with_completion(fs.clone(), cx, move |settings, _| {
                let entry = settings
                    .project
                    .lsp
                    .0
                    .entry("spring-boot".into())
                    .or_default();
                let config = entry.settings.get_or_insert_with(Default::default);
                config["server_jar"] = current.into();
                config["keep"] = true.into();
            })
        })
        .await
        .expect("settings acknowledgement")
        .expect("second window saved");
        cx.simulate_path_prompt_response(|_| Some(vec![late.to_owned()]));
        cx.run_until_parked();
        let check = |text: &str, expected: &str| {
            use settings::RootUserSettings as _;
            let saved =
                settings::SettingsContent::parse_json_with_comments(text).expect("settings");
            let binding = saved
                .project
                .lsp
                .0
                .get("spring-boot")
                .and_then(|server| server.settings.as_ref())
                .expect("server settings");
            assert_eq!(binding["server_jar"], expected);
            assert_eq!(binding["keep"], true);
        };
        let saved = settings::SettingsStore::load_settings(&fs)
            .await
            .expect("saved settings");
        check(&saved, current);
        cx.update(|_, cx| {
            cx.update_global::<settings::SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(&saved, cx)
                    .result()
                    .expect("reload");
            });
        });
        dispatch(&mut cx, "spring::SelectSpringLanguageServer");
        cx.simulate_path_prompt_response(|_| Some(vec![late.to_owned()]));
        cx.run_until_parked();
        let retried = settings::SettingsStore::load_settings(&fs)
            .await
            .expect("saved retry");
        check(&retried, late.to_str().expect("jar path"));
    }

    async fn popup_fixture(cx: &mut TestAppContext) -> EditorLspTestContext {
        cx.update(crate::init);
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                definition_provider: Some(lsp::OneOf::Left(true)),
                references_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        cx.set_state(SOURCE);
        cx
    }

    fn provide_single_result(cx: &mut EditorLspTestContext) {
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(async move |params, _| {
                let uri = params.text_document_position_params.text_document.uri;
                Ok(Some(lsp::GotoDefinitionResponse::Array(references(
                    uri,
                    &[(2, 14, 17)],
                ))))
            });
        cx.lsp
            .set_request_handler::<lsp::request::References, _, _>(async move |params, _| {
                let uri = params.text_document_position.text_document.uri;
                Ok(Some(references(uri, &[(2, 14, 17)])))
            });
    }

    #[gpui::test]
    async fn navigation_popup_commands_keep_single_results_until_confirmed(
        cx: &mut TestAppContext,
    ) {
        let mut cx = popup_fixture(cx).await;
        provide_single_result(&mut cx);
        for name in [
            "editor::QuickDefinition",
            "editor::ShowUsages",
            "editor::FindUsagesInFile",
        ] {
            dispatch(&mut cx, name);
            let modal = active_picker(&mut cx).expect("one result must still open the picker");
            cx.update(|_, cx| {
                let picker = modal.read(cx).picker.read(cx);
                assert_eq!(picker.delegate.all_matches.len(), 1);
                assert!(picker.delegate.try_get_preview_data_for_match(cx).is_some());
                assert_eq!(
                    picker.delegate.show_preview_on_open(),
                    name == "editor::QuickDefinition"
                );
            });
            cx.assert_editor_state(SOURCE);
            dispatch(&mut cx, "menu::Cancel");
            assert!(active_picker(&mut cx).is_none());
            cx.assert_editor_state(SOURCE);
        }
        dispatch(&mut cx, "editor::QuickDefinition");
        dispatch(&mut cx, "menu::Confirm");
        assert!(active_picker(&mut cx).is_none());
        cx.assert_editor_state(indoc! {r#"
            fn main() {
                let abc = 123;
                let xyz = «abcˇ»;
            }
        "#});
    }

    #[derive(Default)]
    pub(super) struct Pins(pub Vec<NavigationResults>);
    impl gpui::Global for Pins {}

    pub(super) fn install_pins(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(editor::semantic_results::OpenSemanticResults(
                |workspace, title, results, window, cx| {
                    assert!(!title.is_empty());
                    assert!(results.belongs_to(workspace.project()));
                    assert!(
                        !workspace.has_active_modal(window, cx),
                        "pinning left the old modal focused"
                    );
                    cx.default_global::<Pins>().0.push(results);
                },
            ));
        });
    }

    #[gpui::test]
    async fn navigation_popup_default_shortcuts_keep_the_source_editor_until_enter(
        cx: &mut TestAppContext,
    ) {
        let mut cx = popup_fixture(cx).await;
        let (asset, keys) = if cfg!(target_os = "macos") {
            (
                "keymaps/default-macos.json",
                ["cmd-y", "cmd-alt-f7", "cmd-f7"],
            )
        } else {
            let asset = if cfg!(target_os = "windows") {
                "keymaps/default-windows.json"
            } else {
                "keymaps/default-linux.json"
            };
            (asset, ["ctrl-shift-i", "ctrl-alt-f7", "ctrl-f7"])
        };
        cx.update(|_, cx| {
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(asset, cx)
                .expect("default keymap");
            cx.bind_keys(bindings);
        });
        provide_single_result(&mut cx);
        cx.simulate_accessibility_activation();
        cx.simulate_resize(gpui::size(px(420.), px(480.)));
        for (key, expected) in keys.into_iter().zip([
            LspPickerKind::QuickDefinition,
            LspPickerKind::ShowUsages,
            LspPickerKind::FindUsagesInFile,
        ]) {
            cx.simulate_keystrokes(key);
            cx.run_until_parked();
            let modal = active_picker(&mut cx).expect("keyboard navigation popup");
            let bounds = cx
                .debug_bounds("lsp-locations-picker")
                .expect("popup bounds");
            let row = cx.debug_bounds("lsp-location-1").expect("first location");
            assert!(bounds.contains(&row.center()));
            if expected == LspPickerKind::QuickDefinition {
                assert!(bounds.size.width >= px(378.) && bounds.size.width <= px(420.));
                assert!(bounds.left() >= px(0.) && bounds.right() <= px(420.));
                assert!(bounds.top() >= px(0.) && bounds.bottom() <= px(480.));
            }
            cx.update(|window, cx| {
                assert_eq!(modal.read(cx).picker.read(cx).delegate.kind, expected);
                assert!(modal.focus_handle(cx).is_focused(window));
                let tree = window.debug_a11y_tree_json().expect("accessibility tree");
                assert!(tree.contains("ListBoxOption"));
                assert!(tree.contains("file.rs:3"));
            });
            cx.assert_editor_state(SOURCE);
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            assert!(active_picker(&mut cx).is_none());
            cx.assert_editor_state(SOURCE);
        }
        cx.simulate_keystrokes(keys[2]);
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.assert_editor_state(indoc! {r#"
            fn main() {
                let abc = 123;
                let xyz = «abcˇ»;
            }
        "#});
    }

    #[gpui::test]
    async fn navigation_popup_revocation_clears_rows_and_disables_pinning(cx: &mut TestAppContext) {
        install_pins(cx);
        let mut cx = popup_fixture(cx).await;
        provide_single_result(&mut cx);
        cx.dispatch_action(FindUsagesInFile);
        cx.run_until_parked();
        let modal = active_picker(&mut cx).expect("authorized preview");
        cx.update(|_, cx| {
            cx.update_global::<settings::SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(r#"{"private_files":["**/file.rs"]}"#, cx)
                    .expect("private path policy");
            });
        });
        cx.run_until_parked();
        assert!(active_picker(&mut cx).is_none());
        cx.update(|_, cx| {
            modal.read(cx).picker.clone().update(cx, |picker, cx| {
                assert!(picker.delegate.all_matches.is_empty());
                assert!(picker.delegate.try_get_preview_data_for_match(cx).is_none());
                picker.delegate.pin(cx);
                assert!(picker.delegate.pending_pin.is_none());
            });
            assert!(cx.default_global::<Pins>().0.is_empty());
        });
        cx.assert_editor_state(SOURCE);
    }

    #[gpui::test]
    async fn navigation_popup_empty_definition_never_queries_usages(cx: &mut TestAppContext) {
        let mut cx = popup_fixture(cx).await;
        cx.update(|_, cx| {
            cx.update_global::<settings::SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.lsp_results_location = Some(OpenResultsIn::MultiBuffer);
                    settings.editor.go_to_definition_fallback =
                        Some(GoToDefinitionFallback::FindAllReferences);
                });
            });
        });
        let definitions = Arc::new(AtomicUsize::new(0));
        let usages = Arc::new(AtomicUsize::new(0));
        let requests = definitions.clone();
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(move |_, _| {
                requests.fetch_add(1, Ordering::SeqCst);
                async { Ok(None) }
            });
        let requests = usages.clone();
        cx.lsp
            .set_request_handler::<lsp::request::References, _, _>(move |params, _| {
                requests.fetch_add(1, Ordering::SeqCst);
                async move {
                    Ok(Some(references(
                        params.text_document_position.text_document.uri,
                        &[(2, 14, 17)],
                    )))
                }
            });
        cx.dispatch_action(QuickDefinition);
        cx.run_until_parked();
        assert_eq!(definitions.load(Ordering::SeqCst), 1);
        assert_eq!(usages.load(Ordering::SeqCst), 0);
        assert!(active_picker(&mut cx).is_none());
        cx.assert_editor_state(SOURCE);

        open(&mut cx, LspPickerKind::Definition);
        assert_eq!(definitions.load(Ordering::SeqCst), 2);
        assert_eq!(usages.load(Ordering::SeqCst), 1);
        assert!(active_picker(&mut cx).is_none());
        cx.assert_editor_state(indoc! {r#"
            fn main() {
                let abc = 123;
                let xyz = «abcˇ»;
            }
        "#});
    }

    #[gpui::test]
    async fn navigation_popup_file_usages_never_open_or_pin_a_same_named_sibling(
        cx: &mut TestAppContext,
    ) {
        install_pins(cx);
        let mut cx = popup_fixture(cx).await;
        let project = cx.update_workspace(|workspace, _, _| workspace.project().clone());
        let fs = cx.update(|_, cx| project.read(cx).fs().as_fake());
        let source = cx.buffer_lsp_url.to_file_path().expect("source path");
        let sibling =
            EditorLspTestContext::root_path().join(source.file_name().expect("file name"));
        assert_ne!(source, sibling);
        fs.insert_file(&sibling, b"abc".to_vec()).await;
        cx.run_until_parked();
        let sibling = lsp::Uri::from_file_path(sibling).expect("sibling URI");
        let opened = Arc::new(AtomicUsize::new(0));
        let _subscription = project.update(&mut **cx, |project, cx| {
            let opened = opened.clone();
            cx.subscribe(project.buffer_store(), move |_, _, event, _| {
                if matches!(
                    event,
                    project::buffer_store::BufferStoreEvent::BufferAdded(_)
                ) {
                    opened.fetch_add(1, Ordering::SeqCst);
                }
            })
        });
        cx.lsp
            .set_request_handler::<lsp::request::References, _, _>(move |params, _| {
                let mut hits = references(sibling.clone(), &[(0, 0, 3)]);
                hits.extend(references(
                    params.text_document_position.text_document.uri,
                    &[(2, 14, 17), (2, 14, 17)],
                ));
                async move { Ok(Some(hits)) }
            });
        cx.dispatch_action(FindUsagesInFile);
        cx.run_until_parked();
        let modal = active_picker(&mut cx).expect("document usages");
        cx.dispatch_action(CycleNavigationScope);
        cx.run_until_parked();
        cx.update(|_, cx| {
            let delegate = &modal.read(cx).picker.read(cx).delegate;
            assert_eq!(delegate.scope, NavigationScope::File);
            let results = delegate.navigation.as_ref().expect("guarded results");
            assert_eq!(
                results.omitted(),
                0,
                "an out-of-scope document is not a partial result"
            );
            let [location] = results.checked(cx).expect("current") else {
                panic!("one local occurrence")
            };
            assert!(results.in_scope(location, NavigationScope::File, cx));
        });
        cx.dispatch_action(PinNavigationResults);
        cx.run_until_parked();
        cx.update(|_, cx| {
            let [pin] = cx.global::<Pins>().0.as_slice() else {
                panic!("one pin")
            };
            let [location] = pin.checked(cx).expect("pin") else {
                panic!("one local occurrence")
            };
            assert!(pin.in_scope(location, NavigationScope::File, cx));
        });
        assert_eq!(opened.load(Ordering::SeqCst), 0);
        cx.assert_editor_state(SOURCE);
        cx.dispatch_action(ShowUsages);
        cx.run_until_parked();
        let modal = active_picker(&mut cx).expect("project usages");
        cx.update(|_, cx| {
            let delegate = &modal.read(cx).picker.read(cx).delegate;
            assert_eq!(delegate.scope, NavigationScope::Project);
            assert_eq!(delegate.all_matches.len(), 2);
        });
        assert_eq!(
            opened.load(Ordering::SeqCst),
            1,
            "the sibling is a real navigable file"
        );
    }

    #[gpui::test]
    async fn navigation_popup_cancel_pending_query_and_reject_older_replies(
        cx: &mut TestAppContext,
    ) {
        let mut cx = popup_fixture(cx).await;
        let delay = Duration::from_secs(1);
        let requests = Arc::new(AtomicUsize::new(0));
        let calls = requests.clone();
        cx.lsp
            .set_request_handler::<lsp::request::References, _, _>(move |params, app| {
                calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    app.background_executor().timer(delay).await;
                    Ok(Some(references(
                        params.text_document_position.text_document.uri,
                        &[(2, 14, 17)],
                    )))
                }
            });
        cx.dispatch_action(ShowUsages);
        cx.run_until_parked();
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        cx.dispatch_action(editor::actions::Cancel);
        cx.executor().advance_clock(delay);
        cx.run_until_parked();
        assert!(active_picker(&mut cx).is_none());
        cx.assert_editor_state(SOURCE);
        cx.dispatch_action(FindUsagesInFile);
        cx.run_until_parked();
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        cx.set_state("fn changed() { let old = 1; let xˇyz = old; }");
        cx.executor().advance_clock(delay);
        cx.run_until_parked();
        assert!(active_picker(&mut cx).is_none());
        cx.assert_editor_state("fn changed() { let old = 1; let xˇyz = old; }");
    }

    #[gpui::test]
    async fn navigation_popup_focus_return_cannot_resume_a_pending_request(
        cx: &mut TestAppContext,
    ) {
        struct OtherTool(FocusHandle);
        impl EventEmitter<DismissEvent> for OtherTool {}
        impl ModalView for OtherTool {}
        impl Focusable for OtherTool {
            fn focus_handle(&self, _: &App) -> FocusHandle {
                self.0.clone()
            }
        }
        impl Render for OtherTool {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().track_focus(&self.0)
            }
        }
        let mut cx = popup_fixture(cx).await;
        cx.run_until_parked();
        let delay = Duration::from_secs(1);
        let calls = Arc::new(AtomicUsize::new(0));
        cx.lsp
            .set_request_handler::<lsp::request::References, _, _>({
                let calls = calls.clone();
                move |params, app| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        app.background_executor().timer(delay).await;
                        Ok(Some(references(
                            params.text_document_position.text_document.uri,
                            &[(2, 14, 17)],
                        )))
                    }
                }
            });
        cx.dispatch_action(ShowUsages);
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let editor = cx.editor.clone();
        let workspace = cx.workspace.clone();
        cx.update(|window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |_, cx| OtherTool(cx.focus_handle()));
            });
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(!editor.focus_handle(cx).contains_focused(window, cx));
            let tool = workspace
                .read(cx)
                .active_modal::<OtherTool>(cx)
                .expect("other tool");
            assert!(tool.focus_handle(cx).is_focused(window));
            assert!(workspace.update(cx, |workspace, cx| workspace.hide_modal(window, cx)));
        });
        cx.run_until_parked();
        cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
        cx.executor().advance_clock(delay);
        cx.run_until_parked();
        assert!(
            active_picker(&mut cx).is_none(),
            "an abandoned request stole focus"
        );
        cx.assert_editor_state(SOURCE);
        cx.dispatch_action(ShowUsages);
        cx.run_until_parked();
        cx.executor().advance_clock(delay);
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(
            active_picker(&mut cx).is_some(),
            "a fresh query must still open"
        );
    }

    #[gpui::test]
    async fn navigation_popup_source_edit_and_undo_cannot_restore_a_stale_preview(
        cx: &mut TestAppContext,
    ) {
        let mut cx = popup_fixture(cx).await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(async move |params, _| {
                let uri = params.text_document_position_params.text_document.uri;
                Ok(Some(lsp::GotoDefinitionResponse::Array(references(
                    uri,
                    &[(1, 8, 11)],
                ))))
            });
        cx.dispatch_action(QuickDefinition);
        let modal = active_picker(&mut cx).expect("definition at the caret");
        let buffer = cx.multibuffer(|buffer, _| buffer.as_singleton().expect("buffer"));
        cx.update(|_, cx| {
            buffer.update(cx, |buffer, cx| {
                buffer.finalize_last_transaction();
                buffer.edit([(0..0, "// change\n")], None, cx);
                buffer.undo(cx).expect("undo synthetic edit");
            });
        });
        cx.run_until_parked();
        assert!(active_picker(&mut cx).is_none());
        cx.dispatch_action(workspace::ReopenLastPicker);
        cx.run_until_parked();
        assert!(active_picker(&mut cx).is_none());
        cx.update(|_, cx| {
            let delegate = &modal.read(cx).picker.read(cx).delegate;
            assert!(delegate.try_get_preview_data_for_match(cx).is_none());
            assert!(delegate.all_matches.is_empty());
        });
        cx.assert_editor_state(SOURCE);
    }

    #[gpui::test]
    async fn navigation_picker_does_not_materialize_external_or_private_documents(
        cx: &mut TestAppContext,
    ) {
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                references_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        cx.set_state(SOURCE);
        let project = cx.update_workspace(|workspace, _, _| workspace.project().clone());
        let fs = cx.update(|_, cx| project.read(cx).fs().as_fake());
        let root = EditorLspTestContext::root_path();
        let private = root.join("withheld.rs");
        let external = root.with_file_name("unrelated.rs");
        fs.insert_file(&private, b"abc".to_vec()).await;
        fs.insert_file(&external, b"abc".to_vec()).await;
        cx.update(|_, cx| {
            cx.update_global::<settings::SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(r#"{"private_files":["**/withheld.rs"]}"#, cx)
                    .expect("private path policy");
            });
        });
        cx.run_until_parked();
        let opened = Arc::new(AtomicUsize::new(0));
        let _subscription = project.update(&mut **cx, |project, cx| {
            let opened = opened.clone();
            cx.subscribe(project.buffer_store(), move |_, _, event, _| {
                if matches!(
                    event,
                    project::buffer_store::BufferStoreEvent::BufferAdded(_)
                ) {
                    opened.fetch_add(1, Ordering::SeqCst);
                }
            })
        });
        let rejected = [private, external].map(|file| lsp::Uri::from_file_path(file).expect("URI"));
        cx.lsp
            .set_request_handler::<lsp::request::References, _, _>(move |params, _| {
                let mut hits = references(
                    params.text_document_position.text_document.uri,
                    &[(2, 14, 17)],
                );
                for uri in &rejected {
                    hits.extend(references(uri.clone(), &[(0, 0, 3)]));
                }
                async move { Ok(Some(hits)) }
            });
        open(&mut cx, LspPickerKind::References);
        assert_eq!(
            opened.load(Ordering::SeqCst),
            0,
            "filter before BufferAdded"
        );
        let picker = active_picker(&mut cx).expect("partial matches must not auto-jump");
        cx.update(|_, cx| {
            let delegate = &picker.read(cx).picker.read(cx).delegate;
            let scope = delegate.navigation.as_ref().expect("validated");
            assert_eq!(scope.omitted(), 2);
            assert_eq!(scope.checked(cx).expect("matches").len(), 1);
            assert_eq!(project.read(cx).worktrees(cx).count(), 1);
        });
        cx.assert_editor_state(SOURCE);
    }

    #[gpui::test]
    async fn navigation_picker_rejects_reversed_or_invalid_utf16_before_deduplication(
        cx: &mut TestAppContext,
    ) {
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                definition_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        let source = "fn use_it() { coˇst(); }\n// 😀 cost";
        cx.set_state(source);
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(async move |params, _| {
                let uri = params.text_document_position_params.text_document.uri;
                let targets = references(
                    uri,
                    &[(1, 6, 10), (1, 10, 6), (1, 4, 10), (1, 6, 110), (100, 0, 1)],
                );
                Ok(Some(lsp::GotoDefinitionResponse::Array(targets)))
            });
        open(&mut cx, LspPickerKind::Definition);
        let picker = active_picker(&mut cx).expect("one valid and four omitted");
        cx.update(|_, cx| {
            let delegate = &picker.read(cx).picker.read(cx).delegate;
            let scope = delegate.navigation.as_ref().expect("validated");
            assert_eq!(scope.omitted(), 4);
            let [location] = scope.checked(cx).expect("matches") else {
                panic!("one surviving item")
            };
            assert_eq!(
                location.range.to_point(location.buffer.read(cx)),
                Point::new(1, 8)..Point::new(1, 12)
            );
        });
        cx.assert_editor_state(source);
    }

    #[gpui::test]
    async fn navigation_closed_picker_cannot_reopen_an_invalid_preview(cx: &mut TestAppContext) {
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                references_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        cx.set_state(SOURCE);
        cx.lsp
            .set_request_handler::<lsp::request::References, _, _>(async move |params, _| {
                Ok(Some(references(
                    params.text_document_position.text_document.uri,
                    &[(1, 8, 11), (2, 14, 17)],
                )))
            });
        open(&mut cx, LspPickerKind::References);
        assert!(active_picker(&mut cx).is_some());
        cx.update_workspace(|workspace, window, cx| assert!(workspace.hide_modal(window, cx)));
        cx.run_until_parked();
        assert!(active_picker(&mut cx).is_none());
        cx.set_state("fn updated() {ˇ}");
        cx.run_until_parked();
        cx.dispatch_action(workspace::ReopenLastPicker);
        cx.run_until_parked();
        assert!(
            active_picker(&mut cx).is_none(),
            "retired picker was reopened"
        );
    }
    #[gpui::test]
    async fn navigation_picker_pins_only_filtered_locations_after_dismissal(
        cx: &mut TestAppContext,
    ) {
        install_pins(cx);
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                references_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        cx.set_state(SOURCE);
        cx.lsp
            .set_request_handler::<lsp::request::References, _, _>(async move |params, _| {
                let uri = params.text_document_position.text_document.uri;
                Ok(Some(references(uri, &[(1, 8, 11), (2, 14, 17)])))
            });
        open(&mut cx, LspPickerKind::References);
        let picker = active_picker(&mut cx).expect("locations");
        cx.update(|window, cx| {
            picker
                .read(cx)
                .picker
                .clone()
                .update(cx, |picker, cx| picker.set_query("xyz", window, cx));
        });
        cx.run_until_parked();
        cx.dispatch_action(CycleNavigationScope);
        cx.run_until_parked();
        cx.update(|_, cx| {
            let delegate = &picker.read(cx).picker.read(cx).delegate;
            assert_eq!(delegate.scope, NavigationScope::Worktree);
            assert_eq!(delegate.matches.len(), 1);
        });
        cx.dispatch_action(PinNavigationResults);
        cx.run_until_parked();
        assert!(active_picker(&mut cx).is_none());
        cx.update(|_, cx| {
            let pins = &cx.global::<Pins>().0;
            let [one] = pins.as_slice() else {
                panic!("one pinned result expected")
            };
            let [location] = one.checked(cx).expect("current") else {
                panic!("one filtered match expected")
            };
            assert_eq!(
                location.range.to_point(location.buffer.read(cx)),
                Point::new(2, 14)..Point::new(2, 17)
            );
        });
        cx.assert_editor_state(SOURCE);
        cx.set_state("fn updated() {ˇ}");
        cx.run_until_parked();
        cx.update(|_, cx| assert!(cx.global::<Pins>().0.iter().all(|pin| !pin.current(cx))));
    }

    #[gpui::test]
    async fn navigation_change_after_confirmation_must_not_create_a_split(cx: &mut TestAppContext) {
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                references_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        cx.set_state(SOURCE);
        cx.lsp
            .set_request_handler::<lsp::request::References, _, _>(async move |params, _| {
                let uri = params.text_document_position.text_document.uri;
                Ok(Some(references(uri, &[(1, 8, 11), (2, 14, 17)])))
            });
        open(&mut cx, LspPickerKind::References);
        let picker = active_picker(&mut cx).expect("matches");
        let buffer = cx.multibuffer(|buffer, _| buffer.as_singleton().expect("buffer"));
        cx.update(|window, cx| {
            picker
                .read(cx)
                .picker
                .clone()
                .update(cx, |picker, cx| picker.delegate.confirm(true, window, cx));
            buffer.update(cx, |buffer, cx| {
                buffer.edit([(0..0, "// current\n")], None, cx)
            });
        });
        cx.run_until_parked();
        cx.update_workspace(|workspace, _, _| assert_eq!(workspace.panes().len(), 1));
        cx.update(|_, cx| {
            assert!(
                picker
                    .read(cx)
                    .picker
                    .read(cx)
                    .delegate
                    .try_get_preview_data_for_match(cx)
                    .is_none()
            )
        });
    }

    #[gpui::test]
    async fn navigation_drops_a_late_reference_reply_when_the_origin_has_changed(
        cx: &mut TestAppContext,
    ) {
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                references_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        cx.set_state(SOURCE);
        let delay = Duration::from_secs(1);
        let replies = Arc::new(AtomicUsize::new(0));
        let completed = replies.clone();
        cx.lsp
            .set_request_handler::<lsp::request::References, _, _>(move |params, app| {
                let completed = completed.clone();
                async move {
                    app.background_executor().timer(delay).await;
                    completed.fetch_add(1, Ordering::SeqCst);
                    let uri = params.text_document_position.text_document.uri;
                    Ok(Some(references(uri, &[(1, 8, 11), (2, 14, 17)])))
                }
            });
        open(&mut cx, LspPickerKind::References);
        cx.set_state("fn changed() { let xˇyz = 2; }\n");
        cx.executor().advance_clock(delay);
        cx.run_until_parked();
        assert_eq!(replies.load(Ordering::SeqCst), 1);
        assert!(
            active_picker(&mut cx).is_none(),
            "a reply for the old document took over the active editor"
        );
        cx.assert_editor_state("fn changed() { let xˇyz = 2; }\n");
    }

    #[gpui::test]
    async fn navigation_back_and_forward_restore_individual_columns(cx: &mut TestAppContext) {
        let mut cx = rust_cx(Default::default(), cx).await;
        cx.set_state("fn f() { ˇf(); f(); f(); }");
        let pane = cx.update_workspace(|workspace, _, cx| {
            let pane = workspace.active_pane().clone();
            pane.update(cx, |pane, cx| pane.nav_history_mut().clear(cx));
            pane
        });
        for column in [14, 19] {
            cx.update_editor(|editor, window, cx| {
                editor.create_nav_history_entry(cx);
                editor.change_selections(
                    editor::SelectionEffects::default().nav_history(false),
                    window,
                    cx,
                    |s| s.select_ranges([Point::new(0, column)..Point::new(0, column)]),
                );
            });
        }
        for (back, expected) in [
            (true, "fn f() { f(); ˇf(); f(); }"),
            (true, "fn f() { ˇf(); f(); f(); }"),
            (false, "fn f() { f(); ˇf(); f(); }"),
            (false, "fn f() { f(); f(); ˇf(); }"),
        ] {
            cx.update_workspace(|workspace, window, cx| {
                if back {
                    workspace.go_back(pane.downgrade(), window, cx)
                } else {
                    workspace.go_forward(pane.downgrade(), window, cx)
                }
            })
            .await
            .expect("history");
            cx.run_until_parked();
            cx.assert_editor_state(expected);
        }
    }

    #[gpui::test]
    async fn test_multiple_references_open_picker(cx: &mut TestAppContext) {
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                references_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        cx.set_state(SOURCE);
        cx.lsp
            .set_request_handler::<lsp::request::References, _, _>(async move |params, _| {
                let uri = params.text_document_position.text_document.uri;
                Ok(Some(references(uri, &[(1, 8, 11), (2, 14, 17)])))
            });

        open(&mut cx, LspPickerKind::References);

        assert!(
            active_picker(&mut cx).is_some(),
            "multiple references should open the picker"
        );
    }

    #[gpui::test]
    async fn test_single_result_jumps_without_picker(cx: &mut TestAppContext) {
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                references_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        cx.set_state(SOURCE);
        cx.lsp
            .set_request_handler::<lsp::request::References, _, _>(async move |params, _| {
                let uri = params.text_document_position.text_document.uri;
                Ok(Some(references(uri, &[(2, 14, 17)])))
            });

        open(&mut cx, LspPickerKind::References);

        assert!(
            active_picker(&mut cx).is_none(),
            "a single result should jump directly instead of opening the picker"
        );
        // The lone result at row 2 should be selected directly, moving the
        // cursor off its starting position on row 1.
        cx.assert_editor_state(indoc! {r#"
            fn main() {
                let abc = 123;
                let xyz = «abcˇ»;
            }
        "#});
    }

    #[gpui::test]
    async fn test_no_results_does_not_open_picker(cx: &mut TestAppContext) {
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                references_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        cx.set_state(SOURCE);
        cx.lsp
            .set_request_handler::<lsp::request::References, _, _>(async move |_params, _| {
                Ok(Some(Vec::new()))
            });

        open(&mut cx, LspPickerKind::References);

        assert!(
            active_picker(&mut cx).is_none(),
            "an empty result should not open the picker"
        );
    }

    #[gpui::test]
    async fn test_definition_falls_back_to_references_picker(cx: &mut TestAppContext) {
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                definition_provider: Some(lsp::OneOf::Left(true)),
                references_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        cx.set_state(SOURCE);
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(async move |_params, _| {
                Ok(None)
            });
        cx.lsp
            .set_request_handler::<lsp::request::References, _, _>(async move |params, _| {
                let uri = params.text_document_position.text_document.uri;
                Ok(Some(references(uri, &[(1, 8, 11), (2, 14, 17)])))
            });

        open(&mut cx, LspPickerKind::Definition);

        assert!(
            active_picker(&mut cx).is_some(),
            "an empty definition query should fall back to the references picker"
        );
    }

    #[gpui::test]
    async fn test_fuzzy_filter_matches_subsequence(cx: &mut TestAppContext) {
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                references_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        cx.set_state(SOURCE);
        cx.lsp
            .set_request_handler::<lsp::request::References, _, _>(async move |params, _| {
                let uri = params.text_document_position.text_document.uri;
                Ok(Some(references(uri, &[(1, 8, 11), (2, 14, 17)])))
            });

        open(&mut cx, LspPickerKind::References);
        let modal = active_picker(&mut cx).expect("multiple references should open the picker");
        let picker = cx.update(|_window, cx| modal.read(cx).picker.clone());

        let matches = |cx: &mut EditorLspTestContext, query: &str| -> usize {
            cx.update(|window, cx| {
                picker.update(cx, |picker, cx| picker.set_query(query, window, cx));
            });
            cx.run_until_parked();
            cx.update(|_window, cx| picker.read(cx).delegate.matches.len())
        };

        // "lx" is a subsequence of "let xyz" but not a substring of either line,
        // so it only matches with fuzzy matching.
        assert_eq!(matches(&mut cx, "lx"), 1);
        assert_eq!(matches(&mut cx, "zzzz"), 0);
        assert_eq!(matches(&mut cx, ""), 2);
    }

    #[gpui::test]
    async fn test_cmd_click_fallback_honors_lsp_results_location(cx: &mut TestAppContext) {
        cx.update(crate::init);
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                definition_provider: Some(lsp::OneOf::Left(true)),
                references_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        cx.update(|_window, cx| {
            cx.update_global::<settings::SettingsStore, _>(|settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.editor.lsp_results_location = Some(OpenResultsIn::Picker);
                });
            });
        });
        cx.set_state(SOURCE);
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(async move |_params, _| {
                Ok(None)
            });
        cx.lsp
            .set_request_handler::<lsp::request::References, _, _>(async move |params, _| {
                let uri = params.text_document_position.text_document.uri;
                Ok(Some(references(uri, &[(1, 8, 11), (2, 14, 17)])))
            });

        let screen_coord = cx
            .editor(|editor, _, cx| editor.pixel_position_of_cursor(cx))
            .unwrap();
        let modifiers = cx.read(gpui::Modifiers::secondary_key);
        cx.simulate_click(screen_coord, modifiers);
        cx.run_until_parked();

        assert!(
            active_picker(&mut cx).is_some(),
            "the cmd-click go-to-definition fallback should open the references picker when lsp_results_location is picker"
        );
    }

    #[gpui::test]
    async fn test_cmd_click_cold_locations(cx: &mut TestAppContext) {
        cx.update(crate::init);
        for results in [OpenResultsIn::Picker, OpenResultsIn::MultiBuffer] {
            for shift in [false, true] {
                for split in [false, true] {
                    assert_cmd_click(cx, None, shift, false, results, split, false).await;
                }
            }
            assert_cmd_click(cx, None, false, false, results, false, true).await;
        }
    }

    #[gpui::test]
    async fn test_cmd_click_cached_locations(cx: &mut TestAppContext) {
        cx.update(crate::init);
        for results in [OpenResultsIn::Picker, OpenResultsIn::MultiBuffer] {
            for shift in [false, true] {
                for split in [false, true] {
                    assert_cmd_click(cx, Some(shift), shift, false, results, split, false).await;
                }
                for pending in [false, true] {
                    assert_cmd_click(cx, Some(!shift), shift, pending, results, false, false).await;
                }
            }
        }
    }

    #[gpui::test]
    async fn test_cmd_click_empty_hover_requeries(cx: &mut TestAppContext) {
        cx.update(crate::init);
        for count in [1, 0, 2] {
            let targets = vec![(2, 14, 17); count];
            let (mut cx, requests) = cmd_click_request(cx, true, &targets).await;
            let target = SOURCE.replace('ˇ', "").replace("= abc", "= «abcˇ»");
            cx.assert_editor_state(if count == 0 { SOURCE } else { &target });
            assert!(active_picker(&mut cx).is_none());
            cx.update_workspace(|workspace, _, cx| assert_eq!(workspace.items(cx).count(), 1));
            assert_eq!(requests.load(Ordering::SeqCst), 2);
            cx.update(|window, _| window.remove_window());
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    async fn navigation_split_click_requires_an_explicit_choice_for_partial_results(
        cx: &mut TestAppContext,
    ) {
        cx.update(crate::init);
        let (mut cx, requests) =
            cmd_click_request_with_split(cx, false, &[(2, 14, 17), (2, 17, 14)], true).await;
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        cx.update_workspace(|workspace, _, _| {
            assert_eq!(
                workspace.panes().len(),
                1,
                "an omitted target must not imply a unique result"
            )
        });
        let modal = active_picker(&mut cx).expect("partial results picker");
        cx.update(|window, cx| {
            let picker = modal.read(cx).picker.clone();
            picker.update(cx, |picker, cx| {
                assert_eq!(
                    picker
                        .delegate
                        .navigation
                        .as_ref()
                        .expect("proof")
                        .omitted(),
                    1
                );
                picker.delegate.confirm(false, window, cx);
            });
        });
        cx.run_until_parked();
        cx.update_workspace(|workspace, _, _| {
            assert_eq!(
                workspace.panes().len(),
                2,
                "the confirmed jump keeps the requested split"
            )
        });
    }

    #[gpui::test]
    async fn test_cmd_click_pending_hidden_source(cx: &mut TestAppContext) {
        cx.update(crate::init);
        let (mut cx, requests) = cmd_click_request(cx, false, &[(2, 14, 17)]).await;
        let other = cx
            .update_workspace(Editor::new_in_workspace)
            .await
            .expect("tab");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.update_workspace(|workspace, _, cx| {
            assert_eq!(workspace.active_item_as::<Editor>(cx), Some(other.clone()));
        });
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        cx.update_workspace(|workspace, _, cx| {
            assert_eq!(workspace.active_item_as::<Editor>(cx), Some(other));
        });
        cx.assert_editor_state(&SOURCE.replace('ˇ', "").replace("= abc", "= «abcˇ»"));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[gpui::test]
    async fn test_cmd_click_pending_preserves_tag_origin(cx: &mut TestAppContext) {
        cx.update(crate::init);
        let (mut cx, requests) = cmd_click_request(cx, false, &[(0, 3, 7), (2, 14, 17)]).await;
        let moved = format!("ˇ{}", SOURCE.replace('ˇ', ""));
        cx.set_selections_state(&moved);
        assert!(active_picker(&mut cx).is_none());
        cx.assert_editor_state(&moved);
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        cx.assert_editor_state(&moved);
        let modal = active_picker(&mut cx).expect("locations picker");
        cx.update(|window, cx| {
            modal.read(cx).picker.clone().update(cx, |picker, cx| {
                let matches = &picker.delegate.all_matches;
                let ranges = matches.iter().map(|location| location.range.clone());
                assert_eq!(ranges.collect::<Vec<_>>(), vec![3..7, 45..48]);
                picker.delegate.confirm(false, window, cx);
            });
        });
        cx.run_until_parked();
        cx.assert_editor_state(&SOURCE.replace('ˇ', "").replace("main", "«mainˇ»"));
        cx.dispatch_action(workspace::ReopenLastPicker);
        cx.run_until_parked();
        let modal = active_picker(&mut cx).expect("reopened locations picker");
        cx.update(|window, cx| {
            modal.read(cx).picker.clone().update(cx, |picker, cx| {
                picker.set_selected_index(2, None, true, window, cx);
                picker.delegate.confirm(false, window, cx);
            });
        });
        cx.run_until_parked();
        cx.assert_editor_state(&SOURCE.replace('ˇ', "").replace("= abc", "= «abcˇ»"));
        cx.dispatch_action(workspace::pane::GoToOlderTag);
        cx.assert_editor_state(&SOURCE.replace('ˇ', "").replace("main", "mainˇ"));
        cx.dispatch_action(workspace::pane::GoToOlderTag);
        cx.assert_editor_state(SOURCE);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[gpui::test]
    async fn test_type_definition_honors_lsp_results_location(cx: &mut TestAppContext) {
        cx.update(crate::init);
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                type_definition_provider: Some(lsp::TypeDefinitionProviderCapability::Simple(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        cx.update(|_window, cx| {
            cx.update_global::<settings::SettingsStore, _>(|settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.editor.lsp_results_location = Some(OpenResultsIn::Picker);
                });
            });
        });
        cx.set_state(indoc! {r#"
            fn main() {
                struct Foo<T>(T);
                struct Bar;
                let fˇoo: Foo<Bar>;
            }
        "#});
        cx.lsp
            .set_request_handler::<lsp::request::GotoTypeDefinition, _, _>(
                async move |params, _| {
                    let uri = params.text_document_position_params.text_document.uri;
                    Ok(Some(lsp::GotoDefinitionResponse::Array(references(
                        uri,
                        &[(1, 11, 14), (2, 11, 14)],
                    ))))
                },
            );

        cx.dispatch_action(GoToTypeDefinition::default());

        assert!(
            active_picker(&mut cx).is_some(),
            "type definition should open the picker when lsp_results_location is picker"
        );
    }

    #[gpui::test]
    async fn test_declaration_honors_lsp_results_location(cx: &mut TestAppContext) {
        cx.update(crate::init);
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                declaration_provider: Some(lsp::DeclarationCapability::Simple(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        cx.update(|_window, cx| {
            cx.update_global::<settings::SettingsStore, _>(|settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.editor.lsp_results_location = Some(OpenResultsIn::Picker);
                });
            });
        });
        cx.set_state(indoc! {r#"
            fn main() {
                let foo = ();
                let foo = ();
                let bar = fˇoo;
            }
        "#});
        cx.lsp
            .set_request_handler::<lsp::request::GotoDeclaration, _, _>(async move |params, _| {
                let uri = params.text_document_position_params.text_document.uri;
                Ok(Some(lsp::GotoDefinitionResponse::Array(references(
                    uri,
                    &[(1, 8, 11), (2, 8, 11)],
                ))))
            });

        cx.dispatch_action(GoToDeclaration::default());

        assert!(
            active_picker(&mut cx).is_some(),
            "declaration should open the picker when lsp_results_location is picker"
        );
    }

    async fn assert_cmd_click(
        cx: &mut TestAppContext,
        hover: Option<bool>,
        shift: bool,
        pending: bool,
        results: OpenResultsIn,
        split: bool,
        disabled: bool,
    ) {
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                definition_provider: Some(lsp::OneOf::Left(true)),
                type_definition_provider: Some(lsp::TypeDefinitionProviderCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await;
        let scenario = format!(
            "hover={hover:?}, shift={shift}, pending={pending}, results={results:?}, split={split}, disabled={disabled}"
        );
        cx.update_global::<settings::SettingsStore, _>(|settings, cx| {
            settings.update_user_settings(cx, |settings| {
                settings.editor.lsp_results_location = Some(results);
                settings.editor.excerpt_context_lines = Some(0);
            });
        });
        let source = indoc! {r#"
            fn main() {
                let foo = ();

                let foo = ();
                let bar = fˇoo;
            }
        "#}
        .replace("\n    let bar", "\n\n\n\n\n\n    let bar");
        cx.set_state(&source);
        if disabled {
            cx.update_editor(|editor, _, _| {
                editor.set_mode(editor::EditorMode::AutoHeight {
                    min_lines: 1,
                    max_lines: None,
                })
            });
        }
        let position = cx
            .editor(|editor, _, cx| editor.pixel_position_of_cursor(cx))
            .expect("click pixel");
        cx.set_selections_state(&source.replace('ˇ', "").replace("main", "ˇmain"));
        cx.assert_editor_selections(vec![3..3]);
        let buffer = cx.multibuffer(|buffer, _| buffer.as_singleton().expect("source buffer"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let completed = Arc::new(AtomicUsize::new(0));
        let delay = Duration::from_secs(1);
        for kind in [false, true] {
            let requests = requests.clone();
            let completed = completed.clone();
            let handler = move |params: lsp::GotoDefinitionParams, app: gpui::AsyncApp| {
                let requests = requests.clone();
                let completed = completed.clone();
                async move {
                    let params = params.text_document_position_params;
                    requests.lock().expect("lock").push((kind, params.clone()));
                    if pending && kind == shift {
                        app.background_executor().timer(delay).await;
                    }
                    completed.fetch_add(1, Ordering::SeqCst);
                    let (start, end) = if kind { (14, 16) } else { (8, 11) };
                    Ok(Some(lsp::GotoDefinitionResponse::Array(references(
                        params.text_document.uri,
                        &[(1, start, end), (3, start, end)],
                    ))))
                }
            };
            if kind {
                cx.lsp
                    .set_request_handler::<lsp::request::GotoTypeDefinition, _, _>(handler);
            } else {
                cx.lsp
                    .set_request_handler::<lsp::request::GotoDefinition, _, _>(handler);
            }
        }
        let modifiers = Modifiers {
            shift,
            alt: split,
            ..cx.read(Modifiers::secondary_key)
        };
        let mut expected_requests = Vec::new();
        let query = lsp::TextDocumentPositionParams {
            text_document: lsp::TextDocumentIdentifier::new(cx.buffer_lsp_url.clone()),
            position: lsp::Position::new(9, 15),
        };
        if let Some(shift) = hover {
            let mut modifiers = modifiers;
            modifiers.shift = shift;
            cx.simulate_mouse_move(position, None, modifiers);
            expected_requests.push((shift, query.clone()));
        }
        if pending {
            cx.simulate_mouse_move(position, None, modifiers);
            expected_requests.push((shift, query.clone()));
        }
        assert_eq!(*requests.lock().expect("requests"), expected_requests);
        assert_eq!(
            completed.load(Ordering::SeqCst),
            usize::from(hover.is_some())
        );
        cx.simulate_click(position, modifiers);
        if pending {
            cx.executor().advance_clock(delay);
        }
        cx.run_until_parked();
        if !disabled && hover != Some(shift) {
            expected_requests.push((shift, query));
        }
        assert_eq!(
            *requests.lock().expect("requests"),
            expected_requests,
            "{scenario}"
        );
        let picker = active_picker(&mut cx);
        let source_editor = cx.editor.clone();
        let (start, end) = if shift { (14, 16) } else { (8, 11) };
        let expected_ranges = vec![
            Point::new(1, start)..Point::new(1, end),
            Point::new(3, start)..Point::new(3, end),
        ];
        cx.update_workspace(|workspace, _, cx| {
            assert_eq!(workspace.panes().len(), 1 + usize::from(split));
            let active = workspace.active_item_as::<Editor>(cx).expect("editor");
            if disabled {
                assert!(picker.is_none());
                assert_eq!(active, source_editor);
                assert_eq!(workspace.items(cx).count(), 1);
                return;
            }
            let actual_ranges = if results == OpenResultsIn::Picker && !split {
                let picker = picker.expect("locations picker");
                let delegate = &picker.read(cx).picker.read(cx).delegate;
                let kind = match shift {
                    true => LspPickerKind::TypeDefinition,
                    false => LspPickerKind::Definition,
                };
                assert_eq!(delegate.kind, kind);
                assert_eq!(workspace.items(cx).count(), 1);
                delegate
                    .all_matches
                    .iter()
                    .map(|location| {
                        assert_eq!(location.buffer, buffer);
                        location.anchor_range.to_point(buffer.read(cx))
                    })
                    .collect::<Vec<_>>()
            } else {
                assert!(picker.is_none());
                let multibuffer = active.read(cx).buffer().read(cx);
                assert!(!multibuffer.is_singleton());
                assert_eq!(
                    multibuffer.all_buffers_iter().collect::<Vec<_>>(),
                    vec![buffer.clone()]
                );
                assert_eq!(workspace.items(cx).count(), 2);
                multibuffer
                    .snapshot(cx)
                    .excerpts()
                    .map(|excerpt| excerpt.primary.to_point(buffer.read(cx)))
                    .collect::<Vec<_>>()
            };
            assert_eq!(actual_ranges, expected_ranges);
        });
        cx.update(|window, _| window.remove_window());
        cx.run_until_parked();
    }

    async fn cmd_click_request(
        cx: &mut TestAppContext,
        empty_hover: bool,
        targets: &[(u32, u32, u32)],
    ) -> (EditorLspTestContext, Arc<AtomicUsize>) {
        cmd_click_request_with_split(cx, empty_hover, targets, false).await
    }

    async fn cmd_click_request_with_split(
        cx: &mut TestAppContext,
        empty_hover: bool,
        targets: &[(u32, u32, u32)],
        split: bool,
    ) -> (EditorLspTestContext, Arc<AtomicUsize>) {
        let mut cx = rust_cx(
            lsp::ServerCapabilities {
                definition_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await;
        cx.update_global::<settings::SettingsStore, _>(|settings, cx| {
            settings.update_user_settings(cx, |settings| {
                settings.editor.lsp_results_location = Some(OpenResultsIn::Picker);
                settings.editor.go_to_definition_fallback = Some(GoToDefinitionFallback::None);
            });
        });
        cx.set_state(SOURCE);
        let requests = Arc::new(AtomicUsize::new(0));
        let locations = references(cx.buffer_lsp_url.clone(), targets);
        cx.set_request_handler::<lsp::request::GotoDefinition, _, _>({
            let requests = requests.clone();
            move |uri, params, app| {
                let params = params.text_document_position_params;
                assert_eq!(params.text_document.uri, uri);
                assert_eq!(params.position, lsp::Position::new(1, 9));
                let empty = requests.fetch_add(1, Ordering::SeqCst) == 0 && empty_hover;
                let locations = locations.clone();
                async move {
                    if !empty_hover {
                        app.background_executor()
                            .timer(Duration::from_secs(1))
                            .await;
                    }
                    Ok(Some(lsp::GotoDefinitionResponse::Array(if empty {
                        Vec::new()
                    } else {
                        locations
                    })))
                }
            }
        });
        let position = cx
            .editor(|editor, _, cx| editor.pixel_position_of_cursor(cx))
            .expect("click pixel");
        if empty_hover {
            let modifiers = cx.read(Modifiers::secondary_key);
            cx.simulate_mouse_move(position, None, modifiers);
        }
        let modifiers = Modifiers {
            alt: split,
            ..cx.read(Modifiers::secondary_key)
        };
        cx.simulate_click(position, modifiers);
        cx.simulate_modifiers_change(Modifiers::none());
        (cx, requests)
    }
}
