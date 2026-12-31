use super::{SetupIssue, State, editor_source};
use crate::{LocationRequest, LocationTasks, NavigationProgress, notify_changed};
use editor::{Editor, Navigated, RelatedTables, TableNavigationProvider, actions::GoToRelated};
use gpui::{AsyncWindowContext, DismissEvent, DispatchPhase, Entity, Focusable, Task, WeakEntity};
use language::BufferEvent;
use picker::{Picker, PickerDelegate};
use project::{
    Event, Project, WorktreeId,
    java_project::JavaImportStatus,
    navigation::NavigationQuery,
    spring::{
        SpringStatus,
        beans::Location,
        related::{RelatedSymbol, RelatedSymbols, Relation},
    },
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use settings::SettingsStore;
use std::{any::TypeId, path::Path, rc::Rc, sync::Arc, time::Duration};
use ui::{ListItem, ListItemSpacing, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{Toast, Workspace, notifications::NotificationId};

fn supported(editor: &Editor, cx: &App) -> bool {
    editor.lsp_data_enabled()
        && editor
            .buffer()
            .read(cx)
            .as_singleton()
            .is_some_and(|buffer| {
                buffer.read(cx).file().is_some_and(|file| {
                    file.is_local()
                        && !file.is_private()
                        && matches!(
                            Path::new(file.file_name(cx))
                                .extension()
                                .and_then(|ext| ext.to_str()),
                            Some("java" | "xml" | "properties" | "yaml" | "yml")
                        )
                })
            })
}

pub(super) fn register(editor: &mut Editor) {
    editor
        .register_action_renderer(|editor, window, cx| {
            if !supported(editor, cx) {
                return;
            }
            let editor = cx.weak_entity();
            window.on_action(TypeId::of::<GoToRelated>(), move |_, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let Some(editor) = editor.upgrade() else {
                    return;
                };
                let Some(workspace) = editor.read(cx).workspace() else {
                    return;
                };
                let tables = cx
                    .try_global::<TableNavigationProvider>()
                    .map(|service| service.0)
                    .and_then(|capture| capture(&workspace, cx));
                workspace.update(cx, |owner, cx| start(editor, tables, owner, window, cx));
            });
        })
        .detach();
}

fn message(owner: &mut Workspace, text: &'static str, cx: &mut Context<Workspace>) {
    owner.show_toast(
        Toast::new(NotificationId::unique::<GoToRelated>(), text).autohide(),
        cx,
    );
}

struct Origin {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    request: LocationRequest,
    tree: WorktreeId,
    source: Location,
}

impl Origin {
    fn current(&self, owner: &Workspace, cx: &App) -> bool {
        owner.project() == &self.project
            && self.request.current(owner, cx)
            && self
                .request
                .editor
                .upgrade()
                .is_some_and(|editor| supported(editor.read(cx), cx))
            && editor_source(owner, cx)
                .is_some_and(|(tree, source)| tree == self.tree && source == self.source)
    }

    fn focused(&self, owner: &Workspace, window: &mut Window, cx: &mut App) -> bool {
        !owner.has_active_modal(window, cx)
            && self.current(owner, cx)
            && self
                .request
                .editor
                .upgrade()
                .is_some_and(|editor| editor.focus_handle(cx).contains_focused(window, cx))
    }
}

fn start(
    editor: Entity<Editor>,
    tables: Option<RelatedTables>,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let Some((tree, source)) = editor_source(workspace, cx) else {
        return;
    };
    if workspace.active_item_as::<Editor>(cx).as_ref() != Some(&editor)
        || !supported(editor.read(cx), cx)
    {
        return;
    }
    workspace.dismiss_toast(&NotificationId::unique::<GoToRelated>(), cx);
    let Some(request) = LocationRequest::capture(&editor, &project, cx).filter(|request| {
        request.query.is_some()
            && project
                .read(cx)
                .java_project(tree)
                .is_some_and(|model| model.status() == &JavaImportStatus::Ready)
    }) else {
        message(
            workspace,
            ui::t("Related symbols require a trusted, imported Java project."),
            cx,
        );
        return;
    };
    if request.buffer.read(cx).is_dirty() || request.buffer.read(cx).has_conflict() {
        message(
            workspace,
            ui::t("Save changes to find related symbols."),
            cx,
        );
        return;
    }
    let query = project.update(cx, |project, cx| {
        project.java_related_symbols(tree, source.clone(), cx)
    });
    let origin = Rc::new(Origin {
        workspace: cx.weak_entity(),
        project,
        request,
        tree,
        source,
    });
    let progress = cx.spawn_in(window, {
        let origin = origin.clone();
        async move |workspace, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(180))
                .await;
            workspace
                .update_in(cx, |owner, window, cx| {
                    if origin.focused(owner, window, cx) {
                        owner.show_toast(
                            Toast::new(
                                NotificationId::unique::<NavigationProgress>(),
                                ui::t("Finding related symbols…"),
                            ),
                            cx,
                        );
                    }
                })
                .log_err();
        }
    });
    let task = cx.spawn_in(window, async move |workspace, cx| {
        let response = query.await;
        drop(progress);
        let active = workspace.update_in(cx, |owner, window, cx| {
            LocationTasks::dismiss_progress(owner, cx);
            origin.focused(owner, window, cx)
        });
        if !matches!(active, Ok(true)) {
            return;
        }
        let Ok(symbols) = response else {
            workspace.update(cx, notify_changed).log_err();
            return;
        };
        let Ok(results) = cx.update(|_, cx| Results::new(origin, symbols, tables, cx)) else {
            return;
        };
        if let Some(id) = results.direct() {
            results.open(id, false, cx).await;
        } else {
            workspace
                .update_in(cx, |owner, window, cx| {
                    if results.rows.is_empty() {
                        results.show_empty(owner, cx);
                    } else {
                        owner.toggle_modal(window, cx, |window, cx| {
                            RelatedPicker::build(results, window, cx)
                        });
                    }
                })
                .log_err();
        }
    });
    LocationTasks::track(workspace, task, Some(editor.downgrade()), window, cx);
}

struct Results {
    origin: Rc<Origin>,
    symbols: RelatedSymbols,
    tables: Option<RelatedTables>,
    rows: Vec<Row>,
}

struct Row {
    id: usize,
    detail: String,
    terms: String,
}

impl Results {
    fn spring_state(&self, cx: &App) -> Option<State> {
        if !self.symbols.incomplete || self.origin.source.path.extension()?.to_str()? == "xml" {
            return None;
        }
        let project = self.origin.project.read(cx);
        let tree = self.origin.tree;
        let slot = project.spring_project(tree)?;
        if slot.status == SpringStatus::NoSpring
            || (slot.status != SpringStatus::Importing
                && slot.module(&self.origin.source.path).is_none())
        {
            return None;
        }
        Some(State::read(project, Some(tree), cx))
    }

    fn show_empty(&self, workspace: &mut Workspace, cx: &mut Context<Workspace>) {
        let text = match self.spring_state(cx) {
            Some(State::Setup(issue)) => {
                let mut toast =
                    Toast::new(NotificationId::unique::<GoToRelated>(), issue.message());
                if let Some(&action) = issue.actions().first() {
                    let project = self.origin.project.downgrade();
                    let tree = self.origin.tree;
                    toast = toast.on_click(action.caption().1, move |window, cx| {
                        if let Some(project) = project.upgrade() {
                            action.run(&project, tree, window, cx);
                        }
                    });
                }
                workspace.show_toast(toast.autohide(), cx);
                return;
            }
            Some(State::Message(reason)) => reason,
            _ if self.symbols.incomplete => ui::t("No related symbols in the available indexes"),
            _ => ui::t("No related symbols at the cursor"),
        };
        message(workspace, text, cx);
    }

    fn new(
        origin: Rc<Origin>,
        symbols: RelatedSymbols,
        tables: Option<RelatedTables>,
        cx: &App,
    ) -> Rc<Self> {
        let rows = symbols
            .items()
            .iter()
            .enumerate()
            .filter_map(|(id, item)| {
                if let Some(table) = item.table()
                    && !tables
                        .as_ref()
                        .is_some_and(|catalog| catalog.read(cx).contains(table, cx))
                {
                    return None;
                }
                let detail = if let Some((path, range)) = item.location() {
                    let filename = path.file_name()?.to_string_lossy();
                    format!(
                        "{}  ·  {filename}:{}",
                        item.module,
                        range.start.line.saturating_add(1)
                    )
                } else {
                    format!("{}  ·  {}", item.module, ui::t("Database"))
                };
                let terms = format!("{}  {}  {detail}", item.name, presentation(item.relation).0)
                    .to_lowercase();
                Some(Row { id, detail, terms })
            })
            .collect();
        Rc::new(Self {
            origin,
            symbols,
            tables,
            rows,
        })
    }

    fn direct(&self) -> Option<usize> {
        let [row] = self.rows.as_slice() else {
            return None;
        };
        let item = self.symbols.items().get(row.id)?;
        (!self.symbols.incomplete && !item.uncertain).then_some(row.id)
    }

    fn current(&self, cx: &App) -> bool {
        self.origin
            .workspace
            .upgrade()
            .is_some_and(|owner| self.origin.current(owner.read(cx), cx))
            && self.symbols.current(self.origin.project.read(cx), cx)
    }

    fn catalog_current(&self, cx: &App) -> bool {
        self.rows
            .iter()
            .filter_map(|row| self.symbols.items().get(row.id)?.table())
            .all(|table| {
                self.tables
                    .as_ref()
                    .is_some_and(|catalog| catalog.read(cx).contains(table, cx))
            })
    }

    fn ready(&self, id: usize, window: &mut Window, cx: &mut App) -> bool {
        let Some(owner) = self.origin.workspace.upgrade() else {
            return false;
        };
        owner.update(cx, |owner, cx| self.origin.focused(owner, window, cx))
            && self.symbols.usable(id, self.origin.project.read(cx), cx)
    }

    async fn open(self: Rc<Self>, id: usize, split: bool, cx: &mut AsyncWindowContext) {
        if !matches!(self.try_open(id, split, cx).await, Ok(true))
            && let Some(owner) = self.origin.workspace.upgrade()
        {
            owner
                .update_in(cx, |workspace, window, cx| {
                    if self.origin.focused(workspace, window, cx) {
                        notify_changed(workspace, cx);
                    }
                })
                .log_err();
        }
    }

    async fn try_open(
        self: &Rc<Self>,
        id: usize,
        split: bool,
        cx: &mut AsyncWindowContext,
    ) -> anyhow::Result<bool> {
        let Some(item) = self.symbols.items().get(id) else {
            return Ok(false);
        };
        if let Some(table) = item.table() {
            return cx.update(|window, cx| {
                self.ready(id, window, cx)
                    && self.tables.as_ref().is_some_and(|tables| {
                        tables.update(cx, |catalog, cx| catalog.reveal(table, window, cx))
                    })
            });
        }

        // Candidate directories can have been loaded by the semantic query. Bind
        // the target snapshot after discovery and before opening a single buffer.
        let project = &self.origin.project;
        let Some(query) = cx.update(|window, cx| {
            if !self.ready(id, window, cx) {
                return None;
            }
            NavigationQuery::capture(project, &self.origin.request.buffer, cx)
        })?
        else {
            return Ok(false);
        };
        let location = project
            .update(cx, |project, cx| {
                project.open_related_symbol(&self.symbols, id, cx)
            })
            .await?;
        let Some(open) = cx.update(|window, cx| {
            if !self.ready(id, window, cx) {
                return None;
            }
            let editor = self.origin.request.editor.upgrade()?;
            let results = self.clone();
            let proof = query
                .resolve([location.clone()], cx)?
                .with_guard(move |cx| {
                    results.current(cx)
                        && results
                            .symbols
                            .usable(id, results.origin.project.read(cx), cx)
                });
            Some(editor.update(cx, |editor, cx| {
                editor.open_semantic_location(location, proof, split, window, cx)
            }))
        })?
        else {
            return Ok(false);
        };
        Ok(open.await? == Navigated::Yes)
    }
}

fn presentation(relation: Relation) -> (&'static str, IconName, Color) {
    match relation {
        Relation::Handler => (ui::t("Handler method"), IconName::Code, Color::Accent),
        Relation::RequestMapping => (ui::t("Request mapping"), IconName::Public, Color::Success),
        Relation::ClassMapping => (ui::t("Class mapping"), IconName::Public, Color::Success),
        Relation::Controller => (ui::t("Controller"), IconName::Server, Color::Accent),
        Relation::Contract => (ui::t("Interface method"), IconName::Link, Color::Accent),
        Relation::Bean => (
            ui::t("Bean definition"),
            IconName::SpringBean,
            Color::Success,
        ),
        Relation::Injection => (
            ui::t("Injection point"),
            IconName::ArrowRight,
            Color::Success,
        ),
        Relation::Configuration => (ui::t("Configuration key"), IconName::Settings, Color::Muted),
        Relation::Binding(kind) => (
            super::configuration_explorer::binding_label(kind),
            IconName::Link,
            Color::Accent,
        ),
        Relation::Mapper => (ui::t("Mapper"), IconName::Code, Color::Accent),
        Relation::Statement => (ui::t("Mapper statement"), IconName::FileCode, Color::Accent),
        Relation::Entity => (ui::t("Entity"), IconName::Box, Color::Accent),
        Relation::Attribute => (ui::t("Attribute"), IconName::SquareDot, Color::Muted),
        Relation::Repository => (ui::t("Repository"), IconName::Database, Color::Accent),
        Relation::Table => (ui::t("Database table"), IconName::Table, Color::Success),
        Relation::Column => (
            ui::t("Database column"),
            IconName::DatabaseColumn,
            Color::Success,
        ),
    }
}

struct RelatedPicker {
    results: Rc<Results>,
    visible: Vec<usize>,
    selected: usize,
    revision: usize,
    #[cfg(feature = "test-support")]
    selected_bounds: Rc<std::cell::Cell<Option<gpui::Bounds<Pixels>>>>,
}

impl RelatedPicker {
    fn build(
        results: Rc<Results>,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Picker<Self> {
        let origin = &results.origin;
        cx.subscribe(
            &origin.request.buffer,
            |picker, _, event: &BufferEvent, cx| {
                if matches!(
                    event,
                    BufferEvent::Edited { .. }
                        | BufferEvent::FileHandleChanged
                        | BufferEvent::Reloaded
                        | BufferEvent::LanguageChanged(_)
                ) {
                    picker.retire(cx);
                }
            },
        )
        .detach();
        if let Some(editor) = origin.request.editor.upgrade() {
            cx.observe(&editor, |picker, _, cx| Self::revalidate(picker, cx))
                .detach();
        }
        cx.observe(&origin.project, |picker, _, cx| {
            Self::revalidate(picker, cx)
        })
        .detach();
        cx.subscribe(&origin.project, |picker, _, event, cx| {
            if matches!(
                event,
                Event::RemoteIdChanged(_) | Event::Closed | Event::WorktreeRemoved(_)
            ) {
                picker.retire(cx);
            } else {
                Self::revalidate(picker, cx);
            }
        })
        .detach();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            let store = origin.project.read(cx).worktree_store().downgrade();
            cx.subscribe(&trust, move |picker, _, event, cx| {
                if let TrustedWorktreesEvent::Restricted(changed, _) = event
                    && *changed == store
                {
                    picker.retire(cx);
                }
            })
            .detach();
        }
        cx.observe_global::<SettingsStore>(|picker, cx| {
            let results = &picker.delegate.results;
            let project = results.origin.project.read(cx);
            if !results.current(cx)
                || !results.catalog_current(cx)
                || !results
                    .rows
                    .iter()
                    .all(|row| results.symbols.usable(row.id, project, cx))
            {
                picker.retire(cx);
            }
        })
        .detach();
        if let Some(tables) = &results.tables {
            cx.observe(tables, |picker, _, cx| {
                if !picker.delegate.results.catalog_current(cx) {
                    picker.retire(cx);
                }
            })
            .detach();
        }
        let width = rems(42.)
            .to_pixels(window.rem_size())
            .min(window.viewport_size().width * 0.9);
        let delegate = Self {
            results,
            visible: Vec::new(),
            selected: 0,
            revision: 0,
            #[cfg(feature = "test-support")]
            selected_bounds: Rc::default(),
        };
        Picker::uniform_list(delegate, window, cx)
            .initial_width(Rems::from_pixels(width, window))
            .max_height(Rems::from_pixels(
                window.viewport_size().height * 0.65,
                window,
            ))
            .show_scrollbar(true)
            .reopenable(false, cx)
    }

    fn revalidate(picker: &mut Picker<Self>, cx: &mut Context<Picker<Self>>) {
        if !picker.delegate.results.current(cx) {
            picker.retire(cx);
        }
    }

    fn row(&self, index: usize) -> Option<(&Row, &RelatedSymbol)> {
        let row = self.results.rows.get(*self.visible.get(index)?)?;
        Some((row, self.results.symbols.items().get(row.id)?))
    }
}

impl PickerDelegate for RelatedPicker {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "related symbols"
    }
    fn match_count(&self) -> usize {
        self.visible.len()
    }
    fn match_revision(&self) -> Option<usize> {
        Some(self.revision)
    }
    fn selected_index(&self) -> usize {
        self.selected
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        ui::t("Search related symbols…").into()
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected = index.min(self.match_count().saturating_sub(1));
    }

    fn separators_after_indices(&self) -> Vec<usize> {
        (1..self.match_count())
            .filter_map(|index| {
                (self.row(index - 1)?.1.relation != self.row(index)?.1.relation)
                    .then_some(index - 1)
            })
            .collect()
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.to_lowercase();
        let tokens: Vec<_> = query.split_whitespace().collect();
        self.visible = self
            .results
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                tokens
                    .iter()
                    .all(|token| row.terms.contains(token))
                    .then_some(index)
            })
            .collect();
        self.revision = self.revision.wrapping_add(1);
        self.selected = 0;
        Task::ready(())
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some((row, _)) = self.row(self.selected) else {
            return;
        };
        let id = row.id;
        let results = self.results.clone();
        cx.emit(DismissEvent);
        window.defer(cx, move |window, cx| {
            let Some(workspace) = results.origin.workspace.upgrade() else {
                return;
            };
            workspace.update(cx, |workspace, cx| {
                let editor = results.origin.request.editor.clone();
                let task = cx.spawn_in(window, async move |_, cx| {
                    results.open(id, secondary, cx).await
                });
                LocationTasks::track(workspace, task, Some(editor), window, cx);
            });
        });
    }

    fn dismissed(&mut self, _: &mut Window, _: &mut Context<Picker<Self>>) {}

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        let (row, item) = self.row(index)?;
        let (label, icon, color) = presentation(item.relation);
        let label = if item.uncertain {
            format!("{} · {label}", ui::t("Possible"))
        } else {
            label.to_owned()
        };
        let description = format!("{label}  ·  {}\n{}", item.name, row.detail);
        let text = v_flex()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .child(Label::new(item.name.clone()).truncate())
            .child(
                Label::new(row.detail.clone())
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate_start(),
            );
        #[cfg(feature = "test-support")]
        let text = text.when(selected, |text| {
            let hit = self.selected_bounds.clone();
            hit.set(None);
            text.relative().child(
                gpui::canvas(move |bounds, _, _| hit.set(Some(bounds)), |_, _, _, _| ())
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full(),
            )
        });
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
                .child(text)
                .end_slot(
                    Label::new(label)
                        .size(LabelSize::Small)
                        .color(if item.uncertain {
                            Color::Warning
                        } else {
                            Color::Muted
                        }),
                ),
        )
    }

    fn searchbar_trailer(
        &self,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let count = format!("{}/{}", self.match_count(), self.results.rows.len());
        let partial = self.results.symbols.incomplete;
        let text = if partial {
            format!("{}  {count}", ui::t("Partial results"))
        } else {
            count
        };
        Some(
            Label::new(text)
                .size(LabelSize::Small)
                .color(if partial {
                    Color::Warning
                } else {
                    Color::Muted
                })
                .into_any_element(),
        )
    }

    fn render_footer(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        let state = self.results.spring_state(cx)?;
        let reason = match &state {
            State::Setup(SetupIssue::MissingTools) => ui::t("Spring Tools is not configured."),
            State::Setup(issue) => issue.message(),
            State::Message(reason) => *reason,
            State::Indexed(_, true) => ui::t("Partial Spring index"),
            _ => return None,
        };
        let origin = &self.results.origin;
        Some(
            h_flex()
                .w_full()
                .min_w_0()
                .flex_wrap()
                .gap_2()
                .justify_between()
                .py_1p5()
                .px_2p5()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    Label::new(reason)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .children(state.setup_controls(&origin.project, Some(origin.tree)))
                .into_any_element(),
        )
    }
}

#[cfg(feature = "test-support")]
pub struct Snapshot {
    pub rows: Vec<(Relation, String, bool)>,
    pub selected: usize,
    pub selected_bounds: Option<gpui::Bounds<Pixels>>,
    pub incomplete: bool,
}

#[cfg(feature = "test-support")]
pub fn snapshot(owner: &Workspace, cx: &App) -> Option<Snapshot> {
    let picker = owner.active_modal::<Picker<RelatedPicker>>(cx)?;
    let delegate = &picker.read(cx).delegate;
    Some(Snapshot {
        rows: (0..delegate.match_count())
            .filter_map(|index| {
                let (row, item) = delegate.row(index)?;
                Some((item.relation, row.terms.clone(), item.uncertain))
            })
            .collect(),
        selected: delegate.selected,
        selected_bounds: delegate.selected_bounds.get(),
        incomplete: delegate.results.symbols.incomplete,
    })
}
