use super::{CatalogLookup, Connection, DatabasePanel, tree::Columns};
use database_core::{Engine, MappingStatus, MappingTarget, Page, ResolvedMapping};
use editor::{RelatedTables, TableNavigation};
use futures::FutureExt as _;
use gpui::{App, AppContext as _, Entity, Task, WeakEntity, Window};
use project::{java_orm::Table, trusted_worktrees::TrustedWorktrees};
use std::{cell::Cell, rc::Rc, sync::Arc};
use uuid::Uuid;
use workspace::Workspace;

pub(super) fn ready_catalog(page: Page) -> CatalogLookup {
    // Shared::peek becomes readable only after a first poll. Prime only the
    // value we just constructed, never an existing task that could do I/O.
    let snapshot: CatalogLookup = Task::ready(Ok(Arc::new(page))).shared();
    let completed = snapshot.clone().now_or_never();
    debug_assert!(matches!(completed, Some(Ok(_))));
    snapshot
}

pub(super) fn check(
    panel: &DatabasePanel,
    catalog: Option<&str>,
    schema: Option<&str>,
    table: &str,
    column: Option<&str>,
    cx: &App,
) -> MappingStatus {
    if let Err(status) = workspace(panel, cx) {
        return status;
    }
    selected(
        panel,
        MappingTarget {
            catalog,
            schema,
            table,
            column,
        },
    )
}

fn workspace(panel: &DatabasePanel, cx: &App) -> Result<Entity<Workspace>, MappingStatus> {
    let workspace = panel
        .workspace
        .upgrade()
        .ok_or(MappingStatus::Disconnected)?;
    let project = workspace.read(cx).project().read(cx);
    if !project.is_local()
        || project.is_shared()
        || project.is_disconnected(cx)
        || TrustedWorktrees::try_get_global(cx).is_none()
        || TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
    {
        return Err(MappingStatus::Unknown);
    }
    Ok(workspace)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Revision {
    source: Uuid,
    root: Uuid,
    session: Uuid,
    objects: Uuid,
    branch: Option<Uuid>,
}

struct Catalog<'a> {
    revision: Revision,
    connection: &'a Connection,
    objects: &'a Page,
    panel: &'a DatabasePanel,
}

fn selected(panel: &DatabasePanel, target: MappingTarget<'_>) -> MappingStatus {
    match active(panel).and_then(|catalog| catalog.resolve(target)) {
        Ok(_) => MappingStatus::Matched,
        Err(status) => status,
    }
}

fn active(panel: &DatabasePanel) -> Result<Catalog<'_>, MappingStatus> {
    use MappingStatus::{Disconnected, Unknown};
    let id = panel.selected.ok_or(Disconnected)?;
    let root = panel.connections.get(&id).ok_or(Disconnected)?;
    // SQL tabs can keep independent sessions even for a collapsed database.
    // Use only the active branch and its own metadata, never connection_for.
    let Some(connection) = panel.active_connection(id) else {
        return Err(Disconnected);
    };
    let session = &connection.session;
    let source = session.source();
    if source.id != id
        || !root.session.active()
        || !session.active()
        || session.configured_source() != root.session.configured_source()
        || !panel
            .sources
            .iter()
            .any(|saved| &saved.source == session.configured_source())
    {
        return Err(Disconnected);
    }
    if source.production
        || !source.engine.is_sql()
        || source.lists_databases()
        || panel.loading
        || panel.saving
        || panel.refresh.is_some()
        || matches!(panel.status, Some((_, ui::Color::Error)))
    {
        return Err(Unknown);
    }

    let objects = if matches!(source.engine, Engine::Mysql | Engine::Mariadb) {
        if !panel
            .database_branch(source)
            .is_some_and(|branch| branch.complete_page())
        {
            return Err(Unknown);
        }
        &connection.page
    } else {
        let Some((revision, lookup)) = panel.catalogs.get(&id) else {
            return Err(Unknown);
        };
        if *revision != connection.revision {
            return Err(Unknown);
        }
        let Some(Ok(page)) = lookup.peek() else {
            return Err(Unknown);
        };
        page.as_ref()
    };
    Ok(Catalog {
        revision: Revision {
            source: id,
            root: root.session.id,
            session: session.id,
            objects: connection.revision,
            branch: panel.active_generation(id),
        },
        panel,
        connection,
        objects,
    })
}

impl<'a> Catalog<'a> {
    fn resolve(&self, target: MappingTarget<'_>) -> Result<ResolvedMapping<'a>, MappingStatus> {
        let session = &self.connection.session;
        let source = session.source();
        let panel = self.panel;
        let connection = self.connection;
        target.resolve(session, self.objects, |table| {
            let key = (source.id, source.database.clone(), table.to_owned());
            match panel.expanded.get(&key) {
                Some(Columns::Ready(columns)) => Some(columns.as_slice()),
                Some(Columns::Loading(_) | Columns::Failed(_)) => None,
                None => connection.columns.get(table)?.peek()?.as_deref().ok(),
            }
        })
    }
}

#[derive(Clone)]
pub(super) struct Navigator {
    panel: WeakEntity<DatabasePanel>,
    revision: Revision,
    expired: Rc<Cell<bool>>,
}

impl Navigator {
    pub(super) fn capture(panel: &Entity<DatabasePanel>, cx: &App) -> Option<Self> {
        let workspace = workspace(panel.read(cx), cx).ok()?;
        if workspace.read(cx).panel::<DatabasePanel>(cx).as_ref() != Some(panel) {
            return None;
        }
        Some(Self {
            panel: panel.downgrade(),
            revision: active(panel.read(cx)).ok()?.revision,
            expired: Rc::default(),
        })
    }

    fn current<'a>(&self, panel: &'a DatabasePanel, cx: &App) -> Option<Catalog<'a>> {
        if self.expired.get() {
            return None;
        }
        let workspace = workspace(panel, cx).ok()?;
        let catalog = active(panel).ok()?;
        (catalog.revision == self.revision
            && workspace.read(cx).panel::<DatabasePanel>(cx)?.downgrade() == self.panel)
            .then_some(catalog)
    }

    fn target<'a>(
        &self,
        panel: &'a DatabasePanel,
        table: &Table,
        cx: &App,
    ) -> Option<ResolvedMapping<'a>> {
        if !table.explicit {
            return None;
        }
        let catalog = self.current(panel, cx)?;
        let target = catalog
            .resolve(MappingTarget {
                catalog: table.catalog.as_deref(),
                schema: table.schema.as_deref(),
                table: &table.name,
                column: table.column.as_deref(),
            })
            .ok()?;
        panel
            .mapping_visible(catalog.connection.session.source(), target.table, cx)
            .then_some(target)
    }
}

impl TableNavigation for Navigator {
    fn contains(&self, table: &Table, cx: &App) -> bool {
        self.panel
            .upgrade()
            .is_some_and(|panel| self.target(panel.read(cx), table, cx).is_some())
    }

    fn reveal(&self, table: &Table, window: &mut Window, cx: &mut App) -> bool {
        let Some(panel) = self.panel.upgrade() else {
            return false;
        };
        let Some(workspace) = panel.read(cx).workspace.upgrade() else {
            return false;
        };
        if !self.contains(table, cx) {
            return false;
        }
        let focused = workspace.update(cx, |workspace, cx| {
            workspace.focus_panel::<DatabasePanel>(window, cx)
        });
        if focused.as_ref() != Some(&panel) {
            return false;
        }
        panel.update(cx, |panel, cx| {
            let Some(target) = self.target(panel, table, cx) else {
                return false;
            };
            let table = target.table.to_owned();
            let column = target.column.map(str::to_owned);
            panel.select_mapping(&table, column.as_deref(), window, cx)
        })
    }
}

pub(super) fn navigation(workspace: &Entity<Workspace>, cx: &mut App) -> Option<RelatedTables> {
    let panel = workspace.read(cx).panel::<DatabasePanel>(cx)?;
    let navigator = Navigator::capture(&panel, cx)?;
    Some(cx.new(|cx| {
        cx.observe(&panel, {
            let navigator = navigator.clone();
            move |_, panel, cx| {
                if navigator.current(panel.read(cx), cx).is_none() {
                    // Returning to a previous connection must not revive an old picker.
                    navigator.expired.set(true);
                }
                cx.notify();
            }
        })
        .detach();
        Box::new(navigator) as Box<dyn TableNavigation>
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Connection, QueryTarget, Saved};
    use database_core::{Grant, MappingStatus::*, Session, Source};
    use gpui::{TestAppContext, WeakEntity};
    use project::trusted_worktrees::{self, PathTrust};
    use uuid::Uuid;

    fn empty_panel(cx: &mut TestAppContext) -> DatabasePanel {
        DatabasePanel {
            workspace: WeakEntity::new_invalid(),
            focus: cx.update(|cx| cx.focus_handle()),
            storage_key: String::new(),
            sources: Vec::new(),
            connections: Default::default(),
            query_targets: Default::default(),
            queries: WeakEntity::new_invalid(),
            databases: Default::default(),
            expanded: Default::default(),
            back: Default::default(),
            cursors: Default::default(),
            routines: Default::default(),
            catalogs: Default::default(),
            shares: Vec::new(),
            results: Default::default(),
            selected: None,
            navigation: Default::default(),
            search: None,
            source_filter: None,
            form: None,
            status: None,
            loading: false,
            saving: false,
            refresh: None,
            fs: fs::FakeFs::new(cx.executor()),
        }
    }

    fn source(database: &str) -> Source {
        Source {
            route: Default::default(),
            id: Uuid::new_v4(),
            name: "fixture".into(),
            engine: Engine::Postgres,
            database: database.into(),
            host: "test.invalid".into(),
            port: Engine::Postgres.port(),
            user: "test".into(),
            tls: false.into(),
            ca_cert: String::new(),
            read_only: true,
            production: false,
        }
    }

    fn fixture(source: &Source, table: &str) -> Connection {
        let mut page = Page::new(&["name", "type"]);
        assert!(page.push(vec![Some(table.into()), Some("BASE TABLE".into())]));
        Connection {
            columns: Default::default(),
            revision: Uuid::new_v4(),
            session: Session::new(source.clone(), Grant::None),
            page,
            filter: String::new(),
        }
    }

    fn install(panel: &mut DatabasePanel, source: &Source, table: &str) {
        let connection = fixture(source, table);
        panel.sources.retain(|saved| saved.source.id != source.id);
        panel.sources.push(Saved {
            source: source.clone(),
            credential: true,
            group: String::new(),
        });
        panel.catalogs.insert(
            source.id,
            (connection.revision, ready_catalog(connection.page.clone())),
        );
        panel.connections.insert(source.id, connection);
    }

    fn books(column: Option<&str>) -> MappingTarget<'_> {
        MappingTarget {
            catalog: None,
            schema: None,
            table: "books",
            column,
        }
    }

    fn install_branch(
        panel: &mut DatabasePanel,
        engine: Engine,
        grant: Grant,
        cursor: u64,
    ) -> Source {
        let mut root = source("");
        root.engine = engine;
        root.port = engine.port();
        install(panel, &root, "catalog");
        panel.selected = Some(root.id);
        let session = panel
            .connections
            .get(&root.id)
            .expect("instance")
            .session
            .database_probe("catalog".into())
            .expect("synthetic branch")
            .renew(grant);
        let source = session.source().clone();
        let mut connection = fixture(&source, "books");
        connection.session = session;
        panel.databases.insert(
            root.id,
            crate::tree::Databases::test_active_branch(connection, cursor),
        );
        panel.expanded.insert(
            (root.id, "catalog".into(), "books".into()),
            Columns::Ready(vec![("id".into(), String::new())]),
        );
        source
    }

    #[gpui::test]
    fn a_branch_page_cannot_outlive_its_revision_or_grant(cx: &mut TestAppContext) {
        for engine in [Engine::Mysql, Engine::Mariadb] {
            let mut panel = empty_panel(cx);
            install_branch(&mut panel, engine, Grant::None, 200);
            assert_eq!(selected(&panel, books(None)), Unknown);
            let source = install_branch(&mut panel, engine, Grant::None, 0);
            assert_eq!(selected(&panel, books(Some("id"))), Matched);
            panel.invalidate_metadata(&source);
            assert_eq!(selected(&panel, books(Some("id"))), Unknown);

            let source = install_branch(&mut panel, engine, Grant::Metadata, 0);
            assert_eq!(selected(&panel, books(None)), Matched);
            panel.select_branch(source.id, None);
            panel.select_branch(source.id, Some(source.database));
            assert_eq!(selected(&panel, books(None)), Unknown);
        }
    }

    #[gpui::test]
    fn invalidating_an_open_query_target_also_expires_the_tree_page(cx: &mut TestAppContext) {
        let mut panel = empty_panel(cx);
        let source = install_branch(&mut panel, Engine::Mysql, Grant::None, 0);
        let tab = fixture(&source, "other");
        let owner = Arc::new(tab.session.id);
        panel.query_targets.insert(
            *owner,
            QueryTarget {
                connection: tab,
                owners: Arc::downgrade(&owner),
            },
        );
        assert_eq!(selected(&panel, books(Some("id"))), Matched);
        panel.invalidate_metadata(&source);
        assert_eq!(selected(&panel, books(None)), Unknown);
        let mut missing = books(None);
        missing.table = "other";
        assert_eq!(selected(&panel, missing), Unknown);
    }

    #[gpui::test]
    fn a_late_catalog_page_cannot_revalidate_an_expired_branch(cx: &mut TestAppContext) {
        for engine in [Engine::Mysql, Engine::Mariadb] {
            let mut panel = empty_panel(cx);
            let source = install_branch(&mut panel, engine, Grant::None, 0);
            let tab = fixture(&source, "other");
            let owner = Arc::new(tab.session.id);
            panel.query_targets.insert(
                *owner,
                QueryTarget {
                    connection: tab,
                    owners: Arc::downgrade(&owner),
                },
            );
            let response = panel.test_pending_branch_page(&source);
            panel.invalidate_metadata(&source);
            let page = fixture(&source, "late").page.clone();
            response(&mut panel, page.clone());
            let current = panel
                .active_connection(source.id)
                .expect("tree branch stays visible");
            assert_eq!(current.page.rows, page.rows);
            assert_eq!(selected(&panel, books(None)), Unknown);
            let mut stale = books(None);
            stale.table = "late";
            assert_eq!(selected(&panel, stale), Unknown);
            let fresh = panel.test_pending_branch_page(&source);
            fresh(&mut panel, fixture(&source, "books").page.clone());
            assert_eq!(selected(&panel, books(None)), Matched);
        }
    }

    #[gpui::test]
    fn reads_only_the_selected_connection_and_never_changes_the_panel(cx: &mut TestAppContext) {
        let mut panel = empty_panel(cx);
        let first = source("first");
        let second = source("second");
        install(&mut panel, &first, "books");
        install(&mut panel, &second, "orders");
        assert_eq!(selected(&panel, books(None)), Disconnected);
        panel.selected = Some(first.id);
        let session = panel
            .active_connection(first.id)
            .expect("active")
            .session
            .clone();
        let before = panel.object_names(&first);
        assert_eq!(selected(&panel, books(None)), Matched);
        assert_eq!(selected(&panel, books(Some("id"))), Unknown);
        assert_eq!(panel.object_names(&first), before);
        assert_eq!(panel.selected, Some(first.id));
        assert_eq!(
            panel
                .active_connection(first.id)
                .expect("active")
                .session
                .id,
            session.id
        );
        assert_eq!(session.grant(), Grant::None);
        assert!(session.active());
        assert!(panel.query_targets.is_empty());
        assert!(panel.expanded.is_empty());
        assert!(panel.results.is_empty());
        assert!(panel.refresh.is_none());

        panel.selected = Some(second.id);
        assert_eq!(selected(&panel, books(None)), MissingTable);
        let mut qualified = books(None);
        qualified.catalog = Some("first");
        assert_eq!(selected(&panel, qualified), Unknown);
        panel.sources.retain(|saved| saved.source != second);
        assert_eq!(selected(&panel, books(None)), Disconnected);
        panel.selected = Some(first.id);
        session.close();
        assert_eq!(selected(&panel, books(None)), Disconnected);
        panel.disconnect(first.id);
        assert_eq!(selected(&panel, books(None)), Disconnected);
    }

    #[gpui::test]
    fn pending_failed_or_stale_entries_never_drive_a_lookup(cx: &mut TestAppContext) {
        let mut panel = empty_panel(cx);
        let source = source("first");
        install(&mut panel, &source, "books");
        panel.selected = Some(source.id);
        let (revision, stale) = panel.catalogs.remove(&source.id).expect("catalog");
        assert!(stale.peek().is_some());
        assert_eq!(selected(&panel, books(None)), Unknown);

        let pending: CatalogLookup =
            Task::ready(Ok(Arc::new(Page::new(&["name", "type"])))).shared();
        panel
            .catalogs
            .insert(source.id, (revision, pending.clone()));
        assert_eq!(selected(&panel, books(None)), Unknown);
        assert!(pending.peek().is_none());
        let failed: CatalogLookup = Task::ready(Err("failed".into())).shared();
        assert!(matches!(failed.clone().now_or_never(), Some(Err(_))));
        panel.catalogs.insert(source.id, (revision, failed));
        assert_eq!(selected(&panel, books(None)), Unknown);

        panel.disconnect(source.id);
        install(&mut panel, &source, "orders");
        panel.selected = Some(source.id);
        assert_eq!(selected(&panel, books(None)), MissingTable);
        panel.catalogs.insert(source.id, (revision, stale));
        assert_eq!(selected(&panel, books(None)), Unknown);
    }

    #[gpui::test]
    fn columns_do_not_cross_databases_or_survive_a_change_of_grant(cx: &mut TestAppContext) {
        let mut panel = empty_panel(cx);
        let source = source("first");
        let id = source.id;
        install(&mut panel, &source, "books");
        panel.selected = Some(id);
        let key = (id, source.database.clone(), "books".to_string());
        let columns = vec![("id".into(), "ignored definition".into())];
        panel.expanded.insert(
            (id, "other".into(), "books".into()),
            Columns::Ready(columns.clone()),
        );
        assert_eq!(selected(&panel, books(Some("id"))), Unknown);

        let completion = Task::ready(Ok(columns.clone())).shared();
        panel
            .connections
            .get_mut(&id)
            .expect("active")
            .columns
            .insert("books".into(), completion.clone());
        assert_eq!(selected(&panel, books(Some("id"))), Unknown);
        assert!(completion.peek().is_none());
        assert!(matches!(completion.now_or_never(), Some(Ok(_))));
        assert_eq!(selected(&panel, books(Some("id"))), Matched);
        panel
            .expanded
            .insert(key.clone(), Columns::Failed("failed".into()));
        assert_eq!(selected(&panel, books(Some("id"))), Unknown);
        panel.expanded.insert(key, Columns::Ready(columns));
        assert_eq!(selected(&panel, books(Some("title"))), MissingColumn);
        panel.refresh = Some(Task::ready(()));
        assert_eq!(selected(&panel, books(Some("id"))), Unknown);
        panel.refresh = None;

        for grant in [Grant::Metadata, Grant::None] {
            let connection = panel.connections.get_mut(&id).expect("active");
            let previous = connection.session.clone();
            previous.close();
            connection.session = previous.renew(grant);
            connection.columns.clear();
            connection.revision = Uuid::new_v4();
            let next = (connection.revision, ready_catalog(connection.page.clone()));
            panel.clear_children(&source);
            assert_eq!(selected(&panel, books(None)), Unknown);
            panel.catalogs.insert(id, next);
            assert_eq!(selected(&panel, books(None)), Matched);
            assert_eq!(selected(&panel, books(Some("id"))), Unknown);
            assert_eq!(
                panel.active_connection(id).expect("active").session.grant(),
                grant
            );
            assert!(!previous.active());
        }
        panel.invalidate_metadata(&source);
        assert_eq!(selected(&panel, books(None)), Unknown);
    }

    #[gpui::test]
    fn production_and_independent_sql_tabs_do_not_supply_a_target(cx: &mut TestAppContext) {
        let mut panel = empty_panel(cx);
        let mut source = source("first");
        source.production = true;
        install(&mut panel, &source, "books");
        panel.selected = Some(source.id);
        assert_eq!(selected(&panel, books(None)), Unknown);
        panel.disconnect(source.id);
        source.production = false;
        source.engine = Engine::Mysql;
        source.database.clear();
        install(&mut panel, &source, "catalog");
        panel.selected = Some(source.id);
        let mut branch = source.clone();
        branch.database = "catalog".into();
        let tab = fixture(&branch, "books");
        let owner = Arc::new(tab.session.id);
        panel.query_targets.insert(
            *owner,
            QueryTarget {
                connection: tab,
                owners: Arc::downgrade(&owner),
            },
        );
        assert_eq!(selected(&panel, books(None)), Unknown);
        assert!(
            panel
                .active_connection(source.id)
                .expect("instance")
                .session
                .source()
                .lists_databases()
        );
        assert_eq!(panel.query_targets.len(), 1);
    }

    #[gpui::test]
    async fn navigating_a_mapping_uses_only_loaded_nodes_in_the_captured_session(
        cx: &mut TestAppContext,
    ) {
        let (owner, cx) = crate::java_orm::tests::workspace(cx).await;
        cx.update(|_, cx| cx.set_global(db::AppDatabase::test_new()));
        owner.update_in(cx, crate::add_to_workspace);
        cx.run_until_parked();
        let panel = owner
            .read_with(cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
            .expect("panel");
        let source = source("first");
        let fields = Task::ready(Ok(vec![("Title".into(), "TEXT".into())])).shared();
        panel.update(cx, |state, cx| {
            install(state, &source, "Books");
            state.selected = Some(source.id);
            state
                .connections
                .get_mut(&source.id)
                .expect("active")
                .columns
                .insert("Books".into(), fields.clone());
            cx.notify();
        });
        cx.run_until_parked();
        let capture = |cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| {
                let get = cx.global::<editor::TableNavigationProvider>().0;
                get(&owner, cx).expect("active catalog")
            })
        };
        let link = capture(cx);
        let mut table = Table {
            name: "\"Books\"".into(),
            catalog: None,
            schema: None,
            column: Some("\"Title\"".into()),
            explicit: true,
        };
        let reveal = |link: &RelatedTables, table: &Table, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| link.update(cx, |link, cx| link.reveal(table, window, cx)))
        };
        assert!(!reveal(&link, &table, cx));
        assert!(
            fields.peek().is_none(),
            "navigation started a metadata task"
        );
        assert!(matches!(fields.clone().now_or_never(), Some(Ok(_))));
        table.explicit = false;
        assert!(!reveal(&link, &table, cx));
        table.explicit = true;
        assert!(reveal(&link, &table, cx));
        panel.read_with(cx, |state, _| {
            assert_eq!(state.selected_mapping(), Some(("Books", Some("Title"))));
            assert!(state.refresh.is_none() && state.query_targets.is_empty());
            assert_eq!(state.selected, Some(source.id));
        });
        table.column = None;
        assert!(reveal(&link, &table, cx));
        assert!(panel.read_with(cx, |state, _| state.selected_mapping()
            == Some(("Books", None))));

        panel.update(cx, |state, cx| {
            state.disconnect(source.id);
            install(state, &source, "Books");
            state.selected = Some(source.id);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(
            !reveal(&link, &table, cx),
            "a replacement session revived a stale chooser"
        );
        let fresh = capture(cx);
        panel.update(cx, |state, _| {
            let connection = state.connections.get_mut(&source.id).expect("active");
            connection.page = Page::new(&["name", "type"]);
            connection.filter = "orders".into();
        });
        assert!(
            !reveal(&fresh, &table, cx),
            "navigation should not request another page"
        );
        panel.read_with(cx, |state, _| {
            assert!(state.refresh.is_none() && state.query_targets.is_empty());
            assert_eq!(
                state.active_connection(source.id).expect("active").filter,
                "orders"
            );
            assert!(state.selected_mapping().is_none());
        });
    }

    #[gpui::test]
    async fn visible_results_are_invalidated_by_workspace_restrictions(cx: &mut TestAppContext) {
        let mut panel = empty_panel(cx);
        let source = source("first");
        install(&mut panel, &source, "books");
        panel.selected = Some(source.id);
        let status = |panel: &DatabasePanel, cx: &App| check(panel, None, None, "books", None, cx);
        assert_eq!(cx.update(|cx| status(&panel, cx)), Disconnected);
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            trusted_worktrees::init(Default::default(), cx);
        });
        let files = fs::FakeFs::new(cx.executor());
        files
            .insert_tree(util::path!("/local"), serde_json::json!({}))
            .await;
        let project =
            project::Project::test_with_worktree_trust(files, [util::path!("/local").as_ref()], cx)
                .await;
        let (store, tree, trust) = project.read_with(cx, |project, cx| {
            (
                project.worktree_store(),
                project
                    .worktrees(cx)
                    .next()
                    .expect("test worktree")
                    .read(cx)
                    .id(),
                TrustedWorktrees::try_get_global(cx).expect("trust store"),
            )
        });
        let (multi, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        panel.workspace = workspace.downgrade();
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            );
        });
        assert_eq!(cx.update(|_, cx| status(&panel, cx)), Matched);
        trust.update(cx, |trust, cx| {
            trust.restrict(
                store.downgrade(),
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            );
        });
        assert_eq!(cx.update(|_, cx| status(&panel, cx)), Unknown);
    }
}
