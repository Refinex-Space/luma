use super::spring::{selected, wait_for};
use anyhow::{Context as _, Result, ensure};
use database_ui::java_orm as ui;
use editor::{
    Editor, SelectionEffects,
    actions::{GoToPersistenceMapping, ShowPersistence},
    scroll::Autoscroll,
};
use gpui::{Entity, Focusable as _, Modifiers, VisualTestAppContext, WindowHandle};
use language::{Point, point_to_lsp};
use project::java_orm::{Kind, OrmIndex};
use rope::Rope;
use serde_json::json;
use std::{fs, path::Path, sync::Arc, time::Instant};
use workspace::{MultiWorkspace, Workspace};

pub(super) const MAPPER: &str = "library/src/main/java/com/example/crm/CustomerMapper.java";
const XML: &str = "application/src/main/resources/mappers/CustomerMapper.xml";
const CUSTOMER: &str = "library/src/main/java/com/example/crm/Customer.java";

pub(super) fn fixtures(root: &Path, prepared: &Path) -> Result<()> {
    for path in [
        MAPPER,
        XML,
        CUSTOMER,
        "library/src/main/java/com/example/crm/Account.java",
        "library/src/main/java/com/example/crm/Organization.java",
        "library/src/main/java/com/example/crm/LegacyRecord.java",
        "library/src/main/resources/hibernate/LegacyRecord.hbm.xml",
        "application/src/main/java/com/example/store/BaseRepository.java",
        "application/src/main/java/com/example/store/AccountRepository.java",
        "application/src/main/java/com/example/store/CustomerRepository.java",
    ] {
        let source = prepared.join(path);
        let metadata = source.symlink_metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.len() <= 2 * 1024 * 1024
                && source.canonicalize()? == source,
            "Invalid persistence fixture input"
        );
        let target = root.join(path);
        fs::create_dir_all(target.parent().context("Missing source directory")?)?;
        fs::copy(&source, &target)?;
    }
    Ok(())
}

struct Probe<'a> {
    handle: WindowHandle<MultiWorkspace>,
    workspace: Entity<Workspace>,
    root: &'a Path,
    output: &'a Path,
}

impl Probe<'_> {
    fn capture(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.update_window(self.handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let image = cx.capture_screenshot(self.handle.into())?;
        ensure!(
            image.width() > 0 && image.height() > 0,
            "Missing persistence pixels"
        );
        let mut file = tempfile::NamedTempFile::new_in(self.output)?;
        image.write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(self.output.join(format!("{name}.png")))?;
        println!("Captured {name}");
        Ok(())
    }

    fn open_mapper(&self, caret: Point, cx: &mut VisualTestAppContext) -> Result<()> {
        let path = cx
            .read(|cx| {
                self.workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .find_project_path(self.root.join(MAPPER), cx)
            })
            .context("Missing imported mapper")?;
        let task = cx.update_window(self.handle.into(), |_, window, cx| {
            self.workspace.update(cx, |workspace, cx| {
                workspace.open_path(path, None, true, window, cx)
            })
        })?;
        cx.background_executor.allow_parking();
        let opened = cx.foreground_executor.block_test(task);
        cx.background_executor.forbid_parking();
        let editor = opened?
            .downcast::<Editor>()
            .context("Expected a Java editor")?;
        cx.update_window(self.handle.into(), |_, window, cx| {
            editor.update(cx, |editor, cx| {
                editor.change_selections(
                    SelectionEffects::scroll(Autoscroll::center()),
                    window,
                    cx,
                    |selections| selections.select_ranges([caret..caret]),
                );
            });
            window.focus(&editor.focus_handle(cx), cx);
            window.refresh();
        })?;
        cx.run_until_parked();
        cx.capture_screenshot(self.handle.into())?;
        Ok(())
    }

    fn expect_source(
        &self,
        relative: &str,
        position: lsp::Position,
        symbol: &str,
        cx: &VisualTestAppContext,
    ) -> Result<()> {
        let path = self.root.join(relative);
        wait_for(cx, 45, relative, |cx| {
            let workspace = self.workspace.read(cx);
            if let Some(index) = ui::ready(workspace, cx) {
                anyhow::bail!(
                    "Expected source navigation, found {} mapping rows (incomplete={})",
                    index.rows.len(),
                    index.incomplete
                );
            }
            Ok(selected(workspace, &path, position, symbol, cx).map(|_| ()))
        })
    }

    fn inspect(&self, cx: &mut VisualTestAppContext) -> Result<Arc<OrmIndex>> {
        cx.dispatch_action(self.handle.into(), ShowPersistence);
        wait_for(cx, 45, "persistence mappings", |cx| {
            Ok(ui::ready(self.workspace.read(cx), cx))
        })
    }

    fn select(&self, position: usize, id: usize, cx: &mut VisualTestAppContext) -> Result<()> {
        for _ in 0..position {
            cx.simulate_keystrokes(self.handle.into(), "down");
        }
        wait_for(cx, 5, "selected mapping", |cx| {
            Ok((ui::selection(self.workspace.read(cx), cx) == Some(id)).then_some(()))
        })
    }

    fn catalog(&self, login: usize, cx: &mut VisualTestAppContext) -> Result<()> {
        let panel = cx
            .read(|cx| {
                self.workspace
                    .read(cx)
                    .panel::<database_ui::DatabasePanel>(cx)
            })
            .context("Database panel")?;
        let catalog = self.handle.update(cx, |_, window, cx| {
            ui::MappingFixture::connect(&self.workspace, window, cx)
        })??;
        wait_for(cx, 15, "SQLite catalog", |cx| {
            Ok(catalog.ready(cx)?.then_some(()))
        })?;
        let request = self
            .handle
            .update(cx, |_, window, cx| catalog.describe(window, cx))?;
        cx.background_executor.allow_parking();
        let columns = cx.foreground_executor.block_test(request);
        cx.background_executor.forbid_parking();
        ensure!(columns?.iter().any(|(column, _)| column == "login_name"));
        let audit = paths::database_dir().join("database-audit.log");
        ensure!(audit.starts_with(paths::home_dir()) && audit.canonicalize()? == audit);
        let before = fs::read(&audit)?;
        ensure!(
            !before.is_empty(),
            "Expected audited catalog and column loads"
        );
        self.capture("05a-loaded", cx)?;
        let button = cx
            .read(|cx| catalog.reveal_bounds(self.workspace.read(cx), cx))
            .context("Missing cached mapping action")?;
        println!("Cached column button bounds {button:?}");
        let point = gpui::point(
            button.left() + gpui::px(36.).min(button.size.width * 0.5),
            button.center().y,
        );
        ensure!(button.contains(&point));
        cx.simulate_click(self.handle.into(), point, Modifiers::none());
        wait_for(cx, 5, "Selected cached column", |cx| {
            Ok(
                (panel.read(cx).selected_mapping() == Some(("customers", Some("login_name"))))
                    .then_some(()),
            )
        })?;
        self.capture("05b-database", cx)?;
        let focused = |cx: &mut VisualTestAppContext| {
            self.handle.update(cx, |_, window, cx| {
                panel.focus_handle(cx).contains_focused(window, cx)
            })
        };
        ensure!(focused(cx)?, "The database tree did not acquire focus");
        cx.simulate_keystrokes(self.handle.into(), "escape");
        cx.run_until_parked();
        ensure!(
            !focused(cx)?
                && cx.read(|cx| ui::selection(self.workspace.read(cx), cx)) == Some(login),
            "Did not return to the original mapping"
        );
        self.capture("05c-return", cx)?;
        cx.update(|cx| catalog.disconnect(cx));
        self.capture("05d-disconnected", cx)?;
        ensure!(
            cx.read(|cx| catalog.reveal_bounds(self.workspace.read(cx), cx))
                .is_none()
        );
        ensure!(
            fs::read(audit)? == before,
            "Mapping navigation issued a database operation"
        );
        println!(
            "Located the cached SQLite column, restored focus and mapping, disconnected, no additional database operations"
        );
        Ok(())
    }

    fn exercise(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        let source_store = cx.read(|cx| db::kvp::KeyValueStore::global(cx));
        let key = "luma.database.v1.0";
        ensure!(
            source_store.read_kvp(key)?.is_none(),
            "Expected empty data sources"
        );

        let (caret, java_position) = marker(&self.root.join(MAPPER), "findOne")?;
        let (_, xml_position) = marker(&self.root.join(XML), "findOne")?;
        let (_, column_position) = marker(&self.root.join(CUSTOMER), "login;")?;
        self.open_mapper(caret, cx)?;
        let started = Instant::now();
        cx.dispatch_action(self.handle.into(), GoToPersistenceMapping);
        self.expect_source(XML, xml_position, "findOne", cx)?;
        let forward = started.elapsed();
        self.capture("01-java-to-xml", cx)?;

        let started = Instant::now();
        cx.dispatch_action(self.handle.into(), GoToPersistenceMapping);
        self.expect_source(MAPPER, java_position, "findOne", cx)?;
        let reverse = started.elapsed();
        self.capture("02-xml-to-java", cx)?;

        let started = Instant::now();
        let index = self.inspect(cx)?;
        let open = started.elapsed();
        let selected = cx
            .read(|cx| ui::selection(self.workspace.read(cx), cx))
            .and_then(|id| index.rows.get(id))
            .context("Missing selected mapper statement")?;
        let sql = selected.sql.as_deref().context("Missing SQL preview")?;
        ensure!(
            !index.incomplete
                && selected.kind == Kind::Statement
                && selected.primary.path == self.root.join(XML)
                && selected.primary.range.start == xml_position
                && sql.contains("customer_id, login_name")
                && sql.contains("FROM customers")
                && sql.contains("#{customerId}"),
            "Expected expanded mapper SQL and bound parameter"
        );
        self.capture("03-sql", cx)?;
        let compact = cx
            .read(|cx| ui::compact(self.workspace.read(cx), cx))
            .context("Missing persistence layout")?;
        ensure!(
            compact == std::env::var_os("LUMA_BEAN_COMPACT").is_some(),
            "Unexpected persistence layout"
        );
        let entity = index
            .rows
            .iter()
            .position(|row| {
                row.kind == Kind::Entity
                    && row.primary.path == self.root.join(CUSTOMER)
                    && row
                        .table
                        .as_ref()
                        .is_some_and(|table| table.name == "customers")
            })
            .context("Missing customers entity")?;
        cx.simulate_keystrokes(self.handle.into(), "home");
        self.select(entity, entity, cx)?;
        self.capture("04-entity", cx)?;

        let login = index
            .rows
            .iter()
            .position(|row| {
                row.kind == Kind::Attribute
                    && row.primary.path == self.root.join(CUSTOMER)
                    && row.table.as_ref().is_some_and(|table| {
                        table.name == "customers" && table.column.as_deref() == Some("login_name")
                    })
            })
            .context("Missing customers.login_name")?;
        let query = "login_name";
        let matches = index.search(query, None);
        let first = matches.first().copied().context("Empty column search")?;
        let position = matches
            .iter()
            .position(|id| *id == login)
            .context("Missing column search result")?;
        cx.simulate_keystrokes(self.handle.into(), "/");
        cx.capture_screenshot(self.handle.into())?;
        let started = Instant::now();
        cx.simulate_input(self.handle.into(), query);
        self.select(0, first, cx)?;
        let search = started.elapsed();
        self.select(position, login, cx)?;
        self.capture("05-column", cx)?;
        if std::env::var_os("LUMA_RELATED_PROBE").is_some() {
            self.catalog(login, cx)?;
        }
        cx.simulate_keystrokes(self.handle.into(), "enter");
        let field = index.rows.get(login).context("Missing column mapping")?;
        ensure!(
            field.primary.range.start == column_position,
            "Unexpected login field declaration"
        );
        self.expect_source(CUSTOMER, column_position, "login", cx)?;
        self.capture("06-column-source", cx)?;
        let empty_sources = source_store.read_kvp(key)?.is_none();
        ensure!(empty_sources, "Unexpected saved data source");
        let metrics = json!({
            "compact": compact,
            "rows": index.rows.len(), "incomplete": index.incomplete, "search_matches": matches.len(),
            "java_to_xml": xml_position, "xml_to_java": java_position, "empty_sources": empty_sources,
            "sql_bytes": sql.len(), "entity": index.rows.get(entity).and_then(|row| row.table.as_ref()).map(|table| &table.name),
            "column": field.table.as_ref().and_then(|table| table.column.as_ref()), "column_position": column_position,
            "forward_us": forward.as_micros(), "reverse_us": reverse.as_micros(),
            "open_us": open.as_micros(), "search_us": search.as_micros(),
        });
        fs::write(
            self.output.join("metrics.json"),
            serde_json::to_vec_pretty(&metrics)?,
        )?;
        println!("Persistence replay {metrics}");
        Ok(())
    }
}

fn marker(path: &Path, marker: &str) -> Result<(Point, lsp::Position)> {
    let text = fs::read_to_string(path)?;
    let mut offsets = text.match_indices(marker);
    let (offset, _) = offsets.next().context("Missing fixture symbol")?;
    ensure!(offsets.next().is_none(), "Ambiguous fixture symbol");
    let source = Rope::from(text.as_str());
    Ok((
        source.offset_to_point(offset),
        point_to_lsp(source.offset_to_point_utf16(offset)),
    ))
}

pub(super) fn preview(
    handle: WindowHandle<MultiWorkspace>,
    root: &Path,
    output: &Path,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let workspace = handle.update(cx, |multi, _, _| multi.workspace().clone())?;
    let probe = Probe {
        handle,
        root,
        output,
        workspace,
    };
    if let Err(error) = probe.exercise(cx) {
        probe.capture("failed", cx)?;
        return Err(error);
    }
    Ok(())
}
