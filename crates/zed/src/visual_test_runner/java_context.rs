//! Real GPUI and worktree with a simulated JDT server and an external Agent stub.
use super::{
    add_visual_worktree, open_visual_window, run_visual_tests,
    spring::{selected, wait_for},
};
use acp_thread::StubAgentConnection;
use agent_settings::AgentSettings;
use agent_ui::{
    AgentPanel, ShowJavaContext,
    java_context::testing::{self, DECLARATION, Drive, JAVA, SOURCE, Snapshot},
    test_support::StubAgentServer,
};
use anyhow::{Context as _, Result, ensure};
use editor::{Editor, SelectionEffects, scroll::Autoscroll};
use gpui::{
    AppContext as _, Bounds, Entity, Focusable as _, VisualTestAppContext, WindowBounds,
    WindowHandle, WindowOptions, point, px, size,
};
use project::{
    LocalProjectFlags, Project,
    java_context::Operation,
    java_project::JavaImportStatus,
    trusted_worktrees::{self, PathTrust, TrustedWorktrees},
};
use settings::{Settings as _, ToolPermissionMode};
use std::{
    env, fs,
    path::{Component, Path},
    rc::Rc,
    sync::Arc,
};
use theme::ActiveTheme as _;
use workspace::{AppState, MultiWorkspace, Workspace};

const MAPPER: &str = "mappings/src/OrderMapper.xml";

pub(super) fn run_isolated(output: &Path) -> Result<()> {
    ensure!(
        output.is_absolute()
            && !output.components().any(|part| part == Component::ParentDir)
            && (output.ends_with("wide") || output.ends_with("compact")),
        "Expected an absolute wide or compact directory in LUMA_JAVA_CONTEXT_VISUAL"
    );
    let private = tempfile::Builder::new()
        .prefix("luma-java-context-")
        .tempdir_in("/private/tmp")?;
    let tmp = private.path().join("tmp");
    let home = private.path().join("home");
    let root = private.path().join("orders");
    fs::create_dir(&tmp)?;
    fs::create_dir_all(home.join("bin"))?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(root.join(JAVA), SOURCE)?;
    fs::create_dir_all(root.join("mappings/src"))?;
    fs::write(
        root.join(MAPPER),
        r#"<mapper namespace="shop.OrderMapper">
  <select id="findOrders">SELECT id FROM shop.orders</select>
</mapper>"#,
    )?;
    fs::create_dir_all(output)?;
    ensure!(
        output.canonicalize()? == output,
        "Avoid symlinks in the screenshot path"
    );

    // SAFETY: main calls this before starting GPUI. Keep installed tools, provider
    // credentials and the user's settings outside the disposable workspace.
    unsafe {
        for (key, _) in env::vars_os() {
            if !matches!(
                key.to_str(),
                Some(
                    "LANG"
                        | "LC_ALL"
                        | "ZED_STATELESS"
                        | "XPC_SERVICE_NAME"
                        | "XPC_FLAGS"
                        | "__CF_USER_TEXT_ENCODING"
                        | "LUMA_JAVA_CONTEXT_VISUAL"
                )
            ) {
                env::remove_var(key);
            }
        }
        env::set_var("HOME", &home);
        env::set_var("CFFIXED_USER_HOME", &home);
        env::set_var("TMPDIR", &tmp);
        env::set_var("PATH", home.join("bin"));
    }
    ensure!(
        paths::home_dir() == &home
            && paths::settings_file().starts_with(&home)
            && paths::data_dir().starts_with(&home),
        "Expected isolated UI settings and storage"
    );
    run_visual_tests(root, false)
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let compact = output.ends_with("compact");
    let width = if compact { 560 } else { 1280 };
    let theme = if compact { "Luma Light" } else { "Luma Dark" };
    cx.update(|cx| -> Result<()> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        Ok(())
    })?;
    let mut peers = testing::jdt(&app_state.languages, root);
    let project = cx.update(|cx| {
        trusted_worktrees::init(Default::default(), cx);
        Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            LocalProjectFlags {
                init_worktree_trust: true,
                watch_global_configs: false,
            },
            cx,
        )
    });
    let project = add_visual_worktree(project, root, cx)?;
    let (path, store, trust) = wait_for(cx, 10, "Java worktree", |cx| {
        let project = project.read(cx);
        let Some(path) = project.find_project_path(root.join(JAVA), cx) else {
            return Ok(None);
        };
        if project.entry_for_path(&path, cx).is_none() {
            return Ok(None);
        }
        Ok(Some((
            path,
            project.worktree_store(),
            TrustedWorktrees::try_get_global(cx).context("Missing worktree trust")?,
        )))
    })?;
    let tree = path.worktree_id;
    trust.update(cx, |trust, cx| {
        trust.trust(
            &store,
            [PathTrust::Worktree(tree)].into_iter().collect(),
            cx,
        )
    });
    let handle = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(width as f32), px(800.)),
            })),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
        },
    )?;
    let workspace = handle.update(cx, |multi, _, _| multi.workspace().clone())?;
    let task = cx.update_window(handle.into(), |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.open_path(path, None, true, window, cx)
        })
    })?;
    cx.background_executor.allow_parking();
    let item = cx.foreground_executor.block_test(task);
    cx.background_executor.forbid_parking();
    let editor = item?.downcast::<Editor>().context("Expected Java editor")?;
    wait_for(cx, 15, "Java project import", |cx| {
        let project = workspace.read(cx).project().read(cx);
        Ok(project
            .java_project(tree)
            .is_some_and(|state| *state.status() == JavaImportStatus::Ready)
            .then_some(()))
    })?;
    let _peer = peers.try_recv().context("Missing simulated JDT server")?;
    cx.update_window(handle.into(), |_, window, cx| -> Result<()> {
        let buffer = editor
            .read(cx)
            .active_buffer(cx)
            .context("Missing Java buffer")?;
        let caret = buffer
            .read(cx)
            .point_utf16_to_point(language::point_from_lsp(DECLARATION).0);
        editor.update(cx, |editor, cx| {
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::center()),
                window,
                cx,
                |selections| {
                    selections
                        .select_ranges([caret..language::Point::new(caret.row, caret.column + 10)]);
                },
            );
        });
        editor.focus_handle(cx).focus(window, cx);
        window.refresh();
        Ok(())
    })??;
    cx.run_until_parked();
    cx.capture_screenshot(handle.into())?;
    let probe = Probe {
        handle,
        workspace,
        output,
        width,
        theme,
    };
    if let Err(error) = probe.exercise(root, cx) {
        probe.capture("failed", cx)?;
        return Err(error);
    }
    trust.update(cx, |trust, cx| {
        trust.restrict(
            store.downgrade(),
            [PathTrust::Worktree(tree)].into_iter().collect(),
            cx,
        )
    });
    let state = probe.ready(cx)?;
    ensure!(
        state.blocked && state.page.is_none(),
        "Revoked preview retained Java evidence"
    );
    probe.capture("08-restricted", cx)?;
    ensure!(
        fs::read_to_string(root.join(JAVA))? == SOURCE,
        "Source changed"
    );
    cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
    cx.run_until_parked();
    Ok(())
}

struct Probe<'a> {
    handle: WindowHandle<MultiWorkspace>,
    workspace: Entity<Workspace>,
    output: &'a Path,
    width: u32,
    theme: &'static str,
}

impl Probe<'_> {
    fn capture(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.update_window(self.handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        ensure!(
            cx.read(|cx| cx.theme().name.as_ref() == self.theme),
            "Unexpected theme"
        );
        let frame = cx.capture_screenshot(self.handle.into())?;
        ensure!(
            frame.height() > 0 && frame.width() * 800 == frame.height() * self.width,
            "Unexpected window size"
        );
        let mut image = tempfile::NamedTempFile::new_in(self.output)?;
        frame.write_to(&mut image, image::ImageFormat::Png)?;
        image.persist(self.output.join(format!("{name}.png")))?;
        println!("Captured {name}");
        Ok(())
    }

    fn ready(&self, cx: &VisualTestAppContext) -> Result<Snapshot> {
        wait_for(cx, 15, "Java context", |cx| {
            testing::ready(self.workspace.read(cx), cx)
        })
    }

    fn change(&self, command: Drive, cx: &mut VisualTestAppContext) -> Result<Snapshot> {
        cx.update_window(self.handle.into(), |_, window, cx| {
            testing::drive(&self.workspace, command, window, cx)
        })??;
        self.ready(cx)
    }

    fn exercise(&self, root: &Path, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.dispatch_action(self.handle.into(), ShowJavaContext);
        let state = self.ready(cx)?;
        ensure!(
            state.compact == self.output.ends_with("compact"),
            "Unexpected layout"
        );
        let symbols = state.page.context("No Java symbols")?;
        ensure!(
            symbols.total == 13 && symbols.records.len() == 10 && symbols.next_cursor.is_some(),
            "Expected 13 JDT declarations, got {} with gaps {:?}",
            symbols.total,
            symbols.reasons
        );
        self.capture("01-symbols", cx)?;
        let more = self
            .change(Drive::Page(true), cx)?
            .page
            .context("Next page")?;
        ensure!(more.offset == 10 && more.records.len() == 3 && more.revision == symbols.revision);
        self.capture("02-page", cx)?;
        let back = self
            .change(Drive::Page(false), cx)?
            .page
            .context("Previous page")?;
        ensure!(back.offset == 0);
        let gap = self
            .change(Drive::Operation(Operation::MavenModel), cx)?
            .page
            .context("Maven gaps")?;
        ensure!(
            !gap.complete
                && gap.records.is_empty()
                && gap.reasons.contains("maven_model_unavailable")
        );
        self.capture("03-gaps", cx)?;
        let references = self
            .change(Drive::Operation(Operation::References), cx)?
            .page
            .context("References")?;
        ensure!(
            references.total == 12,
            "Expected only real call sites: {:?}",
            references.reasons
        );
        cx.simulate_keystrokes(self.handle.into(), "down space");
        let highlighted = self.ready(cx)?;
        ensure!(
            highlighted.selected == 1 && highlighted.details,
            "Keyboard selection did not move"
        );
        self.capture("04-reference", cx)?;
        let gap = self
            .change(Drive::Follow(Operation::BeanGraph), cx)?
            .page
            .context("Bean query")?;
        ensure!(
            gap.operation == Operation::BeanGraph && !gap.complete && gap.records.is_empty(),
            "A missing Spring index must not invent a bean"
        );
        self.capture("04a-framework-gap", cx)?;
        cx.simulate_keystrokes(self.handle.into(), "backspace");
        let restored = self.ready(cx)?;
        ensure!(
            restored.selected == 1
                && restored.details
                && restored
                    .page
                    .is_some_and(|page| page.revision == references.revision),
            "Lost the selected caller"
        );
        let location = references
            .records
            .get(1)
            .and_then(|record| record.site.range)
            .context("Reference range")?;
        self.change(Drive::Open, cx)?;
        wait_for(cx, 10, "Source selection", |cx| {
            Ok(selected(
                self.workspace.read(cx),
                &root.join(JAVA),
                location.start,
                "placeOrder",
                cx,
            ))
        })?;
        self.capture("05-source", cx)?;
        cx.dispatch_action(self.handle.into(), ShowJavaContext);
        self.ready(cx)?;
        cx.simulate_keystrokes(self.handle.into(), "backspace");
        wait_for(cx, 10, "original selected method", |cx| {
            Ok(selected(
                self.workspace.read(cx),
                &root.join(JAVA),
                DECLARATION,
                "placeOrder",
                cx,
            ))
        })?;
        self.capture("05a-original-selection", cx)?;
        cx.dispatch_action(self.handle.into(), ShowJavaContext);
        self.ready(cx)?;
        cx.simulate_keystrokes(self.handle.into(), "/");
        cx.simulate_input(self.handle.into(), "placeOrder");
        cx.simulate_keystrokes(self.handle.into(), "enter");
        let filtered = self.ready(cx)?.page.context("Filtered symbols")?;
        ensure!(
            filtered.total == 1
                && filtered
                    .records
                    .first()
                    .is_some_and(|record| record.name == "placeOrder")
        );
        self.change(Drive::Select(0), cx)?;
        let denied = self.change(Drive::Add, cx)?;
        ensure!(
            denied.error.is_some() && !denied.added,
            "Unexpected Agent startup"
        );
        self.capture("06-no-draft", cx)?;
        let panel = cx.update_window(self.handle.into(), |_, window, cx| {
            let panel = self.workspace.update(cx, |workspace, cx| {
                let panel = cx.new(|cx| AgentPanel::test_new(workspace, window, cx));
                workspace.add_panel(panel.clone(), window, cx);
                panel
            });
            panel.update(cx, |panel, cx| {
                panel.open_external_thread_with_server(
                    Rc::new(StubAgentServer::new(StubAgentConnection::new())),
                    window,
                    cx,
                );
            });
            panel
        })?;
        let thread = wait_for(cx, 10, "Stub draft", |cx| {
            Ok(panel.read(cx).active_thread_view(cx))
        })?;
        let draft = cx.read(|cx| thread.read(cx).message_editor.clone());
        cx.update_window(self.handle.into(), |_, window, cx| {
            draft.update(cx, |editor, cx| {
                editor.set_text("Review this method.", window, cx)
            });
        })?;
        let defaults = cx.update(|cx| {
            let defaults = AgentSettings::get_global(cx).clone();
            let mut denied = defaults.clone();
            denied.tool_permissions.default = ToolPermissionMode::Deny;
            denied.tool_permissions.tools.remove("java_context");
            AgentSettings::override_global(denied, cx);
            defaults
        });
        let denied = self.change(Drive::Add, cx)?;
        ensure!(
            !denied.added
                && denied.error == Some(ui::t("Tool permissions block adding Java context."))
                && cx.read(|cx| draft.read(cx).text(cx) == "Review this method."),
            "A denied tool changed the draft"
        );
        self.capture("06-policy", cx)?;
        cx.update(|cx| AgentSettings::override_global(defaults, cx));
        let result = self.change(Drive::Add, cx)?;
        ensure!(
            result.added && result.error.is_none(),
            "Agent draft unavailable: {:?}",
            result.error
        );
        cx.read(|cx| -> Result<()> {
            let view = thread.read(cx);
            ensure!(view.thread.read(cx).entries().is_empty() && !view.has_queued_messages());
            let text = draft.read(cx).text(cx);
            let payload: serde_json::Value =
                serde_json::from_str(text.lines().last().context("Draft JSON")?)?;
            ensure!(
                text.starts_with("Review this method.\n\n")
                    && payload["record"] == serde_json::json!(filtered.records.first())
                    && payload["revision"] == filtered.revision
                    && payload.get("next_cursor").is_none(),
                "Unexpected draft content"
            );
            Ok(())
        })?;
        self.capture("07-unsent", cx)?;
        cx.update_window(self.handle.into(), |_, window, cx| {
            self.workspace.update(cx, |workspace, cx| {
                workspace.close_panel::<AgentPanel>(window, cx)
            })
        })?;
        let path = cx
            .read(|cx| {
                self.workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .find_project_path(root.join(MAPPER), cx)
            })
            .context("Mapper file")?;
        let open = cx.update_window(self.handle.into(), |_, window, cx| {
            self.workspace.update(cx, |workspace, cx| {
                workspace.open_path(path, None, true, window, cx)
            })
        })?;
        cx.background_executor.allow_parking();
        let opened = cx.foreground_executor.block_test(open);
        cx.background_executor.forbid_parking();
        let editor = opened?.downcast::<Editor>().context("Mapper editor")?;
        cx.update_window(self.handle.into(), |_, window, cx| {
            editor.update(cx, |editor, cx| {
                editor.change_selections(
                    SelectionEffects::scroll(Autoscroll::center()),
                    window,
                    cx,
                    |selections| {
                        selections.select_ranges([
                            language::Point::new(1, 14)..language::Point::new(1, 24)
                        ]);
                    },
                );
            });
            editor.focus_handle(cx).focus(window, cx);
        })?;
        cx.dispatch_action(self.handle.into(), ShowJavaContext);
        let page = self.ready(cx)?.page.context("Mapper query")?;
        let table = page
            .records
            .iter()
            .position(|record| record.kind == "mapped_table" && record.name == "shop.orders")
            .with_context(|| format!("Missing static table, gaps {:?}", page.reasons))?;
        ensure!(
            !serde_json::to_string(page.as_ref())?.contains("SELECT id"),
            "SQL body escaped"
        );
        self.change(Drive::Select(table), cx)?;
        self.capture("07a-mapped-table", cx)?;
        Ok(())
    }
}
