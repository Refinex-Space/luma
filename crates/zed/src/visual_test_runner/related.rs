use super::spring::{selected, wait_for};
use anyhow::{Context as _, Result, ensure};
use editor::{Editor, SelectionEffects, actions::GoToRelated, scroll::Autoscroll};
use gpui::{Entity, Focusable as _, Modifiers, VisualTestAppContext, WindowHandle};
use language::{Point, point_to_lsp};
use lsp_locations::spring::related::{Snapshot, snapshot};
use project::spring::{configuration::BindingKind, fixture::BEAN_PROBE, related::Relation};
use rope::Rope;
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};
use workspace::{MultiWorkspace, Workspace};

pub(super) fn theme_name(output: &Path) -> &'static str {
    if output.ends_with("dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    }
}

pub(super) struct Probe<'a> {
    pub(super) handle: WindowHandle<MultiWorkspace>,
    pub(super) workspace: Entity<Workspace>,
    pub(super) root: &'a Path,
    pub(super) output: &'a Path,
}

impl Probe<'_> {
    pub(super) fn capture(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.update_window(self.handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let image = cx.capture_screenshot(self.handle.into())?;
        ensure!(
            image.width() > 0 && image.height() > 0,
            "Missing navigation pixels"
        );
        if std::env::var_os("LUMA_RELATED_PROBE").is_some() {
            use theme::ActiveTheme as _;
            let expected = theme_name(self.output);
            ensure!(
                cx.read(|cx| cx.theme().name.as_ref() == expected),
                "Theme changed before {name}"
            );
            let mut samples = 0;
            let mut light = 0;
            for pixel in image.pixels().step_by(97) {
                let [red, green, blue, alpha] = pixel.0;
                if alpha > 200 {
                    samples += 1;
                    if u16::from(red) + u16::from(green) + u16::from(blue) > 3 * 128 {
                        light += 1;
                    }
                }
            }
            ensure!(
                samples > 0 && (light * 2 < samples) == self.output.ends_with("dark"),
                "The rendered surface of {name} differs from {expected}"
            );
        }
        let mut file = tempfile::NamedTempFile::new_in(self.output)?;
        image.write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(self.output.join(format!("{name}.png")))?;
        println!("Captured {name}");
        Ok(())
    }

    pub(super) fn open_source(
        &self,
        relative: &str,
        caret: Point,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        let path = cx
            .read(|cx| {
                self.workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .find_project_path(self.root.join(relative), cx)
            })
            .context("Missing source")?;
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
            .context("Expected a source editor")?;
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

    pub(super) fn expect_source(
        &self,
        relative: &str,
        position: lsp::Position,
        symbol: &str,
        cx: &VisualTestAppContext,
    ) -> Result<()> {
        let path = self.root.join(relative);
        wait_for(cx, 45, relative, |cx| {
            let workspace = self.workspace.read(cx);
            if let Some(index) = database_ui::java_orm::ready(workspace, cx) {
                anyhow::bail!(
                    "Expected source navigation, found {} mapping rows (incomplete={})",
                    index.rows.len(),
                    index.incomplete
                );
            }
            if let Some(results) = snapshot(workspace, cx) {
                anyhow::bail!(
                    "Expected a unique target, got {:?} incomplete={}",
                    results.rows,
                    results.incomplete
                );
            }
            Ok(selected(workspace, &path, position, symbol, cx).map(|_| ()))
        })
    }
}

pub(super) fn marker(path: &Path, marker: &str) -> Result<(Point, lsp::Position)> {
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

impl Probe<'_> {
    fn visit(
        &self,
        relative: &str,
        token: &str,
        cx: &mut VisualTestAppContext,
    ) -> Result<lsp::Position> {
        let (point, start) = marker(&self.root.join(relative), token)?;
        self.open_source(relative, point, cx)?;
        self.check_focus(cx)?;
        Ok(start)
    }

    fn check_focus(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        self.handle.update(cx, |_, window, cx| {
            let editor = self
                .workspace
                .read(cx)
                .active_item_as::<Editor>(cx)
                .context("Active editor")?;
            ensure!(
                editor.focus_handle(cx).contains_focused(window, cx),
                "Source lost focus"
            );
            ensure!(
                window.is_action_available(&GoToRelated, cx),
                "No related-symbol action at source"
            );
            Ok(())
        })?
    }

    fn key(&self, keys: &str, cx: &mut VisualTestAppContext) {
        cx.simulate_keystrokes(self.handle.into(), keys);
        cx.run_until_parked();
    }

    fn query(&self, cx: &mut VisualTestAppContext) -> Result<Snapshot> {
        self.check_focus(cx)?;
        let started = Instant::now();
        self.key("ctrl-cmd-up", cx);
        let results = wait_for(cx, 15, "related symbols", |cx| {
            Ok(snapshot(self.workspace.read(cx), cx))
        })?;
        println!(
            "Received {} related symbols in {:?}, incomplete {}",
            results.rows.len(),
            started.elapsed(),
            results.incomplete
        );
        ensure!(
            !results.rows.is_empty() && results.selected == 0,
            "No initial selection"
        );
        ensure!(
            results.rows.iter().all(|(_, name, _)| ![
                "x-tenant",
                "x-mode",
                "base-yml",
                "base-properties",
                "select ",
                " from "
            ]
            .iter()
            .any(|value| name.contains(value))),
            "Related symbols included a request condition, setting value or SQL"
        );
        Ok(results)
    }

    fn filter(
        &self,
        text: &str,
        expected: Relation,
        cx: &mut VisualTestAppContext,
    ) -> Result<Snapshot> {
        cx.capture_screenshot(self.handle.into())?;
        cx.simulate_input(self.handle.into(), text);
        let result = wait_for(cx, 5, "one related symbol after filtering", |cx| {
            Ok(snapshot(self.workspace.read(cx), cx).filter(|s| s.rows.len() == 1))
        })?;
        ensure!(
            result.rows.first().is_some_and(|row| row.0 == expected),
            "Unexpected filtered kind"
        );
        Ok(result)
    }

    fn back(
        &self,
        relative: &str,
        position: lsp::Position,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        self.key("cmd-alt-left", cx);
        self.expect_source(relative, position, "", cx)?;
        self.check_focus(cx)
    }

    fn bean(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        let source = self.visit(BEAN_PROBE, "encoder)", cx)?;
        self.capture("01-injection", cx)?;
        let choices = self.query(cx)?;
        ensure!(
            choices.rows.len() == 2
                && choices
                    .rows
                    .iter()
                    .all(|(kind, _, uncertain)| { *kind == Relation::Bean && *uncertain }),
            "Ambiguous injection was not presented as two uncertain providers"
        );
        self.capture("02-beans", cx)?;
        self.key("down", cx);
        ensure!(
            cx.read(|cx| snapshot(self.workspace.read(cx), cx))
                .is_some_and(|state| state.selected == 1)
        );
        self.capture("03-second", cx)?;
        self.key("escape", cx);
        self.expect_source(BEAN_PROBE, source, "", cx)?;
        self.check_focus(cx)?;
        self.capture("04-cancelled", cx)?;
        self.query(cx)?;
        self.filter("TextCodec", Relation::Bean, cx)?;
        self.capture("05-filtered", cx)?;
        self.key("enter", cx);
        let (_, target) = marker(&self.root.join(BEAN_PROBE), "TextCodec implements")?;
        self.expect_source(BEAN_PROBE, target, "TextCodec", cx)?;
        self.capture("06-provider", cx)?;
        self.back(BEAN_PROBE, source, cx)?;
        self.capture("07-return", cx)?;
        let source = self.visit(BEAN_PROBE, "forced,", cx)?;
        self.key("ctrl-cmd-up", cx);
        let (_, target) = marker(&self.root.join(BEAN_PROBE), "BackupRoute implements")?;
        self.expect_source(BEAN_PROBE, target, "BackupRoute", cx)?;
        self.capture("08-qualified", cx)?;
        self.back(BEAN_PROBE, source, cx)?;
        self.visit(BEAN_PROBE, "encoder)", cx)?;
        self.query(cx)?;
        cx.update(|cx| {
            let editor = self
                .workspace
                .read(cx)
                .active_item_as::<Editor>(cx)
                .context("Injected Java editor")?;
            let buffer = editor
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
                .context("Java source")?;
            buffer.update(cx, |buffer, cx| buffer.edit([(0..0, " ")], None, cx));
            anyhow::Ok(())
        })?;
        wait_for(cx, 5, "retire after editing", |cx| {
            Ok(snapshot(self.workspace.read(cx), cx)
                .is_none()
                .then_some(()))
        })?;
        self.capture("09-invalidated", cx)?;
        self.key("ctrl-cmd-up", cx);
        self.expect_notice(cx)?;
        self.capture("10-unsaved", cx)?;
        println!(
            "Ambiguity, keyboard filter, cancel, same-file back, qualifier and unsaved buffer verified"
        );
        Ok(())
    }

    fn expect_notice(&self, cx: &VisualTestAppContext) -> Result<()> {
        wait_for(cx, 20, "navigation notice", |cx| {
            let workspace = self.workspace.read(cx);
            ensure!(snapshot(workspace, cx).is_none(), "Unexpected choices");
            Ok(workspace
                .has_notification(&workspace::notifications::NotificationId::unique::<
                    GoToRelated,
                >())
                .then_some(()))
        })
    }

    fn editor_menu(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        self.check_focus(cx)?;
        cx.dispatch_action(self.handle.into(), editor::actions::OpenContextMenu);
        for _ in 0..3 {
            cx.capture_screenshot(self.handle.into())?;
            self.handle.update(cx, |_, window, cx| {
                window.simulate_next_frame(cx);
            })?;
            cx.run_until_parked();
        }
        ensure!(
            self.handle.update(cx, |_, window, cx| {
                self.workspace
                    .read(cx)
                    .active_item_as::<Editor>(cx)
                    .is_some_and(|editor| editor.read(cx).mouse_menu_is_focused(window, cx))
            })?,
            "The editor menu did not receive focus"
        );
        self.key("home down down down down", cx);
        self.capture("06a-context-menu", cx)?;
        self.key("enter", cx);
        wait_for(cx, 10, "related symbols from the editor menu", |cx| {
            Ok(snapshot(self.workspace.read(cx), cx)
                .filter(|state| state.rows.iter().any(|row| row.0 == Relation::Handler)))
        })?;
        self.capture("06b-from-menu", cx)?;
        Ok(())
    }

    fn endpoint(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        let contract = "library/src/main/java/sample/ItemApi.java";
        let controller = "application/src/main/java/sample/ItemController.java";
        self.visit(contract, "package sample", cx)?;
        self.key("ctrl-cmd-up", cx);
        self.expect_notice(cx)?;
        self.capture("00-no-results", cx)?;
        cx.advance_clock(Duration::from_secs(6));
        let start = self.visit(contract, "history(", cx)?;
        self.capture("01-contract", cx)?;
        let choices = self.query(cx)?;
        ensure!(
            choices
                .rows
                .iter()
                .any(|(relation, terms, _)| *relation == Relation::Handler
                    && terms.contains("application"))
                && choices
                    .rows
                    .iter()
                    .any(|(relation, terms, _)| *relation == Relation::RequestMapping
                        && terms.contains("library")),
            "Wrong owner for handler or inherited mapping"
        );
        self.capture("02-targets", cx)?;
        self.filter("ItemController.history /v2/items", Relation::Handler, cx)?;
        self.capture("03-handler-only", cx)?;
        let selected = cx
            .read(|cx| snapshot(self.workspace.read(cx), cx))
            .and_then(|s| s.selected_bounds)
            .context("Missing related handler bounds")?;
        ensure!(selected.size.width > gpui::px(1.) && selected.size.height > gpui::px(1.));
        cx.simulate_click(self.handle.into(), selected.center(), Modifiers::none());
        cx.run_until_parked();
        let (_, target) = marker(&self.root.join(controller), "history(")?;
        self.expect_source(controller, target, "history", cx)?;
        self.capture("04-controller", cx)?;
        self.query(cx)?;
        self.capture("05-reverse", cx)?;
        self.key("escape", cx);
        self.back(contract, start, cx)?;
        self.capture("06-back", cx)?;
        self.editor_menu(cx)?;
        self.filter("ItemController.history", Relation::Handler, cx)?;
        self.key("cmd-enter", cx);
        self.expect_source(controller, target, "history", cx)?;
        ensure!(
            cx.read(|cx| self.workspace.read(cx).panes().len()) == 2,
            "Split navigation did not create the adjacent editor"
        );
        self.capture("07-split", cx)?;
        println!("Inherited handler, click, reverse, Back and adjacent pane verified");
        Ok(())
    }

    fn configuration(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        let settings = "application/src/main/resources/application.yml";
        let java = "library/src/main/java/sample/ClientProperties.java";
        let source = self.visit(settings, "displayName:", cx)?;
        self.capture("01-key", cx)?;
        let choices = self.query(cx)?;
        ensure!(choices.rows.iter().any(|(kind, text, _)| *kind
            == Relation::Binding(BindingKind::Field)
            && text.contains("clientproperties.java")
            && text.contains("library")));
        self.capture("02-definitions", cx)?;
        self.filter(
            "clientproperties",
            Relation::Binding(BindingKind::Field),
            cx,
        )?;
        self.capture("03-field-only", cx)?;
        self.key("enter", cx);
        let (_, mut position) = marker(&self.root.join(java), "private String displayName;")?;
        position.character += "private String ".len() as u32;
        self.expect_source(java, position, "displayName", cx)?;
        self.capture("04-field", cx)?;
        self.query(cx)?;
        self.filter("application.yml", Relation::Configuration, cx)?;
        self.capture("05-yaml-only", cx)?;
        self.key("enter", cx);
        self.expect_source(settings, source, "displayName", cx)?;
        self.capture("06-yaml", cx)?;
        let state = self.query(cx)?;
        ensure!(
            state
                .rows
                .iter()
                .any(|row| row.0 == Relation::Binding(BindingKind::Value))
        );
        let (store, tree, trust, server) = cx.read(|cx| {
            let project = self.workspace.read(cx).project().read(cx);
            let tree = project
                .find_project_path(self.root.join(settings), cx)
                .context("Missing configuration worktree")?
                .worktree_id;
            anyhow::Ok((
                project.worktree_store(),
                tree,
                project::trusted_worktrees::TrustedWorktrees::try_get_global(cx)
                    .context("Trust")?,
                super::spring::server(project, tree, cx).context("Spring Tools")?,
            ))
        })?;
        let access =
            collections::HashSet::from_iter([project::trusted_worktrees::PathTrust::Worktree(
                tree,
            )]);
        trust.update(cx, |trust, cx| {
            trust.restrict(store.downgrade(), access, cx)
        });
        wait_for(cx, 10, "revoked source and closed Spring Tools", |cx| {
            Ok((snapshot(self.workspace.read(cx), cx).is_none()
                && !server.is_connected()
                && server.process_id().is_none())
            .then_some(()))
        })?;
        self.capture("07-revoked", cx)?;
        println!("YAML to bound field and back verified by file, UTF-16 range and selected text");
        Ok(())
    }

    fn mapping(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        use super::java_orm::{CUSTOMER, MAPPER, XML};
        use project::spring::SpringStatus;
        wait_for(
            cx,
            12,
            "Spring classification of the offline ORM fixture",
            |cx| {
                let project = self.workspace.read(cx).project().read(cx);
                let tree = project
                    .find_project_path(self.root.join(MAPPER), cx)
                    .context("Missing mapper worktree")?
                    .worktree_id;
                Ok(project
                    .spring_project(tree)
                    .filter(|slot| matches!(slot.status, SpringStatus::NotConfigured))
                    .map(|_| ()))
            },
        )?;
        let start = self.visit(MAPPER, "findOne", cx)?;
        self.capture("01-method", cx)?;
        self.key("ctrl-cmd-up escape", cx);
        cx.advance_clock(Duration::from_millis(250));
        self.expect_source(MAPPER, start, "", cx)?;
        self.check_focus(cx)?;
        self.capture("01a-cancelled", cx)?;
        let now = Instant::now();
        let choices = self.query(cx)?;
        ensure!(
            choices.incomplete
                && matches!(choices.rows.as_slice(), [(Relation::Statement, _, false)]),
            "Without Spring Tools even one verified statement requires confirmation"
        );
        self.capture("01b-partial", cx)?;
        self.key("enter", cx);
        let (_, xml) = marker(&self.root.join(XML), "findOne")?;
        self.expect_source(XML, xml, "findOne", cx)?;
        println!("Related Mapper to statement {:?}", now.elapsed());
        self.capture("02-statement", cx)?;
        let now = Instant::now();
        self.key("ctrl-cmd-up", cx);
        self.expect_source(MAPPER, start, "findOne", cx)?;
        println!("Related XML to declaration {:?}", now.elapsed());
        self.capture("03-declaration", cx)?;
        let field = self.visit(CUSTOMER, "login;", cx)?;
        let initial = self.query(cx)?;
        ensure!(
            initial
                .rows
                .iter()
                .all(|(kind, _, _)| *kind != Relation::Column),
            "Column visible before catalog load"
        );
        self.capture("04-no-database", cx)?;
        self.key("escape", cx);
        let (catalog, audit, before) = self.connect_catalog(cx)?;
        self.visit(CUSTOMER, "login;", cx)?;
        self.query(cx)?;
        self.capture("05-with-column", cx)?;
        self.filter("customers.login_name", Relation::Column, cx)?;
        self.capture("06-filtered", cx)?;
        self.key("enter", cx);
        let panel = cx
            .read(|cx| {
                self.workspace
                    .read(cx)
                    .panel::<database_ui::DatabasePanel>(cx)
            })
            .context("Database panel")?;
        wait_for(cx, 5, "selected login_name", |cx| {
            Ok(
                (panel.read(cx).selected_mapping() == Some(("customers", Some("login_name"))))
                    .then_some(()),
            )
        })?;
        ensure!(self.handle.update(cx, |_, window, cx| {
            panel.focus_handle(cx).contains_focused(window, cx)
        })?);
        self.capture("07-column", cx)?;
        self.key("escape", cx);
        self.expect_source(CUSTOMER, field, "", cx)?;
        self.query(cx)?;
        self.filter("customers.login_name", Relation::Column, cx)?;
        cx.update(|cx| catalog.disconnect(cx));
        wait_for(cx, 5, "retire on disconnect", |cx| {
            Ok(snapshot(self.workspace.read(cx), cx)
                .is_none()
                .then_some(()))
        })?;
        self.capture("08-disconnect", cx)?;
        self.expect_source(CUSTOMER, field, "", cx)?;
        ensure!(
            before == fs::read(audit)?,
            "Related symbol navigation caused database activity"
        );
        println!(
            "Metadata visibility, column, Escape and disconnect verified with unchanged audit"
        );
        Ok(())
    }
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
    let result = if std::env::var_os("LUMA_ORM_PROBE").is_some() {
        probe.mapping(cx)
    } else if std::env::var_os("LUMA_SPRING_ENDPOINT_PROBE").is_some() {
        probe.endpoint(cx)
    } else if std::env::var_os("LUMA_SPRING_CONFIGURATION_PROBE").is_some() {
        probe.configuration(cx)
    } else {
        probe.bean(cx)
    };
    if let Err(error) = result {
        probe.capture("failed", cx)?;
        return Err(error);
    }
    Ok(())
}
