mod diagram;
mod import;
#[cfg(all(test, target_os = "macos"))]
pub(crate) use import::visual_import;

use super::{DatabasePanel, console};
use anyhow::{Context as _, Result, ensure};
use database_core::{Operation, Page, Source};
use editor::{Editor, MinimapVisibility};
use gpui::{
    AsyncWindowContext, ClipboardItem, Entity, EventEmitter, FocusHandle, Focusable, ScrollHandle,
    Task, point,
};
use std::collections::{BTreeMap, BTreeSet};
use ui::{ContextMenu, PopoverMenu, SpinnerLabel, Tooltip, prelude::*, t};
use util::ResultExt as _;
use uuid::Uuid;
use workspace::item::Item;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Diagram,
    Compare,
    Import,
}

impl Mode {
    fn title(self) -> &'static str {
        match self {
            Self::Diagram => t("ER Diagram"),
            Self::Compare => t("Compare schemas"),
            Self::Import => t("Import data"),
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::Diagram => IconName::GitGraph,
            Self::Compare => IconName::Diff,
            Self::Import => IconName::File,
        }
    }
}

pub(super) fn open(
    panel: Entity<DatabasePanel>,
    source: Source,
    mode: Mode,
    window: &mut Window,
    cx: &mut App,
) {
    open_with_table(panel, source, mode, None, window, cx);
}

pub(super) fn open_with_table(
    panel: Entity<DatabasePanel>,
    source: Source,
    mode: Mode,
    table: Option<String>,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        let Some(workspace) = panel.read(cx).workspace.upgrade() else {
            return;
        };
        let binding = panel.update(cx, |panel, _| panel.bind_query(&source)).ok();
        let item = cx.new(|cx| {
            let mut view = SchemaView {
                _binding: binding,
                panel,
                source,
                mode,
                focus: cx.focus_handle(),
                comparison: None,
                tables: Default::default(),
                selected: table,
                task: None,
                error: None,
                graph: None,
                preview: None,
                batch: None,
                status: None,
                scale: 1.,
                scroll: ScrollHandle::new(),
            };
            if mode != Mode::Compare {
                view.refresh(window, cx);
            }
            view
        });
        workspace.update(cx, |workspace, cx| {
            workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
        });
    });
}

#[derive(Default)]
struct Table {
    name: String,
    columns: Vec<(String, String)>,
    indexes: BTreeMap<String, Vec<String>>,
    foreign: Vec<(String, String)>,
    constraints: Vec<(String, String)>,
    engine: Option<String>,
    has_trigger: bool,
    sqlite_table: Option<String>,
}

impl Table {
    fn parse(name: String, page: Page) -> Result<Self> {
        ensure!(
            !page.truncated && page.next.is_none(),
            "Table metadata is incomplete"
        );
        let mut table = Self {
            name,
            ..Self::default()
        };
        for row in page.rows {
            let [Some(kind), Some(name), detail] = row.as_slice() else {
                continue;
            };
            let detail = detail.clone().unwrap_or_default();
            match kind.as_str() {
                "column" => table.columns.push((name.clone(), detail)),
                "index" => table.indexes.entry(name.clone()).or_default().push(detail),
                "foreign key" => table.foreign.push((name.clone(), detail)),
                "constraint" => table.constraints.push((name.clone(), detail)),
                "engine" => table.engine = Some(detail),
                "trigger" => table.has_trigger = true,
                "table" => table.sqlite_table = Some(detail),
                _ => {}
            }
        }
        ensure!(!table.columns.is_empty(), "Table metadata is incomplete");
        Ok(table)
    }
}

fn table_names(page: &Page) -> Result<Vec<String>> {
    ensure!(
        !page.truncated && page.next.is_none(),
        "The object catalog is incomplete"
    );
    let mut tables = Vec::new();
    for row in &page.rows {
        if let [Some(name), Some(kind), ..] = row.as_slice()
            && (kind.eq_ignore_ascii_case("table") || kind.eq_ignore_ascii_case("base table"))
        {
            tables.push(name.clone());
        }
    }
    tables.sort();
    Ok(tables)
}

struct BoundSource {
    panel: Entity<DatabasePanel>,
    source: Source,
    revision: Uuid,
    session_id: Uuid,
}

impl BoundSource {
    fn new(panel: Entity<DatabasePanel>, source: Source, cx: &App) -> Result<Self> {
        let (session, _) = panel.read(cx).query_session(&source)?;
        let revision = panel
            .read(cx)
            .connection_for(&source)
            .context("Database session closed")?
            .revision;
        Ok(Self {
            panel,
            source,
            revision,
            session_id: session.id,
        })
    }

    fn check(&self, cx: &App) -> Result<()> {
        self.panel.read(cx).query_session(&self.source)?;
        ensure!(
            self.panel
                .read(cx)
                .connection_for(&self.source)
                .is_some_and(|connection| connection.revision == self.revision
                    && connection.session.id == self.session_id),
            "Stale column metadata"
        );
        Ok(())
    }

    async fn catalog(&self, cx: &mut AsyncWindowContext) -> Result<Vec<String>> {
        let task = cx.update(|window, cx| {
            self.check(cx)?;
            self.panel.update(cx, |panel, _| {
                let key = panel.cache_key(&self.source);
                panel.catalogs.remove(&key);
            });
            anyhow::Ok(DatabasePanel::catalog(
                self.panel.clone(),
                self.source.clone(),
                window,
                cx,
            ))
        })??;
        let page = task.await?;
        cx.update(|_, cx| self.check(cx))??;
        cx.background_spawn(async move { table_names(&page) }).await
    }

    async fn describe(&self, name: String, cx: &mut AsyncWindowContext) -> Result<Page> {
        let task = cx.update(|window, cx| {
            self.check(cx)?;
            anyhow::Ok(DatabasePanel::run(
                self.panel.clone(),
                self.source.clone(),
                Operation::Describe(name),
                window,
                cx,
            ))
        })??;
        let page = task.await?;
        cx.update(|_, cx| self.check(cx))??;
        Ok(page)
    }

    async fn snapshot(&self, cx: &mut AsyncWindowContext) -> Result<Vec<Table>> {
        let names = self.catalog(cx).await?;
        ensure!(names.len() <= 64, "Schema view supports up to 64 tables");
        let mut tables = Vec::new();
        let mut columns = 0;
        for name in names {
            let page = self.describe(name.clone(), cx).await?;
            let table = Table::parse(name, page)?;
            columns += table.columns.len();
            ensure!(columns <= 1500, "Schema view supports up to 1,500 columns");
            tables.push(table);
        }
        Ok(tables)
    }
}

type Definition = BTreeMap<(String, &'static str, String), Vec<String>>;

fn definitions(tables: Vec<Table>) -> Definition {
    let mut items = Definition::new();
    for table in tables {
        items.insert((table.name.clone(), "table", String::new()), Vec::new());
        for (name, values) in table.indexes {
            items.insert((table.name.clone(), "index", name), values);
        }
        for (kind, pairs) in [
            ("column", table.columns),
            ("foreign key", table.foreign),
            ("constraint", table.constraints),
        ] {
            for (name, value) in pairs {
                items
                    .entry((table.name.clone(), kind, name))
                    .or_default()
                    .push(value);
            }
        }
    }
    for values in items.values_mut() {
        values.sort();
    }
    items
}

fn compare(left: Vec<Table>, right: Vec<Table>) -> Result<(usize, String)> {
    use std::fmt::Write as _;
    let left = definitions(left);
    let right = definitions(right);
    let mut changes = 0;
    let mut text = String::new();
    let mut current = None;
    for key in left.keys().chain(right.keys()).collect::<BTreeSet<_>>() {
        let previous = left.get(key);
        let next = right.get(key);
        if previous == next {
            continue;
        }
        changes += 1;
        let (table, kind, name) = key;
        if current != Some(table) {
            writeln!(text, "@@ {table:?} @@")?;
            current = Some(table);
        }
        for (prefix, fields) in [("-", previous), ("+", next)] {
            if let Some(fields) = fields {
                if fields.is_empty() {
                    writeln!(text, "{prefix} {kind} {table:?}")?;
                } else {
                    for field in fields {
                        writeln!(text, "{prefix} {kind} {name:?}  {field:?}")?;
                    }
                }
            }
        }
        ensure!(
            text.len() <= database_core::MAX_BYTES,
            "Schema difference exceeds the preview limit"
        );
    }
    Ok((changes, text))
}

enum Loaded {
    Diagram(diagram::Graph),
    Diff(usize, String),
    Tables(Vec<String>),
}

struct SchemaView {
    _binding: Option<std::sync::Arc<Uuid>>,
    panel: Entity<DatabasePanel>,
    source: Source,
    mode: Mode,
    focus: FocusHandle,
    comparison: Option<Source>,
    tables: std::sync::Arc<[String]>,
    selected: Option<String>,
    task: Option<Task<()>>,
    error: Option<String>,
    graph: Option<diagram::Graph>,
    preview: Option<Entity<Editor>>,
    batch: Option<import::Batch>,
    status: Option<String>,
    scale: f32,
    scroll: ScrollHandle,
}

impl SchemaView {
    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task.is_some() {
            return;
        }
        self.batch = None;
        self.preview = None;
        self.error = None;
        self.status = None;
        self.graph = None;
        let selected = self.selected.take();
        self.tables = Default::default();
        self.scroll.set_offset(point(px(0.), px(0.)));
        let mode = self.mode;
        let bound = BoundSource::new(self.panel.clone(), self.source.clone(), cx);
        let other = self
            .comparison
            .clone()
            .map(|source| BoundSource::new(self.panel.clone(), source, cx));
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result: Result<Loaded> = async {
                let bound = bound?;
                if mode == Mode::Import {
                    return Ok(Loaded::Tables(bound.catalog(cx).await?));
                }
                let left = bound.snapshot(cx).await?;
                if mode == Mode::Diagram {
                    let graph = cx
                        .background_spawn(async move { diagram::Graph::new(left) })
                        .await;
                    cx.update(|_, cx| bound.check(cx))??;
                    return Ok(Loaded::Diagram(graph));
                }
                let other = other.context("Select another connected data source")??;
                let right = other.snapshot(cx).await?;
                let (count, text) = cx
                    .background_spawn(async move { compare(left, right) })
                    .await?;
                cx.update(|_, cx| {
                    bound.check(cx)?;
                    other.check(cx)
                })??;
                Ok(Loaded::Diff(count, text))
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                match result {
                    Ok(Loaded::Tables(tables)) => {
                        this.selected = selected.filter(|name| tables.contains(name));
                        this.tables = tables.into();
                    }
                    Ok(Loaded::Diagram(graph)) => this.graph = Some(graph),
                    Ok(Loaded::Diff(count, text)) => {
                        if count == 0 {
                            this.status = Some(t("No schema differences").into());
                        } else {
                            this.status = Some(format!("{} {count}", t("Differences")));
                            this.preview = Some(preview(text, window, cx));
                        }
                    }
                    Err(error) => this.error = Some(t(&error.to_string()).to_owned()),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn comparison_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.weak_entity();
        let panel = self.panel.clone();
        let id = self.source.id;
        let label = self
            .comparison
            .as_ref()
            .map(target)
            .unwrap_or_else(|| t("Select another connected data source").into());
        PopoverMenu::new("schema-target")
            .trigger_with_tooltip(
                Button::new("choose-source", label)
                    .end_icon(Icon::new(IconName::ChevronDown))
                    .disabled(self.task.is_some()),
                Tooltip::text(
                    self.comparison
                        .as_ref()
                        .map(crate::connection_target)
                        .unwrap_or_else(|| t("Select another connected data source").to_owned()),
                ),
            )
            .menu(move |window, cx| {
                let candidates = panel
                    .read(cx)
                    .sources
                    .iter()
                    .filter_map(|saved| panel.read(cx).active_connection(saved.source.id))
                    .map(|connection| connection.session.source())
                    .filter(|source| {
                        source.id != id
                            && source.engine.is_sql()
                            && !source.lists_databases()
                            && panel.read(cx).session(source).is_ok()
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    if candidates.is_empty() {
                        return menu.header(t("Connect another SQL data source first"));
                    }
                    for other in candidates {
                        let view = view.clone();
                        menu = menu.entry(
                            crate::connection_target(&other),
                            None,
                            move |window, cx| {
                                view.update(cx, |this, cx| {
                                    this.comparison = Some(other.clone());
                                    this.refresh(window, cx);
                                })
                                .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.task.is_some();
        h_flex()
            .w_full()
            .flex_none()
            .flex_wrap()
            .gap_1()
            .px_2()
            .py_1()
            .bg(cx.theme().colors().panel_background)
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                Icon::new(self.mode.icon())
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                div()
                    .id("schema-source")
                    .max_w(rems(18.))
                    .min_w_0()
                    .overflow_hidden()
                    .child(
                        Label::new(target(&self.source))
                            .truncate()
                            .size(LabelSize::Small),
                    )
                    .tooltip(Tooltip::text(crate::connection_target(&self.source))),
            )
            .when(self.mode == Mode::Compare, |bar| {
                bar.child(Icon::new(IconName::ArrowRight).size(IconSize::Small))
                    .child(self.comparison_menu(cx))
            })
            .when(self.mode == Mode::Import, |bar| {
                bar.child(self.import_controls(cx))
            })
            .child(div().flex_1())
            .when(busy, |bar| bar.child(SpinnerLabel::new()))
            .when(self.mode == Mode::Diagram, |bar| {
                bar.child(self.zoom_controls(cx))
            })
            .when(
                self.preview.is_some() && self.mode == Mode::Compare,
                |bar| {
                    bar.child(
                        IconButton::new("copy-diff", IconName::Copy)
                            .aria_label(t("Copy differences"))
                            .tooltip(Tooltip::text(t("Copy differences")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(preview) = &this.preview {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        preview.read(cx).text(cx),
                                    ));
                                }
                            })),
                    )
                },
            )
            .when(!busy || self.mode == Mode::Import, |bar| {
                bar.child(
                    IconButton::new("schema-refresh", IconName::RotateCw)
                        .aria_label(t("Refresh"))
                        .tooltip(Tooltip::text(t("Refresh")))
                        .disabled(busy || self.mode == Mode::Compare && self.comparison.is_none())
                        .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx))),
                )
            })
            .when(busy && self.mode != Mode::Import, |bar| {
                bar.child(
                    IconButton::new("schema-stop", IconName::Close)
                        .aria_label(t("Stop"))
                        .tooltip(Tooltip::text(t("Stop")))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.task = None;
                            this.status = Some(t("Stopped").into());
                            cx.notify();
                        })),
                )
            })
    }
}

fn target(source: &Source) -> String {
    let address = if source.engine == database_core::Engine::Sqlite {
        std::path::Path::new(&source.database)
            .file_name()
            .and_then(|file| file.to_str())
            .unwrap_or(&source.database)
            .to_owned()
    } else {
        format!("{}:{}/{}", source.host, source.port, source.database)
    };
    format!("{} · {} · {address}", source.name, source.engine.label())
}

fn preview(text: String, window: &mut Window, cx: &mut App) -> Entity<Editor> {
    cx.new(|cx| {
        let mut editor = Editor::multi_line(window, cx);
        editor.set_show_edit_predictions(Some(false), window, cx);
        editor.set_minimap_visibility(MinimapVisibility::Disabled, window, cx);
        editor.set_show_git_diff_gutter(false, cx);
        editor.set_show_breakpoints(false, cx);
        editor.set_text(text, window, cx);
        editor.set_read_only(true);
        editor
    })
}

impl EventEmitter<()> for SchemaView {}
impl Focusable for SchemaView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Item for SchemaView {
    type Event = ();
    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        format!("{} · {}", self.source.name, self.mode.title()).into()
    }
    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(self.mode.icon()))
    }
    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(crate::connection_target(&self.source).into())
    }
    fn show_toolbar(&self) -> bool {
        false
    }
}
impl Render for SchemaView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let empty = self.task.is_none()
            && self.error.is_none()
            && self.status.is_none()
            && (self.mode == Mode::Import && self.tables.is_empty()
                || self.graph.as_ref().is_some_and(|graph| graph.is_empty()));
        v_flex()
            .size_full()
            .overflow_hidden()
            .track_focus(&self.focus)
            .bg(cx.theme().colors().editor_background)
            .child(self.toolbar(cx))
            .when_some(self.status.clone(), |view, status| {
                view.child(
                    div()
                        .px_3()
                        .py_2()
                        .child(Label::new(status).size(LabelSize::Small)),
                )
            })
            .when_some(self.error.clone(), |view, error| {
                view.child(div().p_3().child(Label::new(error).color(Color::Error)))
            })
            .when(empty, |view| {
                view.child(
                    div()
                        .p_3()
                        .child(Label::new(t("No tables found")).color(Color::Muted)),
                )
            })
            .children(self.mapping(cx))
            .when_some(self.preview.clone(), |view, preview| {
                view.child(div().flex_1().min_h_0().w_full().child(preview))
            })
            .when_some(self.graph.as_ref(), |view, graph| {
                view.child(self.diagram(graph, cx))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Connection, Saved, add_to_workspace, tests::Audit};
    use database_core::{Engine, Grant, Session};
    use gpui::{TestAppContext, VisualTestContext};

    fn approve(cx: &mut VisualTestContext, statement: &str, answer: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !cx.has_pending_prompt() && std::time::Instant::now() < deadline {
            cx.run_until_parked();
            std::thread::yield_now();
        }
        assert!(
            cx.pending_prompt()
                .is_some_and(|(_, text)| text.contains(statement))
        );
        cx.simulate_prompt_answer(answer);
    }

    async fn finish(view: &Entity<SchemaView>, cx: &mut VisualTestContext) {
        if let Some(task) = view.update(cx, |view, _| view.task.take()) {
            task.await;
        }
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn sqlite_diagram_diff_and_reviewed_import(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().expect("fixture");
        cx.executor().allow_parking();
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            cx.set_global(db::AppDatabase::test_new());
            cx.set_global(Audit(directory.path().join("audit")));
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            gpui_tokio::init(cx);
        });
        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (multi, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        workspace.update_in(cx, add_to_workspace);
        cx.run_until_parked();
        let panel = workspace
            .read_with(cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
            .expect("panel");
        let fixture = |name: &str, cx: &mut VisualTestContext| {
            let file = directory.path().join(format!("{name}.sqlite"));
            std::fs::File::create_new(&file).expect("SQLite file");
            let source = Source {
                route: Default::default(),
                name: name.into(),
                engine: Engine::Sqlite,
                host: String::new(),
                port: 0,
                user: String::new(),
                tls: false.into(),
                ca_cert: String::new(),
                read_only: false,
                production: false,
                database: file.to_string_lossy().into_owned(),
                id: Uuid::new_v4(),
            };
            panel.update(cx, |panel, _| {
                panel.sources.push(Saved {
                    source: source.clone(),
                    credential: false,
                    group: String::new(),
                });
                panel.connections.insert(
                    source.id,
                    Connection {
                        columns: Default::default(),
                        revision: Uuid::new_v4(),
                        session: Session::new(source.clone(), Grant::None),
                        page: Page::default(),
                        filter: String::new(),
                    },
                );
            });
            source
        };
        let left = fixture("left", cx);
        let right = fixture("right", cx);
        assert_eq!(target(&left), "left · SQLite · left.sqlite");
        assert!(crate::connection_target(&left).contains(&left.database));
        let query = |source: &Source, text: &str, cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                DatabasePanel::run(
                    panel.clone(),
                    source.clone(),
                    Operation::Query(text.into()),
                    window,
                    cx,
                )
            })
        };
        for (source, sql) in [
            (
                &left,
                "CREATE TABLE author(id INTEGER PRIMARY KEY, name TEXT)",
            ),
            (
                &left,
                "CREATE TABLE books(id INTEGER PRIMARY KEY, author_id INTEGER REFERENCES author(id))",
            ),
            (&left, "CREATE INDEX by_author ON books(author_id)"),
            (
                &right,
                "CREATE TABLE author(id INTEGER PRIMARY KEY, name TEXT, country TEXT)",
            ),
        ] {
            let task = query(source, sql, cx);
            approve(cx, sql, "Apply once");
            task.await.expect("fixture DDL");
        }
        let item = |mode, cx: &mut VisualTestContext| {
            cx.update(|window, cx| open(panel.clone(), left.clone(), mode, window, cx));
            workspace
                .read_with(cx, |workspace, cx| {
                    workspace.active_item_as::<SchemaView>(cx)
                })
                .expect("native schema tab")
        };
        let diagram = item(Mode::Diagram, cx);
        finish(&diagram, cx).await;
        diagram.read_with(cx, |view, _| {
            assert_eq!(view.graph.as_ref().expect("graph").edge_count(), 1)
        });
        let compare = item(Mode::Compare, cx);
        compare.update_in(cx, |view, window, cx| {
            view.comparison = Some(right.clone());
            view.refresh(window, cx);
        });
        finish(&compare, cx).await;
        let changes = compare.read_with(cx, |view, cx| {
            view.preview.as_ref().expect("diff").read(cx).text(cx)
        });
        assert!(
            changes.contains("+ column \"country\"") && changes.contains("- index \"by_author\"")
        );
        let import = item(Mode::Import, cx);
        finish(&import, cx).await;
        let file = directory.path().join("authors.csv");
        for (answer, expected, content) in [
            ("Cancel", 0, "id,name\n1,first\n2,second"),
            ("Apply once", 2, "id,name\n1,first\n2,second"),
            ("Apply once", 2, "id,name\n3,new\n2,conflict"),
        ] {
            std::fs::write(&file, content).expect("CSV file");
            import.update_in(cx, |view, window, cx| {
                assert!(view.tables.iter().any(|name| name == "author"));
                view.selected = Some("author".into());
                view.choose_file(window, cx);
            });
            cx.simulate_path_prompt_response(|_| Some(vec![file.clone()]));
            finish(&import, cx).await;
            let preview = import.read_with(cx, |view, cx| {
                view.preview.as_ref().expect("preview").read(cx).text(cx)
            });
            import.update_in(cx, |view, window, cx| view.submit(window, cx));
            approve(cx, &preview, answer);
            finish(&import, cx).await;
            let rows = query(&left, "SELECT id FROM author", cx)
                .await
                .expect("check imported rows");
            assert_eq!(rows.rows.len(), expected);
        }
        let mut contents = String::from("id,name\n");
        for id in 100..203 {
            contents.push_str(&format!("{id},row{id}\n"));
        }
        std::fs::write(&file, contents).expect("multi-batch file");
        import.update_in(cx, |view, window, cx| view.choose_file(window, cx));
        cx.simulate_path_prompt_response(|_| Some(vec![file.clone()]));
        finish(&import, cx).await;
        for (pass, expected) in [102, 105].into_iter().enumerate() {
            let text = import.read_with(cx, |view, cx| {
                view.preview
                    .as_ref()
                    .expect("SQL preview")
                    .read(cx)
                    .text(cx)
            });
            assert_eq!(text.contains("row202"), pass == 1);
            import.update_in(cx, |view, window, cx| view.submit(window, cx));
            approve(cx, &text, "Apply once");
            finish(&import, cx).await;
            assert_eq!(
                query(&left, "SELECT COUNT(*) FROM author", cx)
                    .await
                    .expect("read total")
                    .rows,
                vec![vec![Some(expected.to_string())]]
            );
        }
        let json = directory.path().join("authors.json");
        std::fs::write(&json, r#"[{"id":3,"name":"third"}]"#).expect("JSON fixture");
        import.update_in(cx, |view, window, cx| view.choose_file(window, cx));
        cx.simulate_path_prompt_response(|_| Some(vec![json]));
        finish(&import, cx).await;
        assert!(import.read_with(cx, |view, _| view.batch.is_some()));
        panel.update(cx, |panel, _| {
            let connection = panel
                .connections
                .get_mut(&left.id)
                .expect("live connection");
            connection.session.close();
            connection.session = Session::new(left.clone(), Grant::None);
        });
        import.update_in(cx, |view, window, cx| view.submit(window, cx));
        assert!(!cx.has_pending_prompt());
        assert!(import.read_with(cx, |view, _| view.error.is_some() && view.batch.is_none()));
        let rows = query(&left, "SELECT id FROM author", cx)
            .await
            .expect("closed preview");
        assert_eq!(rows.rows.len(), 105);

        std::fs::write(&file, "id,name\n4,fourth").expect("new CSV");
        import.update_in(cx, |view, window, cx| view.choose_file(window, cx));
        cx.simulate_path_prompt_response(|_| Some(vec![file]));
        finish(&import, cx).await;
        let statement = import.read_with(cx, |view, cx| {
            view.preview
                .as_ref()
                .expect("fresh preview")
                .read(cx)
                .text(cx)
        });
        for sql in [
            "ALTER TABLE author RENAME TO original_author",
            "CREATE TABLE author(id INTEGER PRIMARY KEY, name TEXT)",
        ] {
            let task = query(&left, sql, cx);
            approve(cx, sql, "Apply once");
            task.await.expect("replace table on another connection");
        }
        import.update_in(cx, |view, window, cx| view.submit(window, cx));
        approve(cx, &statement, "Apply once");
        finish(&import, cx).await;
        let rows = query(&left, "SELECT id FROM author", cx)
            .await
            .expect("replacement rows");
        assert!(
            rows.rows.is_empty(),
            "An import must never write into a replacement table"
        );
    }

    #[test]
    fn incomplete_metadata_must_not_produce_a_diff() {
        let mut page = Page::new(&["kind", "name", "definition"]);
        page.truncated = true;
        assert!(table_names(&page).is_err());
        assert!(Table::parse("books".into(), page).is_err());
    }
}
