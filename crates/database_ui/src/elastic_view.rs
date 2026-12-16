mod documents;
mod render;
#[cfg(all(test, target_os = "macos"))]
mod visual;
#[cfg(all(test, target_os = "macos"))]
pub(super) use visual::visual;

use super::{DatabasePanel, console};
use anyhow::{Result, ensure};
use database_core::{
    Engine, Operation, Session, Source,
    elastic_discover::{Condition, Field, Operator, Search, Summary},
};
use documents::{Document, Payload, Results};
use editor::{Editor, EditorEvent, MinimapVisibility};
use gpui::{
    ClipboardItem, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, ScrollStrategy,
    Task, point,
};
use ui::{ResizableColumnsState, TableInteractionState, TableResizeBehavior, prelude::*, t};
use util::ResultExt as _;
use workspace::item::Item;

const COLUMN_LIMIT: usize = 16;

pub(super) fn open(
    panel: Entity<DatabasePanel>,
    source: Source,
    index: String,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        let Some(workspace) = panel.read(cx).workspace.upgrade() else {
            return;
        };
        let Ok((session, _)) = panel.read(cx).query_session(&source) else {
            panel.update(cx, |panel, cx| {
                panel.error(t("Data source changed or disconnected"));
                cx.notify();
            });
            return;
        };
        if source.engine != Engine::Elasticsearch {
            return;
        }
        let item = cx.new(|cx| {
            let find = input(t("Find fields"), window, cx);
            let input = input(t("Filter value"), window, cx);
            cx.subscribe(&find, |_: &mut Documents, _, event, cx| {
                if matches!(event, EditorEvent::BufferEdited) {
                    cx.notify();
                }
            })
            .detach();
            cx.observe(&panel, |this: &mut Documents, _, cx| {
                if !this.session.active() {
                    this.task = None;
                    this.results = None;
                    this.detail = None;
                    this.error = Some(t("Data source changed or disconnected").into());
                    cx.notify();
                }
            })
            .detach();
            let mut view = Documents {
                panel,
                session,
                index,
                focus: cx.focus_handle(),
                task: None,
                error: None,
                fields: Vec::new(),
                columns: Vec::new(),
                limited: false,
                show_fields: true,
                find,
                field: None,
                operator: Operator::Equal,
                input,
                search: Search::default(),
                results: None,
                interaction: cx.new(|cx| TableInteractionState::new(cx)),
                widths: None,
                selected: 0,
                detail: None,
                copied: false,
            };
            view.fetch(Search::default(), true, window, cx);
            view
        });
        workspace.update(cx, |workspace, cx| {
            workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
        });
    });
}

fn input(placeholder: &'static str, window: &mut Window, cx: &mut App) -> Entity<Editor> {
    cx.new(|cx| {
        let mut editor = Editor::single_line(window, cx);
        editor.set_show_edit_predictions(Some(false), window, cx);
        editor.set_placeholder_text(placeholder, window, cx);
        editor
    })
}

struct Documents {
    panel: Entity<DatabasePanel>,
    session: Session,
    index: String,
    focus: FocusHandle,
    task: Option<Task<()>>,
    error: Option<String>,
    fields: Vec<Field>,
    columns: Vec<Field>,
    limited: bool,
    show_fields: bool,
    find: Entity<Editor>,
    field: Option<Field>,
    operator: Operator,
    input: Entity<Editor>,
    search: Search,
    results: Option<Results>,
    interaction: Entity<TableInteractionState>,
    widths: Option<Entity<ResizableColumnsState>>,
    selected: usize,
    detail: Option<Entity<Editor>>,
    copied: bool,
}

impl Documents {
    fn active(&self, cx: &App) -> bool {
        self.session.active()
            && self
                .panel
                .read(cx)
                .query_session(self.session.source())
                .is_ok_and(|(session, _)| session.id == self.session.id)
    }

    fn fetch(
        &mut self,
        search: Search,
        reload: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.task.is_some() || !self.active(cx) {
            return false;
        }
        let source = self.session.source().clone();
        let text = match search.dsl(&source, &self.index) {
            Ok(text) => text,
            Err(error) => {
                self.error = Some(t(&error.to_string()).to_owned());
                cx.notify();
                return false;
            }
        };
        self.error = None;
        self.results = None;
        self.selected = 0;
        self.detail = None;
        self.search = search.clone();
        let panel = self.panel.clone();
        let index = self.index.clone();
        let mapping = reload.then(|| {
            DatabasePanel::run(
                panel.clone(),
                source.clone(),
                Operation::Describe(index.clone()),
                window,
                cx,
            )
        });
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result: Result<Results> = async {
                let mapping = if let Some(mapping) = mapping {
                    let Some(Summary::Mapping { fields, incomplete }) = mapping.await?.elastic
                    else {
                        anyhow::bail!("Select a single concrete Elasticsearch index");
                    };
                    Some((fields, incomplete))
                } else {
                    None
                };
                let request = this.update_in(cx, |view, window, cx| {
                    ensure!(view.active(cx), "Data source changed or disconnected");
                    if let Some((fields, limited)) = mapping {
                        view.update_fields(fields, limited, cx);
                        ensure!(
                            search
                                .conditions
                                .iter()
                                .all(|condition| view.fields.contains(&condition.field))
                                && search
                                    .sort
                                    .as_ref()
                                    .is_none_or(|(field, _)| view.fields.contains(field)),
                            "Mapping changed. Reset the filters and sort."
                        );
                    }
                    anyhow::Ok(DatabasePanel::run(
                        panel,
                        source,
                        Operation::Query(text),
                        window,
                        cx,
                    ))
                })??;
                let page = request.await?;
                cx.background_spawn(async move { Results::read(&index, &search, page) })
                    .await
            }
            .await;
            this.update(cx, |this, cx| {
                this.task = None;
                if !this.active(cx) {
                    this.error = Some(t("Data source changed or disconnected").into());
                } else {
                    match result {
                        Ok(results) => {
                            this.results = Some(results);
                            this.interaction
                                .read(cx)
                                .set_scroll_offset(point(px(0.), px(0.)));
                        }
                        Err(error) => this.error = Some(t(&error.to_string()).to_owned()),
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
        true
    }

    fn update_fields(&mut self, fields: Vec<Field>, limited: bool, cx: &mut Context<Self>) {
        if self.widths.is_none() {
            self.columns = fields.iter().take(3).cloned().collect();
        } else {
            self.columns = self
                .columns
                .iter()
                .filter_map(|column| {
                    fields
                        .iter()
                        .find(|field| field.name == column.name)
                        .cloned()
                })
                .collect();
        }
        if self
            .field
            .as_ref()
            .is_none_or(|field| !fields.contains(field))
        {
            self.field = fields
                .iter()
                .find(|field| field.kind == "text" && !field.operators().is_empty())
                .or_else(|| fields.iter().find(|field| !field.operators().is_empty()))
                .cloned();
            self.operator = self
                .field
                .as_ref()
                .and_then(|field| field.operators().first().copied())
                .unwrap_or(Operator::Equal);
        }
        self.fields = fields;
        self.limited = limited;
        self.configure_grid(cx);
        cx.notify();
    }

    fn configure_grid(&mut self, cx: &mut Context<Self>) {
        let mut widths = vec![rems(6.)];
        for field in &self.columns {
            let minimum = if field.numeric() || field.kind == "boolean" {
                5.0
            } else {
                8.0
            };
            widths.push(rems(
                (field.name.chars().count() as f32 * 0.56 + 2.6).clamp(minimum, 18.),
            ));
        }
        let count = widths.len();
        self.widths = Some(cx.new(|_| {
            ResizableColumnsState::new(count, widths, vec![TableResizeBehavior::Resizable; count])
        }));
        self.interaction
            .read(cx)
            .horizontal_scroll_handle
            .set_offset(point(px(0.), px(0.)));
    }

    fn toggle_column(&mut self, field: Field, cx: &mut Context<Self>) {
        if let Some(index) = self.columns.iter().position(|column| column == &field) {
            self.columns.remove(index);
        } else if self.columns.len() < COLUMN_LIMIT {
            self.columns.push(field);
        }
        self.configure_grid(cx);
        cx.notify();
    }

    fn choose(
        &mut self,
        field: Field,
        operator: Operator,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let placeholder = if field.kind == "boolean" {
            t("true or false")
        } else if field.numeric() {
            t("Number")
        } else {
            t("Filter value")
        };
        if self.field.as_ref() != Some(&field) || !operator.needs_value() {
            self.input
                .update(cx, |editor, cx| editor.set_text("", window, cx));
        }
        self.field = Some(field);
        self.operator = operator;
        self.input.update(cx, |editor, cx| {
            editor.set_placeholder_text(placeholder, window, cx)
        });
        if operator.needs_value() {
            self.input.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    fn add_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.field.clone() else {
            return;
        };
        let mut search = self.search.clone();
        search.offset = 0;
        let condition = Condition {
            field,
            operator: self.operator,
            value: self.input.read(cx).text(cx),
        };
        if !search.conditions.contains(&condition) {
            search.conditions.push(condition);
        }
        if self.fetch(search, false, window, cx) {
            self.input
                .update(cx, |editor, cx| editor.set_text("", window, cx));
        }
    }

    fn sort(&mut self, field: &Field, window: &mut Window, cx: &mut Context<Self>) {
        if !field.sortable() {
            return;
        }
        let mut search = self.search.clone();
        search.offset = 0;
        search.sort = match search.sort {
            Some((current, true)) if current == *field => None,
            Some((current, false)) if current == *field => Some((field.clone(), true)),
            _ => Some((field.clone(), false)),
        };
        self.fetch(search, false, window, cx);
    }

    fn turn(&mut self, next: bool, window: &mut Window, cx: &mut Context<Self>) {
        let mut search = self.search.clone();
        search.offset = if next {
            let Some(offset) = self.results.as_ref().and_then(|result| result.next) else {
                return;
            };
            offset
        } else {
            search.offset.saturating_sub(search.size)
        };
        self.fetch(search, false, window, cx);
    }

    fn document(&self, index: usize) -> Option<&Document> {
        self.results.as_ref()?.documents.get(index)
    }

    fn inspect(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(document) = self.document(index) else {
            return;
        };
        let text = match &document.source {
            Payload::Full(raw) => document.source.pretty().unwrap_or_else(|| raw.clone()),
            Payload::Unavailable => t("Document source is unavailable").to_owned(),
            Payload::Truncated => {
                t("Document exceeds the preview limit. Copy is disabled.").to_owned()
            }
        };
        self.selected = index;
        self.copied = false;
        let viewer = cx.new(|cx| {
            let buffer = cx.new(|cx| language::Buffer::local(text, cx));
            let mut editor = Editor::for_buffer(buffer, None, window, cx);
            editor.set_show_edit_predictions(Some(false), window, cx);
            editor.set_minimap_visibility(MinimapVisibility::Disabled, window, cx);
            editor.set_soft_wrap();
            editor.set_read_only(true);
            editor
        });
        viewer.focus_handle(cx).focus(window, cx);
        self.detail = Some(viewer);
        cx.notify();
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        if self.active(cx)
            && let Some(raw) = self
                .document(self.selected)
                .and_then(|document| document.source.raw())
        {
            cx.write_to_clipboard(ClipboardItem::new_string(raw.to_owned()));
            self.copied = true;
            cx.notify();
        }
    }

    fn close_detail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.detail = None;
        self.focus.focus(window, cx);
        self.interaction
            .read(cx)
            .scroll_handle
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn open_console(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.active(cx) {
            return;
        }
        let source = self.session.source();
        match self.search.dsl(source, &self.index) {
            Ok(text) => console::open(
                self.panel.clone(),
                source.clone(),
                Operation::Query(text),
                None,
                window,
                cx,
            ),
            Err(error) => {
                self.error = Some(t(&error.to_string()).to_owned());
                cx.notify();
            }
        }
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        let key = event.keystroke.key.as_str();
        if self.detail.is_some() {
            if key != "escape" {
                return;
            }
            self.close_detail(window, cx);
        } else if self.input.read(cx).is_focused(window) {
            if key != "enter" {
                return;
            }
            self.add_filter(window, cx);
        } else if !self.find.read(cx).is_focused(window) {
            match key {
                "enter" => self.inspect(self.selected, window, cx),
                "up" | "down" => {
                    if key == "down" && self.document(self.selected + 1).is_some() {
                        self.selected += 1;
                    } else if key == "up" {
                        self.selected = self.selected.saturating_sub(1);
                    }
                    self.interaction
                        .read(cx)
                        .scroll_handle
                        .scroll_to_item(self.selected, ScrollStrategy::Nearest);
                    cx.notify();
                }
                _ => return,
            }
        } else {
            return;
        }
        cx.stop_propagation();
    }
}

impl EventEmitter<()> for Documents {}
impl Focusable for Documents {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Item for Documents {
    type Event = ();
    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        format!("{} · {}", self.index, self.session.source().name).into()
    }
    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Json))
    }
    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(crate::connection_target(self.session.source()).into())
    }
    fn show_toolbar(&self) -> bool {
        false
    }
}
