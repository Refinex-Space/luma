mod connection;
mod console;
mod external;
mod integration;
mod schema;
#[cfg(test)]
mod tests;
mod tree;

use anyhow::{Context as _, Result, anyhow, ensure};
use database_core::{Actor, Engine, Grant, Operation, Page, Request, Session, Source};
use db::kvp::KeyValueStore;
use editor::{Editor, EditorEvent};
use futures::{FutureExt as _, future::Shared};
use gpui::{
    Action, AnyWindowHandle, Entity, EntityId, EventEmitter, FocusHandle, Focusable, Global,
    PromptLevel, Task, WeakEntity, actions,
};
use gpui_tokio::Tokio;
use serde::{Deserialize, Serialize};
use settings::{IntoGpui, RegisterSetting, Settings};

use connection::Form;
use std::collections::HashMap;
use ui::{Tooltip, prelude::*, t};
use util::ResultExt as _;
use uuid::Uuid;
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};
use zeroize::Zeroizing;

#[derive(Clone, Debug, PartialEq, RegisterSetting)]
struct DatabaseSettings {
    button: bool,
    dock: DockPosition,
    width: Pixels,
}

impl Settings for DatabaseSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let panel = content.database_panel.clone().unwrap_or_default();
        Self {
            button: panel.button.unwrap_or(true),
            dock: if panel.dock == Some(settings::DockPosition::Right) {
                DockPosition::Right
            } else {
                DockPosition::Left
            },
            width: panel
                .default_width
                .map(IntoGpui::into_gpui)
                .unwrap_or(px(310.)),
        }
    }
}

actions!(
    database,
    [
        /// Toggles the Database panel.
        ToggleFocus,
        /// Adds a data source to the current workspace.
        NewDataSource,
    ]
);

pub(crate) fn connection_target(source: &Source) -> String {
    let name = &source.name;
    let tag = source.id.as_simple().to_string();
    let short = tag.get(..8).unwrap_or(&tag);
    let address = if source.engine == Engine::Sqlite {
        source.database.clone()
    } else {
        let user = if source.user.is_empty() {
            String::new()
        } else {
            format!("{}@", source.user)
        };
        format!("{user}{}:{}/{}", source.host, source.port, source.database)
    };
    let route = match &source.route {
        database_core::Route::Direct => String::new(),
        database_core::Route::Ssh { host, port, user } => format!("SSH {user}@{host}:{port} → "),
        database_core::Route::Cluster { peers } => format!("Cluster [{peers}] → "),
    };
    format!("{name} · {route}{address} · #{short}")
}

struct ImportReview {
    object: String,
    expected: Page,
    count: u64,
}

fn credentials(_cx: &App) -> std::sync::Arc<dyn credentials_provider::CredentialsProvider> {
    #[cfg(test)]
    if let Some(test) = _cx.try_global::<zed_credentials_provider::ZedCredentialsProvider>() {
        return test.0.clone();
    }
    zed_credentials_provider::system_keychain()
}

#[derive(Default)]
struct Windows(HashMap<EntityId, (AnyWindowHandle, WeakEntity<DatabasePanel>)>);
impl Global for Windows {}

#[derive(Clone, Serialize, Deserialize)]
struct Saved {
    source: Source,
    credential: bool,
    group: String,
}

type ColumnLookup = Shared<Task<Result<Vec<(String, String)>, String>>>;

type CatalogLookup = Shared<Task<Result<std::sync::Arc<Page>, String>>>;

struct Connection {
    columns: indexmap::IndexMap<String, ColumnLookup>,
    revision: Uuid,
    session: Session,
    page: Page,
    filter: String,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.session.close();
    }
}

pub struct DatabasePanel {
    workspace: WeakEntity<Workspace>,
    focus: FocusHandle,
    storage_key: String,
    sources: Vec<Saved>,
    connections: HashMap<Uuid, Connection>,
    routines: HashMap<Uuid, Page>,
    routine_job: Option<Task<()>>,
    catalogs: HashMap<Uuid, (Uuid, CatalogLookup)>,
    results: std::collections::VecDeque<integration::CachedPage>,
    selected: Option<Uuid>,
    search: Option<Entity<Editor>>,
    source_filter: Option<Entity<Editor>>,
    form: Option<Form>,
    status: Option<(String, Color)>,
    loading: bool,
    saving: bool,
    refresh: Option<Task<()>>,
    fs: std::sync::Arc<dyn fs::Fs>,
}

pub fn add_to_workspace(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if !workspace.project().read(cx).is_local() {
        return;
    }
    let project = workspace.project().entity_id();
    let storage_key = format!(
        "luma.database.v1.{}",
        workspace.database_id().map(i64::from).unwrap_or_default()
    );
    let fs = workspace.project().read(cx).fs().clone();
    let panel = cx.new(|cx| DatabasePanel {
        workspace: workspace.weak_handle(),
        focus: cx.focus_handle(),
        storage_key: storage_key.clone(),
        sources: Vec::new(),
        connections: HashMap::new(),
        routines: HashMap::new(),
        routine_job: None,
        catalogs: HashMap::new(),
        results: Default::default(),
        selected: None,
        search: None,
        source_filter: None,
        form: None,
        status: None,
        loading: true,
        saving: false,
        refresh: None,
        fs,
    });
    cx.set_global(agent::DatabaseBridge(integration::dispatch));
    let windows = &mut cx.default_global::<Windows>().0;
    windows.retain(|_, (_, panel)| panel.upgrade().is_some());
    windows.insert(project, (window.window_handle(), panel.downgrade()));
    let store = KeyValueStore::global(cx);
    let load = cx.background_spawn(async move {
        let json = store.read_kvp(&storage_key)?.unwrap_or_else(|| "[]".into());
        let sources: Vec<Saved> = serde_json::from_str(&json)?;
        ensure!(
            sources.len() <= 256 && sources.iter().all(|item| item.source.validate().is_ok()),
            "Invalid source list"
        );
        anyhow::Ok(sources)
    });
    panel.update(cx, |_, cx| {
        cx.spawn(async move |panel, cx| {
            let loaded = load.await;
            panel
                .update(cx, |panel, cx| {
                    match loaded {
                        Ok(sources) => {
                            panel.sources = sources;
                            panel.loading = false;
                        }
                        Err(_) => panel.error(t("Cannot load saved data sources")),
                    }
                    cx.notify();
                })
                .log_err();
        })
        .detach()
    });
    workspace.add_panel(panel, window, cx);
    workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
        workspace.toggle_panel_focus::<DatabasePanel>(window, cx);
    });
    workspace.register_action(|workspace, _: &NewDataSource, window, cx| {
        if let Some(panel) = workspace.focus_panel::<DatabasePanel>(window, cx) {
            panel.update(cx, |panel, cx| panel.edit(None, false, window, cx));
        }
    });
}

impl DatabasePanel {
    fn error(&mut self, message: &str) {
        self.status = Some((message.to_owned(), Color::Error));
    }

    fn session(&self, source: &Source) -> Result<(Session, bool)> {
        let connection = self
            .connections
            .get(&source.id)
            .context(t("Connect the data source first"))?;
        let saved = self
            .sources
            .iter()
            .find(|saved| &saved.source == connection.session.configured_source())
            .context(t("Data source changed. Reopen the console"))?;
        ensure!(
            connection.session.active() && connection.session.source() == source,
            "Database session closed"
        );
        Ok((connection.session.clone(), saved.credential))
    }

    fn catalog(
        panel: Entity<Self>,
        source: Source,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<std::sync::Arc<Page>>> {
        let Ok((session, credential)) = panel.read(cx).session(&source) else {
            return Task::ready(Err(anyhow!("Database session closed")));
        };
        let id = source.id;
        if !source.engine.is_sql() {
            return Task::ready(Err(anyhow!("SQL catalog required")));
        }
        let Some((revision, lookup)) = panel.update(cx, |panel, cx| {
            let connection = panel.connections.get(&id)?;
            let revision = connection.revision;
            if let Some((version, lookup)) = panel.catalogs.get(&id)
                && *version == revision
            {
                return Some((revision, lookup.clone()));
            }
            let active = session.clone();
            let lookup = window
                .spawn(cx, async move |cx| {
                    let mut catalog = Page::new(&["name", "type"]);
                    let mut cursor = 0;
                    let mut bytes = 0usize;
                    loop {
                        if !active.active() {
                            return Err("Database session closed".to_string());
                        }
                        let request = Operation::Catalog {
                            filter: String::new(),
                            cursor,
                        };
                        let page = cx
                            .update(|window, cx| {
                                Self::execute(
                                    active.clone(),
                                    credential,
                                    None,
                                    request,
                                    Actor::User,
                                    false,
                                    window,
                                    cx,
                                )
                            })
                            .map_err(|_| "Database window closed".to_string())?
                            .await
                            .map_err(|error| error.to_string())?;
                        bytes += page
                            .rows
                            .iter()
                            .flatten()
                            .flatten()
                            .map(String::len)
                            .sum::<usize>();
                        if bytes > 2 * 1024 * 1024 || catalog.rows.len() + page.rows.len() > 10_000
                        {
                            catalog.truncated = true;
                            break;
                        }
                        catalog.rows.extend(page.rows);
                        catalog.next = page.next;
                        catalog.truncated |= page.truncated;
                        let Some(next) = page.next else { break };
                        if next <= cursor || catalog.rows.len() >= 10_000 {
                            catalog.truncated = true;
                            break;
                        }
                        cursor = next;
                    }
                    Ok(std::sync::Arc::new(catalog))
                })
                .shared();
            panel.catalogs.insert(id, (revision, lookup.clone()));
            Some((revision, lookup))
        }) else {
            return Task::ready(Err(anyhow!("Database session closed")));
        };
        let panel = panel.downgrade();
        cx.spawn(async move |cx| {
            let result = lookup.await;
            panel.update(cx, |panel, _| {
                ensure!(
                    session.active()
                        && panel
                            .connections
                            .get(&id)
                            .is_some_and(|c| c.revision == revision),
                    "Stale catalog"
                );
                if result.is_err() {
                    panel.catalogs.remove(&id);
                }
                result.map_err(anyhow::Error::msg)
            })?
        })
    }

    fn known_objects(&self, source: &Source) -> Option<&Page> {
        let connection = self.connections.get(&source.id)?;
        if !connection.session.active() || connection.session.source() != source {
            return None;
        }
        if let Some((revision, task)) = self.catalogs.get(&source.id)
            && *revision == connection.revision
            && let Some(Ok(page)) = task.peek()
        {
            return Some(page);
        }
        Some(&connection.page)
    }

    fn object_names(&self, source: &Source) -> Vec<String> {
        self.known_objects(source)
            .into_iter()
            .flat_map(|page| &page.rows)
            .filter_map(|row| row.first()?.clone())
            .collect()
    }

    fn view_names(&self, source: &Source) -> std::collections::BTreeSet<String> {
        self.known_objects(source)
            .into_iter()
            .flat_map(|page| &page.rows)
            .filter_map(|row| {
                row.get(1)?
                    .as_deref()?
                    .eq_ignore_ascii_case("view")
                    .then(|| row.first()?.clone())
                    .flatten()
            })
            .collect()
    }

    fn columns(
        panel: Entity<Self>,
        source: Source,
        table: String,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<(String, String)>>> {
        let Ok((session, credential)) = panel.read(cx).session(&source) else {
            return Task::ready(Err(anyhow!("Database session closed")));
        };
        if !source.engine.is_sql()
            || !panel.read(cx).known_objects(&source).is_some_and(|page| {
                page.rows
                    .iter()
                    .any(|row| row.first().and_then(Option::as_ref) == Some(&table))
            })
        {
            return Task::ready(Ok(Vec::new()));
        }
        let id = source.id;
        let Some((revision, lookup)) = panel.update(cx, |panel, cx| {
            let connection = panel.connections.get_mut(&id)?;
            let revision = connection.revision;
            if let Some(cached) = connection.columns.get(&table) {
                return Some((revision, cached.clone()));
            }
            let describe = Self::execute(
                session.clone(),
                credential,
                None,
                Operation::Describe(table.clone()),
                Actor::User,
                false,
                window,
                cx,
            );
            let lookup = cx
                .spawn(async move |_, _| {
                    let page = describe.await.map_err(|error| error.to_string())?;
                    if page.truncated || page.next.is_some() {
                        return Err("Incomplete column metadata".into());
                    }
                    Ok(page
                        .rows
                        .into_iter()
                        .filter_map(|row| {
                            let mut cells = row.into_iter();
                            if cells.next()?? != "column" {
                                return None;
                            }
                            let name = cells.next()??;
                            let definition = cells.next().flatten().unwrap_or_default();
                            Some((name, definition.chars().take(128).collect()))
                        })
                        .collect::<Vec<_>>())
                })
                .shared();
            if connection.columns.len() >= 32 {
                connection.columns.shift_remove_index(0);
            }
            connection.columns.insert(table.clone(), lookup.clone());
            Some((revision, lookup))
        }) else {
            return Task::ready(Err(anyhow!("Database session closed")));
        };
        let panel = panel.downgrade();
        cx.spawn(async move |cx| {
            let result = lookup.await;
            panel.update(cx, |panel, _| {
                let connection = panel
                    .connections
                    .get_mut(&id)
                    .context("Database session closed")?;
                ensure!(
                    session.active() && connection.revision == revision,
                    "Stale column metadata"
                );
                if result.is_err() {
                    connection.columns.shift_remove(&table);
                }
                result.map_err(anyhow::Error::msg)
            })?
        })
    }

    fn run(
        panel: Entity<Self>,
        source: Source,
        op: Operation,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Page>> {
        let Ok((session, credential)) = panel.read(cx).session(&source) else {
            return Task::ready(Err(anyhow!(t("Data source changed or disconnected"))));
        };
        Self::execute(
            session,
            credential,
            None,
            op,
            Actor::User,
            false,
            window,
            cx,
        )
    }

    fn execute(
        session: Session,
        credential: bool,
        password: Option<Zeroizing<String>>,
        operation: Operation,
        actor: Actor,
        change: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Page>> {
        Self::dispatch_request(
            session, credential, password, operation, actor, change, None, None, window, cx,
        )
    }

    fn run_console(
        panel: Entity<Self>,
        source: Source,
        op: Operation,
        console: database_core::SqlConsole,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Page>> {
        let Ok((session, credential)) = panel.read(cx).session(&source) else {
            return Task::ready(Err(anyhow!(t("Data source changed or disconnected"))));
        };
        Self::dispatch_request(
            session,
            credential,
            None,
            op,
            Actor::User,
            false,
            Some(console),
            None,
            window,
            cx,
        )
    }

    fn run_import(
        panel: Entity<Self>,
        source: Source,
        statement: String,
        object: String,
        expected: Page,
        expected_count: u64,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Page>> {
        let Ok((session, credential)) = panel.read(cx).session(&source) else {
            return Task::ready(Err(anyhow!(t("Data source changed or disconnected"))));
        };
        let import = ImportReview {
            object,
            expected,
            count: expected_count,
        };
        Self::dispatch_request(
            session,
            credential,
            None,
            Operation::Query(statement),
            Actor::User,
            false,
            None,
            Some(import),
            window,
            cx,
        )
    }

    fn dispatch_request(
        session: Session,
        credential: bool,
        password: Option<Zeroizing<String>>,
        operation: Operation,
        actor: Actor,
        change: bool,
        console: Option<database_core::SqlConsole>,
        import: Option<ImportReview>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Page>> {
        let source = session.source().clone();
        let provider = credentials(cx);
        let app = cx.to_async();
        #[cfg(test)]
        let audit = cx.global::<tests::Audit>().0.clone();
        #[cfg(not(test))]
        let audit = paths::database_dir().join("database-audit.log");
        let prepared = Tokio::spawn_result(
            cx,
            Request::prepare(session.clone(), actor, operation, audit),
        );
        window.spawn(cx, async move |cx| {
            let request = prepared.await?;
            let request = if let Some(import) = import {
                request.with_import(import.object, import.expected, import.count)?
            } else {
                request
            };
            let write = request.risk().changes();
            if actor != Actor::User {
                ensure!(change == write, "Use the correct database operation");
            }
            let approved = if write {
                let text = match request.operation() {
                    Operation::Query(text) => text.clone(),
                    Operation::Edit {
                        object,
                        original,
                        column,
                        value,
                    } => {
                        let operation = if let Some(column) = column {
                            format!(
                                "UPDATE {object} SET {column} = {}",
                                serde_json::to_string(value)?
                            )
                        } else {
                            format!("DELETE FROM {object}")
                        };
                        format!(
                            "{operation}\n{}\n{}",
                            t("Only if this row is unchanged"),
                            serde_json::to_string(original)?
                        )
                    }
                    _ => return Err(anyhow!("Invalid change")),
                };
                let origin = if actor == Actor::User {
                    t("Query Console")
                } else {
                    t("Agent")
                };
                let target = connection_target(&source);
                let risk = if request.risk() == database_core::Risk::Schema {
                    t("Schema change")
                } else {
                    t("Data change")
                };
                let message = format!(
                    "{origin} · {} · {risk}\n{target}\n{}\n\n{text}",
                    source.engine.label(),
                    t("This change may be irreversible.")
                );
                let response = cx.update(|window, cx| {
                    window.prompt(
                        PromptLevel::Critical,
                        t("Review database change"),
                        Some(&message),
                        &[t("Cancel"), t("Apply once")],
                        cx,
                    )
                })?;
                response.await == Ok(1)
            } else {
                false
            };
            let secret = if let Some(password) = password {
                password
            } else if credential && (!write || approved) {
                let stored = provider
                    .read_credentials(&session.configured_source().credential_key(), &app)
                    .await
                    .map_err(|_| anyhow!(t("Cannot read system credentials")))?
                    .context(t("Saved credential missing. Edit the data source"))?;
                Zeroizing::new(
                    String::from_utf8(stored.1)
                        .map_err(|_| anyhow!(t("Invalid credential encoding")))?,
                )
            } else {
                Zeroizing::new(String::new())
            };
            ensure!(session.active(), "Database session closed");
            let task = cx.update(|_, cx| {
                Tokio::spawn_result(cx, async move {
                    match console {
                        Some(console) => request.execute_console(secret, approved, console).await,
                        None => request.execute(secret, approved).await,
                    }
                })
            })?;
            let page = task.await?;
            ensure!(session.active(), "Database session closed");
            Ok(page)
        })
    }

    fn connect(
        &mut self,
        source: Source,
        filter: String,
        cursor: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = source.id;
        let session = if let Some(current) = self.connections.get(&id) {
            if current.session.source() != &source {
                return;
            }
            current.session.clone()
        } else {
            Session::new(source, Grant::None)
        };
        self.load_catalog(session, filter, cursor, window, cx);
    }

    fn switch_database(
        &mut self,
        source: &Source,
        database: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Ok((current, _)) = self.session(source) else {
            return;
        };
        if !database.is_empty()
            && !self.connections.get(&source.id).is_some_and(|connection| {
                source.lists_databases()
                    && connection
                        .page
                        .rows
                        .iter()
                        .any(|row| row.first().and_then(Option::as_ref) == Some(&database))
            })
        {
            return;
        }
        match current.select_database(database) {
            Ok(session) => self.load_catalog(session, String::new(), 0, window, cx),
            Err(error) => {
                self.error(t(&error.to_string()));
                cx.notify();
            }
        }
    }

    fn load_catalog(
        &mut self,
        session: Session,
        filter: String,
        cursor: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = session.source().id;
        let Some(saved) = self
            .sources
            .iter()
            .find(|s| &s.source == session.configured_source())
        else {
            return;
        };
        let previous = self.connections.get(&id).map(|current| current.session.id);
        let job = Self::execute(
            session.clone(),
            saved.credential,
            None,
            Operation::Catalog {
                filter: filter.clone(),
                cursor,
            },
            Actor::User,
            false,
            window,
            cx,
        );
        self.status = Some((t("Loading objects…").into(), Color::Muted));
        self.selected = Some(id);
        self.refresh = Some(cx.spawn_in(window, async move |this, cx| {
            let result = job.await;
            this.update_in(cx, |this, window, cx| {
                if !session.active()
                    || this.selected != Some(id)
                    || this.connections.get(&id).map(|current| current.session.id) != previous
                    || !this
                        .sources
                        .iter()
                        .any(|s| &s.source == session.configured_source())
                {
                    return;
                }
                match result {
                    Ok(page) => {
                        if previous.is_some_and(|old| old != session.id) {
                            this.connections.remove(&id);
                            this.routines.remove(&id);
                            this.results.retain(|entry| entry.session.active());
                            if let Some(search) = &this.search {
                                search.update(cx, |editor, cx| editor.set_text("", window, cx));
                            }
                        }
                        let revision = Uuid::new_v4();
                        this.catalogs.remove(&id);
                        if session.source().engine.is_sql()
                            && !session.source().lists_databases()
                            && cursor == 0
                            && filter.is_empty()
                            && page.next.is_none()
                            && !page.truncated
                        {
                            let snapshot =
                                Task::ready(Ok(std::sync::Arc::new(page.clone()))).shared();
                            this.catalogs.insert(id, (revision, snapshot));
                        }
                        if let Some(connection) = this.connections.get_mut(&id) {
                            connection.columns.clear();
                            connection.revision = revision;
                            this.routines.remove(&id);
                            connection.page = page;
                            connection.filter = filter;
                        } else {
                            this.connections.insert(
                                id,
                                Connection {
                                    columns: Default::default(),
                                    revision,
                                    session,
                                    page,
                                    filter,
                                },
                            );
                        }
                        this.status = None;
                    }
                    Err(error) => this.error(t(&error.to_string())),
                }
                this.refresh = None;
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn disconnect(&mut self, id: Uuid) {
        self.connections.remove(&id);
        self.routines.remove(&id);
        self.catalogs.remove(&id);
        self.results.retain(|entry| entry.session.active());
        if self.selected == Some(id) {
            self.refresh = None;
            self.status = None;
            self.selected = None;
        }
    }
}

impl DatabasePanel {
    fn feedback(&self) -> impl IntoElement {
        div().when_some(
            self.status.clone().filter(|_| self.form.is_none()),
            |row, (message, color)| {
                row.p_2()
                    .child(Label::new(message).color(color).size(LabelSize::Small))
            },
        )
    }

    fn explorer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut list = v_flex()
            .id("sources")
            .min_h_0()
            .flex_1()
            .overflow_y_scroll()
            .px_1()
            .gap_1();
        let filter = self
            .source_filter
            .as_ref()
            .map(|editor| editor.read(cx).text(cx).to_lowercase())
            .unwrap_or_default();
        let mut last_group = None;
        let mut matched = false;
        for (index, saved) in self.sources.iter().enumerate() {
            if !filter.is_empty()
                && ![
                    &saved.group,
                    &saved.source.name,
                    saved.source.engine.label(),
                ]
                .iter()
                .any(|text| text.to_lowercase().contains(&filter))
            {
                continue;
            }
            matched = true;
            let id = saved.source.id;
            let selected = self.selected == Some(id);
            let connected = self.connections.get(&id);
            let source = connected
                .map(|current| current.session.source())
                .unwrap_or(&saved.source)
                .clone();
            if !saved.group.is_empty() && last_group != Some(&saved.group) {
                list = list.child(
                    div().px_2().pt_1().child(
                        Label::new(saved.group.clone())
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
                );
                last_group = Some(&saved.group);
            }
            let target = source.clone();
            let mut row = h_flex()
                .id(("source", index))
                .rounded_md()
                .w_full()
                .px_1()
                .h_7()
                .gap_1()
                .cursor_pointer()
                .hover(|row| row.bg(cx.theme().colors().element_hover))
                .when(selected, |row| row.bg(cx.theme().colors().element_selected))
                .child(
                    Icon::new(if selected {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(IconSize::Small),
                )
                .child(connection::engine_icon(source.engine, cx).size(IconSize::Small))
                .when(connected.is_some(), |row| {
                    row.child(
                        Icon::new(IconName::Circle)
                            .size(IconSize::Indicator)
                            .color(Color::Success),
                    )
                })
                .child(Label::new(source.name.clone()).truncate().flex_1())
                .child(
                    Label::new(source.engine.label())
                        .color(Color::Muted)
                        .size(LabelSize::XSmall),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.refresh = None;
                    this.status = None;
                    if let Some(search) = &this.search {
                        let text = this
                            .connections
                            .get(&id)
                            .map(|connection| connection.filter.clone())
                            .unwrap_or_default();
                        search.update(cx, |editor, cx| editor.set_text(text, window, cx));
                    }
                    if selected {
                        this.selected = None;
                    } else if this.connections.contains_key(&id) {
                        this.selected = Some(id);
                    } else {
                        this.connect(target.clone(), String::new(), 0, window, cx);
                    }
                    cx.notify();
                }));
            if source.production {
                row = row.child(
                    Label::new(t("Production"))
                        .color(Color::Warning)
                        .size(LabelSize::XSmall),
                );
            }
            let menu_panel = cx.entity();
            let sql_tools =
                connected.is_some() && source.engine.is_sql() && !source.lists_databases();
            let active_source = source.clone();
            let menu_source = saved.clone();
            let menu = move |window: &mut Window, cx: &mut App| {
                let edit = menu_panel.clone();
                let duplicate = menu_panel.clone();
                let remove = menu_panel.clone();
                let edit_source = menu_source.clone();
                let duplicate_source = menu_source.clone();
                let remove_source = menu_source.clone();
                ui::ContextMenu::build(window, cx, |menu, _, _| {
                    menu.entry(t("Edit data source"), None, move |window, cx| {
                        edit.update(cx, |panel, cx| {
                            panel.edit(Some(edit_source.clone()), false, window, cx)
                        });
                    })
                    .entry(t("Duplicate data source"), None, move |window, cx| {
                        duplicate.update(cx, |panel, cx| {
                            panel.edit(Some(duplicate_source.clone()), true, window, cx)
                        });
                    })
                    .when(sql_tools, |mut menu| {
                        menu = menu.separator();
                        for (label, mode, icon) in [
                            (t("ER Diagram"), schema::Mode::Diagram, IconName::GitGraph),
                            (t("Compare schemas"), schema::Mode::Compare, IconName::Diff),
                            (t("Import data"), schema::Mode::Import, IconName::File),
                        ] {
                            if mode == schema::Mode::Import
                                && (menu_source.source.production || menu_source.source.read_only)
                            {
                                continue;
                            }
                            let panel = menu_panel.clone();
                            let source = active_source.clone();
                            menu = menu.item(ui::ContextMenuEntry::new(label).icon(icon).handler(
                                move |window, cx| {
                                    schema::open(panel.clone(), source.clone(), mode, window, cx)
                                },
                            ));
                        }
                        menu
                    })
                    .separator()
                    .entry(
                        t("Remove data source"),
                        None,
                        move |window, cx| {
                            remove.update(cx, |panel, cx| {
                                panel.remove(remove_source.clone(), window, cx)
                            });
                        },
                    )
                })
            };
            list = list.child(
                ui::right_click_menu(("source-menu", index))
                    .trigger(move |_, _, _| row)
                    .menu(menu.clone()),
            );
            if !selected {
                continue;
            }
            let mut bar = h_flex().w_full().pl_3().pr_1().gap_1().flex_wrap();
            if let Some(connection) = connected {
                if !source.lists_databases() {
                    let target = source.clone();
                    let panel = cx.entity();
                    bar = bar
                        .child(
                            Button::new("console", t("Console"))
                                .start_icon(Icon::new(IconName::Terminal).size(IconSize::Small))
                                .label_size(LabelSize::Small)
                                .style(ButtonStyle::Filled)
                                .on_click(move |_, window, cx| {
                                    console::open(
                                        panel.clone(),
                                        target.clone(),
                                        Operation::Query(String::new()),
                                        None,
                                        window,
                                        cx,
                                    );
                                }),
                        )
                        .child(div().flex_1());
                    if !source.production {
                        let target = source.clone();
                        let (color, access) = match connection.session.grant() {
                            Grant::None => (Color::Muted, t("Database access for Agent")),
                            Grant::Metadata => (Color::Accent, t("Agent access · Metadata only")),
                            Grant::Data => (Color::Warning, t("Agent access · Includes data")),
                        };
                        bar = bar.child(
                            IconButton::new("grant", IconName::Sparkle)
                                .icon_color(color)
                                .aria_label(access)
                                .tooltip(Tooltip::text(access))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.grant(target.clone(), window, cx)
                                })),
                        );
                    }
                } else {
                    bar = bar
                        .child(Label::new(t("Databases")).size(LabelSize::Small))
                        .child(div().flex_1());
                }
                bar = bar.child(
                    IconButton::new("disconnect", IconName::Disconnected)
                        .aria_label(t("Disconnect"))
                        .tooltip(Tooltip::text(t("Disconnect")))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.disconnect(id);
                            cx.notify();
                        })),
                );
            }
            let target = source.clone();
            bar = bar
                .child(
                    IconButton::new("refresh", IconName::RefreshTitle)
                        .aria_label(t("Connect or refresh"))
                        .tooltip(Tooltip::text(t("Connect or refresh")))
                        .disabled(self.refresh.is_some())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let filter = this
                                .connections
                                .get(&id)
                                .map(|connection| connection.filter.clone())
                                .unwrap_or_default();
                            this.connect(target.clone(), filter, 0, window, cx)
                        })),
                )
                .child(
                    ui::PopoverMenu::new("source-actions")
                        .trigger_with_tooltip(
                            IconButton::new("actions", IconName::Ellipsis)
                                .aria_label(t("Data source options")),
                            Tooltip::text(t("Data source options")),
                        )
                        .menu(move |window, cx| Some(menu(window, cx)))
                        .anchor(gpui::Anchor::TopRight),
                );
            list = list.child(bar);

            if let Some(connection) = connected {
                if matches!(source.engine, Engine::Mysql | Engine::Mariadb)
                    && !source.lists_databases()
                {
                    let target = source.clone();
                    list = list.child(
                        h_flex()
                            .pl_3()
                            .pr_1()
                            .gap_1()
                            .child(
                                IconButton::new("all-databases", IconName::ChevronLeft)
                                    .aria_label(t("All databases"))
                                    .tooltip(Tooltip::text(t("All databases")))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.switch_database(&target, String::new(), window, cx);
                                    })),
                            )
                            .child(
                                Icon::new(IconName::Database)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(Label::new(source.database.clone()).truncate()),
                    );
                }
                if let Some(search) = &self.search {
                    let target = source.clone();
                    list = list.child(
                        h_flex()
                            .pl_4()
                            .pr_1()
                            .gap_1()
                            .child(connection::input(search, cx))
                            .child(
                                IconButton::new("filter", IconName::MagnifyingGlass)
                                    .tooltip(Tooltip::text(t("Filter objects")))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let filter = this
                                            .search
                                            .as_ref()
                                            .map(|editor| editor.read(cx).text(cx))
                                            .unwrap_or_default();
                                        this.connect(target.clone(), filter, 0, window, cx);
                                    })),
                            ),
                    );
                }
                list = list.child(self.objects(&source, connection, cx));
                if !source.lists_databases()
                    && matches!(
                        source.engine,
                        Engine::Mysql | Engine::Mariadb | Engine::Postgres
                    )
                {
                    list = list.child(self.routine_list(&source, cx));
                }
            }
        }
        v_flex()
            .flex_1()
            .min_h_0()
            .when_some(self.source_filter.as_ref(), |body, filter| {
                body.child(h_flex().px_2().pb_1().child(connection::input(filter, cx)))
            })
            .when(!matched, |body| {
                body.child(
                    div().px_2().child(
                        Label::new(t("No matching data sources"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
            })
            .child(list)
            .child(self.feedback())
    }
}

impl Render for DatabasePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.sources.len() < 2 {
            self.source_filter = None;
        } else if self.source_filter.is_none() {
            let filter = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text(t("Filter data sources"), window, cx);
                editor
            });
            cx.subscribe(&filter, |_, _, event, cx| {
                if matches!(event, EditorEvent::Edited { .. }) {
                    cx.notify();
                }
            })
            .detach();
            self.source_filter = Some(filter);
        }
        if self.search.is_none() && self.selected.is_some() {
            self.search = Some(cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text(t("Filter objects"), window, cx);
                editor
            }));
        }
        let panel = cx.entity();
        let mut header = h_flex()
            .w_full()
            .px_2()
            .h_9()
            .flex_none()
            .gap_1()
            .child(
                Label::new(t("Database"))
                    .size(LabelSize::Small)
                    .weight(gpui::FontWeight::SEMIBOLD),
            )
            .child(div().flex_1())
            .child(
                ui::PopoverMenu::new("new-connection")
                    .trigger_with_tooltip(
                        IconButton::new("create", IconName::Plus)
                            .aria_label(t("New data source"))
                            .disabled(self.loading || self.saving),
                        Tooltip::text(t("New data source")),
                    )
                    .menu(move |window, cx| Some(connection::new_menu(panel.clone(), window, cx)))
                    .anchor(gpui::Anchor::TopRight),
            );
        if let Some(saved) = self
            .selected
            .and_then(|id| self.sources.iter().find(|item| item.source.id == id))
            .or_else(|| self.sources.first())
            .cloned()
        {
            header = header.child(
                IconButton::new("manage", IconName::Settings)
                    .aria_label(t("Manage data sources"))
                    .tooltip(Tooltip::text(t("Manage data sources")))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.edit(Some(saved.clone()), false, window, cx)
                    })),
            );
        }
        let body = if self.loading {
            self.feedback().into_any_element()
        } else if self.sources.is_empty() {
            v_flex()
                .flex_1()
                .min_h_0()
                .id("database-start")
                .overflow_y_scroll()
                .child(connection::empty(cx.entity(), cx))
                .child(self.feedback())
                .into_any_element()
        } else {
            self.explorer(cx).into_any_element()
        };
        v_flex()
            .size_full()
            .overflow_hidden()
            .key_context("DatabasePanel")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "enter"
                    && !event.keystroke.modifiers.modified()
                    && let Some(search) = &this.search
                    && search.focus_handle(cx).is_focused(window)
                    && let Some(connection) = this.selected.and_then(|id| this.connections.get(&id))
                {
                    cx.stop_propagation();
                    this.connect(
                        connection.session.source().clone(),
                        search.read(cx).text(cx),
                        0,
                        window,
                        cx,
                    );
                }
            }))
            .child(header)
            .child(body)
    }
}

impl EventEmitter<PanelEvent> for DatabasePanel {}
impl Focusable for DatabasePanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Panel for DatabasePanel {
    fn persistent_name() -> &'static str {
        "DatabasePanel"
    }
    fn panel_key() -> &'static str {
        Self::persistent_name()
    }
    fn position(&self, _: &Window, cx: &App) -> DockPosition {
        DatabaseSettings::get_global(cx).dock
    }
    fn position_is_valid(&self, position: DockPosition) -> bool {
        position != DockPosition::Bottom
    }
    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            settings.database_panel.get_or_insert_default().dock = Some(position.into());
        });
        cx.notify();
    }
    fn default_size(&self, _: &Window, cx: &App) -> Pixels {
        DatabaseSettings::get_global(cx).width
    }
    fn min_size(&self, _: &Window, _: &App) -> Option<Pixels> {
        Some(px(240.))
    }
    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        DatabaseSettings::get_global(cx)
            .button
            .then_some(IconName::Database)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(t("Database"))
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }
    fn activation_priority(&self) -> u32 {
        8
    }
}
