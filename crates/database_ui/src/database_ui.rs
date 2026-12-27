mod admin;
mod connection;
mod console;
mod elastic_view;
mod external;
mod integration;
#[cfg(feature = "test-support")]
pub use integration::share_sqlite_fixture;
pub mod java_orm;
mod orm_catalog;
mod redis_key;
mod routine;
mod schema;
mod search;
mod sql_file;
mod table_design;
#[cfg(test)]
mod tests;
mod tree;

use anyhow::{Context as _, Result, anyhow, ensure};
use database_core::{Actor, Engine, Grant, Operation, Page, Request, Session, Source};
use db::kvp::KeyValueStore;
use editor::{Editor, EditorEvent};
use futures::{FutureExt as _, future::Shared};
use gpui::{
    Action, Entity, EventEmitter, FocusHandle, Focusable, PromptLevel, Task, WeakEntity, actions,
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
            dock: match panel.dock {
                Some(settings::DockPosition::Right) => DockPosition::Right,
                None if content
                    .workspace
                    .tool_windows
                    .as_ref()
                    .and_then(|tools| tools.sidebars)
                    .unwrap_or(true) =>
                {
                    DockPosition::Right
                }
                _ => DockPosition::Left,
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
        /// Searches object names and columns in a connected data source.
        SearchObjects,
        /// Reveals the selected database object in the tree.
        RevealSearchResult,
        /// Opens the selected database search result in a new tab.
        OpenSearchResultInNewTab,
        /// Searches selected SQL table columns for a value.
        SearchContents,
        /// Finds a loaded database object without contacting the server.
        FindInTree,
        /// Tests the current connection settings.
        TestConnection,
        /// Saves the current connection settings.
        SaveConnection,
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

enum Review {
    Resource(integration::Approval),
    Import {
        object: String,
        expected: Page,
        count: u64,
    },
    Schema {
        table: String,
        expected: Page,
    },
}

fn composing(editor: &Entity<Editor>, cx: &App) -> bool {
    editor
        .read(cx)
        .text_highlights(editor::HighlightKey::InputComposition, cx)
        .is_some_and(|(_, ranges)| !ranges.is_empty())
}

fn credentials(_cx: &App) -> std::sync::Arc<dyn credentials_provider::CredentialsProvider> {
    #[cfg(test)]
    if let Some(test) = _cx.try_global::<zed_credentials_provider::ZedCredentialsProvider>() {
        return test.0.clone();
    }
    zed_credentials_provider::system_keychain()
}

fn read_secret(session: &Session, credential: bool, cx: &App) -> Task<Result<Zeroizing<String>>> {
    let provider = credentials(cx);
    let session = session.clone();
    cx.spawn(async move |cx| {
        ensure!(session.active(), "Database session closed");
        if !credential {
            return Ok(Zeroizing::default());
        }
        let stored = provider
            .read_credentials(&session.configured_source().credential_key(), cx)
            .await
            .map_err(|_| anyhow!(t("Cannot read system credentials")))?
            .context(t("Saved credential missing. Edit the data source"))?;
        ensure!(session.active(), "Database session closed");
        Ok(Zeroizing::new(
            String::from_utf8(stored.1).map_err(|_| anyhow!(t("Invalid credential encoding")))?,
        ))
    })
}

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

struct QueryTarget {
    connection: Connection,
    owners: std::sync::Weak<Uuid>,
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
    query_targets: HashMap<Uuid, QueryTarget>,
    queries: WeakEntity<console::QueryWindows>,
    databases: HashMap<Uuid, tree::Databases>,
    expanded: HashMap<(Uuid, String, String), tree::Columns>,
    back: HashMap<Uuid, Vec<u64>>,
    cursors: HashMap<Uuid, u64>,
    routines: HashMap<(Uuid, String), tree::Routines>,
    catalogs: HashMap<Uuid, (Uuid, CatalogLookup)>,
    shares: Vec<integration::Share>,
    results: std::collections::VecDeque<integration::CachedPage>,
    selected: Option<Uuid>,
    navigation: tree::Navigation,
    search: Option<Entity<search::Search>>,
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
    let storage_key = format!(
        "luma.database.v1.{}",
        workspace.database_id().map(i64::from).unwrap_or_default()
    );
    let fs = workspace.project().read(cx).fs().clone();
    // The workspace owns closed query tabs. A panel-owned console would retain
    // the panel through Console::panel and keep its sessions alive after close.
    let queries = cx.new(|_| console::QueryWindows::default());
    let panel = cx.new(|cx| {
        let mut panel = DatabasePanel::new(
            workspace.weak_handle(),
            queries.downgrade(),
            storage_key.clone(),
            fs,
            cx,
        );
        panel.loading = true;
        panel
    });
    let owner = cx.entity();
    panel.update(cx, |_, cx| {
        cx.observe(&queries, |_, _, cx| cx.notify()).detach();
        cx.subscribe(&owner, |_, _, event, cx| {
            if matches!(
                event,
                workspace::Event::ItemAdded { .. }
                    | workspace::Event::ItemRemoved { .. }
                    | workspace::Event::ActiveItemChanged
            ) {
                cx.notify();
            }
        })
        .detach();
    });
    queries.update(cx, |registry, cx| {
        registry.restore_split(&storage_key, cx);
        cx.observe(&panel, |registry, panel, cx| registry.prune(&panel, cx))
            .detach();
    });
    cx.on_release(move |_, _| drop(queries)).detach();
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
    java_orm::register(workspace, &panel, cx);
    workspace.add_panel(panel, window, cx);
    workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
        workspace.toggle_panel_focus::<DatabasePanel>(window, cx);
    });
    workspace.register_action(|workspace, _: &NewDataSource, window, cx| {
        if let Some(panel) = workspace.focus_panel::<DatabasePanel>(window, cx) {
            panel.update(cx, |panel, cx| panel.edit(None, false, window, cx));
        }
    });
    workspace.register_action(|workspace, _: &SearchObjects, window, cx| {
        let focus = window.focused(cx);
        if let Some(panel) = workspace.focus_panel::<DatabasePanel>(window, cx) {
            panel.update(cx, |panel, cx| panel.show_search(false, focus, window, cx));
        }
    });
    workspace.register_action(|workspace, _: &SearchContents, window, cx| {
        let focus = window.focused(cx);
        if let Some(panel) = workspace.focus_panel::<DatabasePanel>(window, cx) {
            panel.update(cx, |panel, cx| panel.show_search(true, focus, window, cx));
        }
    });
}

impl DatabasePanel {
    fn new(
        workspace: WeakEntity<Workspace>,
        queries: WeakEntity<console::QueryWindows>,
        storage_key: String,
        fs: std::sync::Arc<dyn fs::Fs>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            queries,
            workspace,
            focus: cx.focus_handle(),
            storage_key,
            sources: Vec::new(),
            connections: HashMap::new(),
            query_targets: HashMap::new(),
            databases: HashMap::new(),
            expanded: HashMap::new(),
            back: HashMap::new(),
            cursors: HashMap::new(),
            routines: HashMap::new(),
            catalogs: HashMap::new(),
            shares: Vec::new(),
            results: Default::default(),
            selected: None,
            navigation: tree::Navigation::default(),
            search: None,
            source_filter: None,
            form: None,
            status: None,
            loading: false,
            saving: false,
            refresh: None,
            fs,
        }
    }

    fn error(&mut self, message: &str) {
        self.status = Some((message.to_owned(), Color::Error));
    }

    fn session(&self, source: &Source) -> Result<(Session, bool)> {
        ensure!(
            self.active_connection(source.id)
                .is_some_and(|connection| connection.session.source() == source),
            "Database session closed"
        );
        self.tree_session(source)
    }

    fn tree_session(&self, source: &Source) -> Result<(Session, bool)> {
        let connection = self
            .tree_connection(source)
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

    fn connection_for(&self, source: &Source) -> Option<&Connection> {
        self.query_targets
            .values()
            .map(|target| &target.connection)
            .find(|connection| connection.session.source() == source)
            .or_else(|| self.tree_connection(source))
    }

    fn cache_key(&self, source: &Source) -> Uuid {
        if matches!(source.engine, Engine::Mysql | Engine::Mariadb) {
            self.connection_for(source)
                .map_or(source.id, |target| target.session.id)
        } else {
            source.id
        }
    }

    fn connection_for_mut(&mut self, source: &Source) -> Option<&mut Connection> {
        self.query_targets
            .values_mut()
            .map(|target| &mut target.connection)
            .find(|connection| connection.session.source() == source)
            .or_else(|| self.databases.get_mut(&source.id)?.connection_mut(source))
            .or_else(|| {
                self.connections
                    .get_mut(&source.id)
                    .filter(|current| current.session.source() == source)
            })
    }

    fn query_session(&self, source: &Source) -> Result<(Session, bool)> {
        let root = self
            .connections
            .get(&source.id)
            .context("Database session closed")?;
        let (_, credential) = self.tree_session(root.session.source())?;
        let session = &self
            .connection_for(source)
            .context("Database session closed")?
            .session;
        ensure!(
            session.active() && session.configured_source() == root.session.configured_source(),
            "Database session closed"
        );
        Ok((session.clone(), credential))
    }

    // Native queries must survive navigation in the tree, but never become Agent targets.
    fn bind_query(&mut self, source: &Source) -> Result<std::sync::Arc<Uuid>> {
        let root = self
            .connections
            .get(&source.id)
            .context("Database session closed")?;
        self.tree_session(root.session.source())?;
        if !matches!(source.engine, Engine::Mysql | Engine::Mariadb) || source.lists_databases() {
            return Ok(std::sync::Arc::new(self.tree_session(source)?.0.id));
        }
        if let Some(existing) = self
            .query_targets
            .values()
            .find(|target| target.connection.session.source() == source)
            .and_then(|target| target.owners.upgrade())
        {
            return Ok(existing);
        }
        let session = root.session.select_database(source.database.clone())?;
        ensure!(
            session.source() == source,
            "Data source changed or disconnected"
        );
        let page = self
            .tree_connection(source)
            .map(|connection| connection.page.clone())
            .unwrap_or_default();
        self.query_targets.retain(|id, target| {
            if target.owners.strong_count() > 0 {
                return true;
            }
            self.catalogs.remove(id);
            false
        });
        let id = session.id;
        let owner = std::sync::Arc::new(id);
        self.query_targets.insert(
            id,
            QueryTarget {
                connection: Connection {
                    columns: Default::default(),
                    revision: Uuid::new_v4(),
                    session,
                    page,
                    filter: String::new(),
                },
                owners: std::sync::Arc::downgrade(&owner),
            },
        );
        Ok(owner)
    }

    fn clear_targets(&mut self, id: Uuid, database: Option<&str>) {
        self.query_targets.retain(|key, target| {
            let source = target.connection.session.source();
            if source.id != id || database.is_some_and(|name| name != source.database) {
                return true;
            }
            self.catalogs.remove(key);
            false
        });
    }

    fn invalidate_metadata(&mut self, source: &Source) {
        // A separate SQL tab can own the lookup below while the tree still shows this target.
        self.invalidate_orm_page(source);
        let key = self.cache_key(source);
        self.catalogs.remove(&key);
        if let Some(connection) = self.connection_for_mut(source) {
            connection.columns.clear();
            connection.revision = Uuid::new_v4();
        }
    }

    fn admin_session(&self, source: &Source) -> Result<(Session, bool)> {
        let root = self
            .connections
            .get(&source.id)
            .context("Database session closed")?;
        let (instance, credential) = self.tree_session(root.session.source())?;
        ensure!(
            instance.source().lists_databases(),
            "Cannot switch databases"
        );
        let target = instance.database_probe(source.database.clone())?;
        ensure!(
            target.source() == source,
            "Data source changed or disconnected"
        );
        Ok((target, credential))
    }

    fn admin_changed(
        &mut self,
        source: &Source,
        dropped_database: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.connections.get(&source.id) else {
            return;
        };
        let instance = root.session.source().clone();
        let filter = root.filter.clone();
        if dropped_database {
            self.collapse_database(source);
            self.clear_targets(source.id, Some(&source.database));
        } else if !source.database.is_empty() {
            self.schema_changed(source, window, cx);
        }
        if self.selected == Some(source.id) {
            self.connect(instance, filter, 0, window, cx);
        }
        cx.notify();
    }

    fn schema_changed(&mut self, source: &Source, window: &mut Window, cx: &mut Context<Self>) {
        self.invalidate_metadata(source);
        self.clear_children(source);
        if self.database_branch(source).is_some() {
            self.refresh_database(source, window, cx);
            return;
        }
        if self.selected == Some(source.id) && self.session(source).is_ok() {
            let filter = self
                .connections
                .get(&source.id)
                .map(|c| c.filter.clone())
                .unwrap_or_default();
            self.connect(source.clone(), filter, 0, window, cx);
        }
        cx.notify();
    }

    fn catalog(
        panel: Entity<Self>,
        source: Source,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<std::sync::Arc<Page>>> {
        let Ok((session, credential)) = panel.read(cx).query_session(&source) else {
            return Task::ready(Err(anyhow!("Database session closed")));
        };
        let id = panel.read(cx).cache_key(&source);
        if !source.engine.is_sql() {
            return Task::ready(Err(anyhow!("SQL catalog required")));
        }
        let Some((revision, lookup)) = panel.update(cx, |panel, cx| {
            let connection = panel.connection_for(&source)?;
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
                            .connection_for(&source)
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
        let connection = self.connection_for(source)?;
        if !connection.session.active() || connection.session.source() != source {
            return None;
        }
        if let Some((revision, task)) = self.catalogs.get(&self.cache_key(source))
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
        let Ok((session, credential)) = panel.read(cx).query_session(&source) else {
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
        let Some((revision, lookup)) = panel.update(cx, |panel, cx| {
            let connection = panel.connection_for_mut(&source)?;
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
                    Ok(console::column_definitions(page))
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
                    .connection_for_mut(&source)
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
        let Ok((session, credential)) = panel.read(cx).query_session(&source) else {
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
        let Ok((session, credential)) = panel.read(cx).query_session(&source) else {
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
        let Ok((session, credential)) = panel.read(cx).query_session(&source) else {
            return Task::ready(Err(anyhow!(t("Data source changed or disconnected"))));
        };
        let import = Review::Import {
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

    fn run_schema_change(
        session: Session,
        credential: bool,
        operation: Operation,
        table: String,
        expected: Page,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Page>> {
        Self::dispatch_request(
            session,
            credential,
            None,
            operation,
            Actor::User,
            false,
            None,
            Some(Review::Schema { table, expected }),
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
        review: Option<Review>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Page>> {
        let source = session.source().clone();
        #[cfg(test)]
        let audit = cx.global::<tests::Audit>().0.clone();
        #[cfg(not(test))]
        let audit = paths::database_dir().join("database-audit.log");
        #[cfg(feature = "test-support")]
        let audit = match &review {
            Some(Review::Resource(approval)) if approval.audit.is_some() => {
                approval.audit.clone().unwrap_or(audit)
            }
            _ => audit,
        };
        let prepared = Tokio::spawn_result(
            cx,
            Request::prepare(session.clone(), actor, operation, audit),
        );
        window.spawn(cx, async move |cx| {
            let request = prepared.await?;
            let mut resource = None;
            let request = match review {
                Some(Review::Resource(approval)) => {
                    cx.update(|_, cx| approval.validate(&session, cx))??;
                    resource = Some(approval);
                    request
                }
                Some(Review::Import {
                    object,
                    expected,
                    count,
                }) => request.with_import(object, expected, count)?,
                Some(Review::Schema { table, expected }) => {
                    request.with_schema_change(table, expected)?
                }
                None => request,
            };
            let write = request.risk().changes();
            if actor != Actor::User {
                ensure!(change == write, "Use the correct database operation");
            }
            let approved = if write {
                let text = match request.operation() {
                    Operation::TableDesign(plan) => plan.preview().to_owned(),
                    Operation::Query(text) => text.clone(),
                    Operation::CallRoutine(call) => call.preview()?,
                    Operation::EditBatch(batch) => format!(
                        "{} · {} · {}\n{}",
                        t("Grid changes"),
                        batch.object(),
                        batch.len(),
                        batch.id()
                    ),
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
                let origin = if matches!(request.operation(), Operation::TableDesign(_)) {
                    t("Modify table")
                } else if matches!(request.operation(), Operation::EditBatch(_)) {
                    t("Grid changes")
                } else if actor == Actor::User {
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
                let message = if let Some(approval) = &resource {
                    format!("{}\n{message}", approval.recipient)
                } else {
                    message
                };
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
            if let Some(approval) = &resource {
                cx.update(|_, cx| approval.validate(&session, cx))??;
            }
            let secret = if let Some(password) = password {
                password
            } else if credential && (!write || approved) {
                cx.update(|_, cx| read_secret(&session, true, cx))?.await?
            } else {
                Zeroizing::new(String::new())
            };
            ensure!(session.active(), "Database session closed");
            let task = cx.update(|_, cx| {
                if let Some(approval) = &resource {
                    approval.validate(&session, cx)?;
                    if approved {
                        approval.call.mark_dispatched();
                    }
                }
                anyhow::Ok(Tokio::spawn_result(cx, async move {
                    match console {
                        Some(console) => request.execute_console(secret, approved, console).await,
                        None => request.execute(secret, approved).await,
                    }
                }))
            })??;
            let result = task.await;
            if let Some(approval) = &resource {
                ensure!(!write || approved, "denied");
                let current = cx.update(|_, cx| approval.validate(&session, cx));
                if approved && (result.is_err() || !matches!(current, Ok(Ok(())))) {
                    return Err(anyhow!("verify_state"));
                }
                current??;
            }
            let page = result?;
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
            if current.session.source() != &source && current.session.configured_source() != &source
            {
                return;
            }
            current.session.clone()
        } else {
            Session::new(source, Grant::None)
        };
        self.load_catalog(session, filter, cursor, false, window, cx);
    }

    fn refresh_source(&mut self, source: &Source, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(current) = self.active_connection(source.id) {
            self.preserve_expanded(&current.session.source().clone());
        }
        if let Some(current) = self.active_connection(source.id)
            && current.session.configured_source() == source
            && let Some(branch) = self.database_branch(current.session.source())
            && !branch.loading()
        {
            self.refresh_database(&current.session.source().clone(), window, cx);
        }
        let filter = self
            .connections
            .get(&source.id)
            .map(|root| root.filter.clone())
            .unwrap_or_default();
        self.connect(source.clone(), filter, 0, window, cx);
    }

    fn new_query(&mut self, source: Source, window: &mut Window, cx: &mut Context<Self>) {
        if self.session(&source).is_ok() {
            console::open(
                cx.entity(),
                source,
                Operation::Query(String::new()),
                None,
                window,
                cx,
            );
        } else if !self.connections.contains_key(&source.id) && !self.saving {
            self.load_catalog(
                Session::new(source, Grant::None),
                String::new(),
                0,
                true,
                window,
                cx,
            );
        }
    }

    fn load_catalog(
        &mut self,
        session: Session,
        filter: String,
        cursor: u64,
        open_query: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = session.source().id;
        let session = if matches!(session.source().engine, Engine::Mysql | Engine::Mariadb)
            && !session.source().lists_databases()
        {
            match session.select_database(String::new()) {
                Ok(instance) => instance,
                Err(error) => {
                    self.error(t(&error.to_string()));
                    cx.notify();
                    return;
                }
            }
        } else {
            session
        };
        let Some(saved) = self
            .sources
            .iter()
            .find(|s| &s.source == session.configured_source())
        else {
            return;
        };
        let previous = self.connections.get(&id).map(|current| current.session.id);
        let requested_revision = self.connections.get(&id).map(|current| current.revision);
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
        if self.selected != Some(id) {
            self.navigation.reset();
        }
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
                        // A metadata change may have invalidated this request
                        // while the same session was loading the catalog.
                        let fresh = requested_revision
                            == this.connections.get(&id).map(|current| current.revision);
                        this.invalidate_metadata(session.source());
                        this.clear_children(session.source());
                        let back = this.back.entry(id).or_default();
                        let old_cursor = this.cursors.insert(id, cursor).unwrap_or_default();
                        if cursor == 0 {
                            back.clear();
                        } else if back.last() == Some(&cursor) {
                            back.pop();
                        } else if cursor != old_cursor {
                            back.push(old_cursor);
                        }
                        if previous.is_some_and(|old| old != session.id) {
                            this.connections.remove(&id);
                            this.revoke_source(id);
                        }
                        let revision = Uuid::new_v4();
                        this.catalogs.remove(&id);
                        if fresh
                            && session.source().engine.is_sql()
                            && !session.source().lists_databases()
                            && cursor == 0
                            && filter.is_empty()
                            && page.next.is_none()
                            && !page.truncated
                        {
                            let snapshot = orm_catalog::ready_catalog(page.clone());
                            this.catalogs.insert(id, (revision, snapshot));
                        }
                        if let Some(connection) = this.connections.get_mut(&id) {
                            connection.columns.clear();
                            connection.revision = revision;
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
                        this.reconcile_databases(id, previous.is_none(), window, cx);
                        if open_query && let Some(connection) = this.connections.get(&id) {
                            console::open(
                                cx.entity(),
                                connection.session.configured_source().clone(),
                                Operation::Query(String::new()),
                                None,
                                window,
                                cx,
                            );
                        }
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
        self.clear_targets(id, None);
        if let Some(tree) = self.databases.remove(&id) {
            for session in tree.sessions() {
                self.catalogs.remove(&session.id);
            }
        }
        self.expanded.retain(|(source, _, _), _| *source != id);
        self.back.remove(&id);
        self.cursors.remove(&id);
        self.connections.remove(&id);
        self.routines.retain(|(source, _), _| *source != id);
        self.catalogs.remove(&id);
        self.revoke_source(id);
        if self.selected == Some(id) {
            self.navigation.reset();
            self.search = None;
            self.refresh = None;
            self.status = None;
            self.selected = None;
        }
    }
}

impl DatabasePanel {
    fn feedback(&self, cx: &Context<Self>) -> impl IntoElement {
        h_flex().id("database-feedback").when_some(
            self.status.clone().filter(|_| self.form.is_none()),
            |row, (message, color)| {
                row.px_2()
                    .py_1()
                    .gap_1()
                    .child(
                        Label::new(message.clone())
                            .color(color)
                            .size(LabelSize::Small)
                            .truncate()
                            .flex_1(),
                    )
                    .tooltip(Tooltip::text(message.clone()))
                    .when_else(
                        self.refresh.is_some(),
                        |row| {
                            row.child(
                                Button::new("stop-loading", t("Stop"))
                                    .label_size(LabelSize::Small)
                                    .on_click(cx.listener(|panel, _, _, cx| {
                                        panel.refresh = None;
                                        panel.status = None;
                                        cx.notify();
                                    })),
                            )
                        },
                        |row| {
                            row.child(
                                IconButton::new("copy-status", IconName::Copy)
                                    .aria_label(t("Copy status"))
                                    .tooltip(Tooltip::text(t("Copy status")))
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                            message.clone(),
                                        ))
                                    }),
                            )
                        },
                    )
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
            let connected = self.active_connection(id);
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
                .flex_none()
                .min_w_0()
                .rounded_md()
                .w_full()
                .px_1()
                .h_7()
                .gap_1()
                .cursor_pointer()
                .hover(|row| row.bg(cx.theme().colors().element_hover))
                .when(selected || self.navigation.selected_source(id), |row| {
                    row.bg(cx.theme().colors().element_selected)
                })
                .when(
                    selected && connected.is_none() && self.refresh.is_some(),
                    |row| row.child(ui::SpinnerLabel::new()),
                )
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
                .child(
                    Label::new(source.name.clone())
                        .single_line()
                        .truncate()
                        .flex_1(),
                )
                .when(!selected, |row| {
                    row.child(
                        Label::new(source.engine.label())
                            .color(Color::Muted)
                            .size(LabelSize::XSmall),
                    )
                })
                .when(source.read_only, |row| {
                    row.child(
                        div()
                            .id(("source-read-only", index))
                            .child(
                                Icon::new(IconName::Lock)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .tooltip(Tooltip::text(t("Read-only"))),
                    )
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.focus.focus(window, cx);
                    this.navigation.reset();
                    this.refresh = None;
                    this.status = None;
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
            let connected_now = connected.is_some();
            let query_label = match source.engine {
                Engine::Redis => t("New command"),
                Engine::Elasticsearch => t("New request"),
                _ => t("New query"),
            };
            let menu = move |window: &mut Window, cx: &mut App| {
                let edit = menu_panel.clone();
                let duplicate = menu_panel.clone();
                let remove = menu_panel.clone();
                let edit_source = menu_source.clone();
                let duplicate_source = menu_source.clone();
                let remove_source = menu_source.clone();
                ui::ContextMenu::build(window, cx, |menu, _, _| {
                    let query_panel = menu_panel.clone();
                    let query_source = active_source.clone();
                    let refresh_panel = menu_panel.clone();
                    let refresh_source = menu_source.source.clone();
                    let disconnect_panel = menu_panel.clone();
                    menu.item(
                        ui::ContextMenuEntry::new(query_label)
                            .icon(IconName::Terminal)
                            .handler(move |window, cx| {
                                query_panel.update(cx, |panel, cx| {
                                    panel.new_query(query_source.clone(), window, cx)
                                });
                            }),
                    )
                    .when(connected_now && active_source.engine.is_sql(), |menu| {
                        let (panel, target) = (menu_panel.clone(), active_source.clone());
                        menu.item(
                            ui::ContextMenuEntry::new(t("Open SQL as draft…"))
                                .icon(IconName::FolderOpen)
                                .handler(move |window, cx| {
                                    DatabasePanel::open_draft(
                                        panel.clone(),
                                        target.clone(),
                                        window,
                                        cx,
                                    )
                                }),
                        )
                    })
                    .when(
                        connected_now
                            && matches!(active_source.engine, Engine::Mysql | Engine::Mariadb)
                            && !active_source.production
                            && !active_source.read_only,
                        |menu| {
                            menu.item(tree::admin_entry(
                                &menu_panel,
                                &active_source,
                                t("New database…"),
                                IconName::Plus,
                                admin::Action::CreateDatabase,
                            ))
                        },
                    )
                    .item(
                        ui::ContextMenuEntry::new(if connected_now {
                            t("Refresh")
                        } else {
                            t("Connect")
                        })
                        .icon(IconName::RotateCw)
                        .handler(move |window, cx| {
                            refresh_panel.update(cx, |panel, cx| {
                                panel.refresh_source(&refresh_source, window, cx)
                            })
                        }),
                    )
                    .when(connected_now, |menu| {
                        menu.item(
                            ui::ContextMenuEntry::new(t("Disconnect"))
                                .icon(IconName::Disconnected)
                                .handler(move |_, cx| {
                                    disconnect_panel.update(cx, |panel, cx| {
                                        panel.disconnect(id);
                                        cx.notify();
                                    })
                                }),
                        )
                    })
                    .separator()
                    .entry(t("Edit data source"), None, move |window, cx| {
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
                    .entry(t("Remove data source"), None, move |window, cx| {
                        remove.update(cx, |panel, cx| {
                            panel.remove(remove_source.clone(), window, cx)
                        });
                    })
                })
            };
            if selected {
                if connected.is_some() {
                    let target = source.clone();
                    let tooltip = if source.database.is_empty() || !source.engine.is_sql() {
                        query_label.to_owned()
                    } else {
                        format!("{query_label} · {}", source.database)
                    };
                    row = row.child(
                        IconButton::new("new-query", IconName::Terminal)
                            .aria_label(query_label)
                            .tooltip(Tooltip::text(tooltip))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.new_query(target.clone(), window, cx);
                            })),
                    );
                    if !source.production && !source.lists_databases() {
                        let target = source;
                        let (color, access) = match self.shared_access(&target, cx) {
                            Grant::None => (Color::Muted, t("Database access for Agent")),
                            Grant::Metadata => (Color::Accent, t("Agent access · Metadata only")),
                            Grant::Data => (Color::Warning, t("Agent access · Includes data")),
                        };
                        row = row.child(
                            IconButton::new("grant", IconName::Sparkle)
                                .icon_color(color)
                                .aria_label(access)
                                .tooltip(Tooltip::text(access))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.grant(target.clone(), window, cx)
                                })),
                        );
                    }
                }
                let target = saved.source.clone();
                let actions = menu.clone();
                row = row
                    .child(
                        IconButton::new("refresh", IconName::RotateCw)
                            .aria_label(t("Connect or refresh"))
                            .tooltip(Tooltip::text(t("Connect or refresh")))
                            .disabled(self.refresh.is_some())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.refresh_source(&target, window, cx)
                            })),
                    )
                    .child(
                        ui::PopoverMenu::new("source-actions")
                            .trigger_with_tooltip(
                                IconButton::new("actions", IconName::Ellipsis)
                                    .aria_label(t("Data source options")),
                                Tooltip::text(t("Data source options")),
                            )
                            .menu(move |window, cx| Some(actions(window, cx)))
                            .anchor(gpui::Anchor::TopRight),
                    );
            }
            list = list.child(
                ui::right_click_menu(("source-menu", index))
                    .trigger(move |_, _, _| row)
                    .menu(menu),
            );
            if !selected {
                continue;
            }
            if let Some(connection) = self.connections.get(&id) {
                let source = connection.session.source();
                if let Some(quick) = self.quick_bar(cx) {
                    list = list.child(quick);
                } else if let Some(search) = &self.search {
                    list = list.child(search.clone());
                    if search.read(cx).filtering() {
                        continue;
                    }
                }
                list = list.children(self.query_windows(source, cx));
                if source.lists_databases() {
                    list = list.child(self.database_list(connection, cx));
                    continue;
                }
                let group_label = match source.engine {
                    Engine::Redis => t("Keys"),
                    Engine::Elasticsearch => t("Indices"),
                    _ => t("Tables and views"),
                };
                let count = connection.page.rows.len();
                let suffix = if connection.page.next.is_some() {
                    "+"
                } else {
                    ""
                };
                list = list.child(
                    h_flex()
                        .pl_4()
                        .pr_2()
                        .h_6()
                        .flex_none()
                        .child(
                            Label::new(group_label)
                                .color(Color::Muted)
                                .size(LabelSize::Small),
                        )
                        .child(div().flex_1())
                        .child(
                            Label::new(format!("{count}{suffix}"))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        ),
                );
                list = list.child(self.objects(source, connection, cx));
                if source.engine == Engine::Postgres {
                    list = list.child(self.routine_list(source, cx));
                }
            }
        }
        v_flex()
            .flex_1()
            .min_h_0()
            .when(
                self.selected
                    .is_none_or(|id| !self.connections.contains_key(&id)),
                |body| body.children(self.quick_bar(cx)),
            )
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
            .child(self.feedback(cx))
    }
}

impl Render for DatabasePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.prune_revoked_access();
        if self.sources.len() < 2 {
            self.source_filter = None;
        }
        self.sync_search(window, cx);
        self.finish_reveal(window, cx);
        self.restore_expanded(window, cx);
        let panel = cx.entity();
        let mut header = h_flex()
            .w_full()
            .px_2()
            .h_9()
            .flex_none()
            .gap_0p5()
            .child(
                Label::new(t("Database"))
                    .size(LabelSize::Small)
                    .weight(gpui::FontWeight::SEMIBOLD),
            )
            .child(div().flex_1())
            .when(self.search.is_some(), |header| {
                header
                    .child(
                        IconButton::new("find-tree", IconName::Crosshair)
                            .aria_label(t("Find loaded objects"))
                            .tooltip(Tooltip::for_action_title(
                                t("Find loaded objects"),
                                &FindInTree,
                            ))
                            .on_click(cx.listener(|panel, _, window, cx| {
                                panel.start_quick(String::new(), window, cx)
                            })),
                    )
                    .child(
                        IconButton::new("search-objects", IconName::MagnifyingGlass)
                            .aria_label(t("Search database objects"))
                            .tooltip(Tooltip::for_action_title(
                                t("Search database objects"),
                                &SearchObjects,
                            ))
                            .on_click(cx.listener(|panel, _, window, cx| {
                                panel.show_search(false, None, window, cx)
                            })),
                    )
                    .when(
                        self.selected
                            .and_then(|id| self.active_connection(id))
                            .is_some_and(|connection| {
                                let source = connection.session.source();
                                source.engine.is_sql() && !source.lists_databases()
                            }),
                        |header| {
                            header.child(
                                IconButton::new("search-contents", IconName::ListTree)
                                    .aria_label(t("Find in table contents"))
                                    .tooltip(Tooltip::for_action_title(
                                        t("Find in table contents"),
                                        &SearchContents,
                                    ))
                                    .on_click(cx.listener(|panel, _, window, cx| {
                                        panel.show_search(true, None, window, cx)
                                    })),
                            )
                        },
                    )
            })
            .when(self.sources.len() > 1, |header| {
                header.child(
                    IconButton::new("filter-sources", IconName::Filter)
                        .aria_label(t("Filter data sources"))
                        .tooltip(Tooltip::text(t("Filter data sources")))
                        .toggle_state(self.source_filter.is_some())
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.source_filter.take().is_none() {
                                let filter = cx.new(|cx| {
                                    let mut editor = Editor::single_line(window, cx);
                                    editor.set_placeholder_text(
                                        t("Filter data sources"),
                                        window,
                                        cx,
                                    );
                                    editor
                                });
                                cx.subscribe(&filter, |_, _, event, cx| {
                                    if matches!(event, EditorEvent::BufferEdited) {
                                        cx.notify();
                                    }
                                })
                                .detach();
                                filter.focus_handle(cx).focus(window, cx);
                                this.source_filter = Some(filter);
                            }
                            cx.notify();
                        })),
                )
            })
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
            self.feedback(cx).into_any_element()
        } else if self.sources.is_empty() {
            v_flex()
                .flex_1()
                .min_h_0()
                .id("database-start")
                .overflow_y_scroll()
                .child(connection::empty(cx.entity(), cx))
                .child(self.feedback(cx))
                .into_any_element()
        } else {
            self.explorer(cx).into_any_element()
        };
        v_flex()
            .size_full()
            .overflow_hidden()
            .key_context("DatabasePanel")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::tree_key))
            .on_action(cx.listener(|panel, _: &FindInTree, window, cx| {
                panel.start_quick(String::new(), window, cx)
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
