use super::*;
use anyhow::ensure;
use editor::Editor;
use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use project::{
    java_project::JavaSemanticState,
    trusted_worktrees::{self, PathTrust, TrustedWorktrees},
};
use serde_json::json;
use theme::ActiveTheme as _;

const SEED: &str = "/commerce/orders/src/Seed.java";
const ORDERS: &str = "/commerce/orders/src/DispatchOrder.java";
const SERVICE: &str = "/commerce/orders/src/Service.api";
const REPORTS: &str = "/commerce/reports/src/Reports.java";

pub(super) fn requested(output: &Path) -> bool {
    output.ends_with("scope-dark") || output.ends_with("scope-light")
}

fn register_java(
    languages: &language::LanguageRegistry,
) -> futures::channel::mpsc::UnboundedReceiver<lsp::FakeLanguageServer> {
    languages.add(Arc::new(Language::new(
        LanguageConfig {
            name: "Java".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["java".into()],
                ..Default::default()
            }),
            ..Default::default()
        },
        None,
    )));
    languages.register_fake_lsp("Java", FakeLspAdapter {
        name: "jdtls",
        capabilities: lsp::ServerCapabilities {
            text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(lsp::TextDocumentSyncKind::INCREMENTAL)),
            workspace_symbol_provider: Some(lsp::OneOf::Left(true)),
            ..Default::default()
        },
        initializer: Some(Box::new(|server| {
            server.set_request_handler::<lsp::request::ExecuteCommand, _, _>(|request, _| async move {
                let modules = ["file:///commerce/orders", "file:///commerce/reports"];
                Ok(Some(match request.command.as_str() {
                    "java.project.getAll" => json!(modules),
                    "java.project.listSourcePaths" => json!({"status":true,"data":[
                        {"projectName":"core","path":"/commerce/orders/src"},
                        {"projectName":"core","path":"/commerce/reports/src"}
                    ]}),
                    "java.project.getSettings" => {
                        let directory = request.arguments.first().and_then(|argument| argument.as_str())
                            .and_then(|uri| uri.strip_prefix("file://")).context("Missing module URI")?;
                        json!({
                            "org.eclipse.jdt.ls.core.natureIds": ["org.eclipse.jdt.core.javanature"],
                            "org.eclipse.jdt.ls.core.classpathEntries": [
                                {"kind":3, "path":format!("{directory}/src")},
                                {"kind":3, "path":"/commerce/common"},
                                {"kind":3, "path":format!("{directory}/generated"), "attributes":{"m2e-apt":"true"}}
                            ]
                        })
                    }
                    command => anyhow::bail!("Unexpected import request {command}"),
                }))
            });
            server.set_request_handler::<lsp::WorkspaceSymbolRequest, _, _>(|request, _| async move {
                if request.query != "ServerLedger" {
                    return Ok(None);
                }
                let symbol = |path: &str, row: u32| -> Result<_> {
                    #[allow(deprecated)]
                    Ok(lsp::SymbolInformation {
                        name: "ServerLedger".into(),
                        kind: lsp::SymbolKind::CLASS,
                        tags: None,
                        deprecated: None,
                        container_name: None,
                        location: lsp::Location {
                            uri: lsp::Uri::from_file_path(path).ok().context("Fixture URI")?,
                            range: lsp::Range::new(lsp::Position::new(row, 6), lsp::Position::new(row, 18)),
                        },
                    })
                };
                let mut items = (0..340).map(|row| symbol(REPORTS, row)).collect::<Result<Vec<_>>>()?;
                // A server-only file outside the built-in Java suffix matcher
                // makes a fallback to the local index observable.
                items.push(symbol(SERVICE, 0)?);
                Ok(Some(lsp::WorkspaceSymbolResponse::Flat(items)))
            });
        })),
        ..Default::default()
    })
}

struct Preview<'a> {
    handle: WindowHandle<MultiWorkspace>,
    output: &'a Path,
    width: f32,
}

impl<'a> Preview<'a> {
    fn new(
        output: &'a Path,
        width: f32,
        project: Entity<Project>,
        app_state: Arc<AppState>,
        cx: &mut VisualTestAppContext,
    ) -> Result<Self> {
        let handle = open_visual_window(
            cx,
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.), px(0.)),
                    size: size(px(width), px(if width < 700. { 510. } else { 660. })),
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
        handle.update(cx, |multi, window, cx| {
            window.focus(&multi.workspace().focus_handle(cx), cx)
        })?;
        Ok(Self {
            handle,
            output,
            width,
        })
    }

    fn settle(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.run_until_parked();
        cx.advance_clock(Duration::from_millis(450));
        for _ in 0..3 {
            self.handle.update(cx, |_, window, cx| {
                window.simulate_next_frame(cx);
                window.refresh();
            })?;
            cx.run_until_parked();
        }
        Ok(())
    }

    fn capture(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        self.settle(cx)?;
        ensure!(
            self.handle
                .update(cx, |_, window, _| !window.is_window_active())?
        );
        let mut file = tempfile::NamedTempFile::new_in(self.output)?;
        cx.capture_screenshot(self.handle.into())?
            .write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(self.output.join(format!("{name}.png")))?;
        println!("Captured {name} width={} active=false", self.width);
        Ok(())
    }

    fn search(&self, query: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.dispatch_action(self.handle.into(), zed_actions::search::FindClass);
        self.settle(cx)?;
        cx.simulate_input(self.handle.into(), query);
        self.settle(cx)
    }

    fn choose(&self, keys: &str, frame: Option<&str>, cx: &mut VisualTestAppContext) -> Result<()> {
        let trigger = if self.width < 700. {
            point(px(48.), px(127.))
        } else {
            point(px(self.width / 2. + 318.), px(98.))
        };
        cx.simulate_click(self.handle.into(), trigger, Modifiers::none());
        self.settle(cx)?;
        cx.simulate_keystrokes(self.handle.into(), keys);
        if let Some(frame) = frame {
            self.capture(frame, cx)?;
        }
        cx.simulate_keystrokes(self.handle.into(), "enter");
        self.settle(cx)?;
        ensure!(
            self.handle.update(cx, |multi, window, cx| {
                multi
                    .workspace()
                    .update(cx, |workspace, cx| workspace.has_active_modal(window, cx))
            })?,
            "Scope selection dismissed the search"
        );
        Ok(())
    }

    fn jump(&self, path: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.simulate_keystrokes(self.handle.into(), "enter");
        self.settle(cx)?;
        self.handle.update(cx, |multi, window, cx| {
            let workspace = multi.workspace().read(cx);
            let target = workspace
                .active_project_path(cx)
                .context("No selected file")?;
            ensure!(
                workspace
                    .project()
                    .read(cx)
                    .absolute_path(&target, cx)
                    .as_deref()
                    == Some(Path::new(path)),
                "Unexpected target {target:?}"
            );
            let editor = workspace
                .active_item_as::<Editor>(cx)
                .context("Missing destination editor")?;
            ensure!(editor.focus_handle(cx).contains_focused(window, cx));
            println!("Opened {target:?}");
            anyhow::Ok(())
        })?
    }
}

pub(super) fn preview(
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    std::fs::create_dir_all(output)?;
    let theme = if output.ends_with("scope-dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let settings = json!({"theme":theme, "ui_language":"zh-CN", "load_direnv":"disabled",
        "code_quality":{"automatic":false}, "title_bar":{"show_sign_in":false}});
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    let fs = app_state.fs.as_fake();
    let reports = (0..340)
        .map(|number| format!("class Dispatch{number} {{}}\n"))
        .collect::<String>();
    cx.foreground_executor.block_test(fs.insert_tree("/commerce", json!({
        "orders":{"src":{"Seed.java":"class Seed {}","DispatchOrder.java":"class DispatchOrder {}","Service.api":"class ServerLedger {}"},
            "generated":{"Generated.java":"class Dispatch {}"}},
        "reports":{"src":{"Reports.java":reports}},
        "common":{"Ambiguous.java":"class Dispatch {}"}
    })));
    cx.foreground_executor
        .block_test(fs.insert_tree("/audit", json!({"lib.rs":"pub struct DispatchAudit;"})));
    app_state.languages.add(language::rust_lang());
    let mut peers = register_java(&app_state.languages);
    let project = cx.update(|cx| -> Result<_> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        app_state.languages.set_theme(cx.theme().clone());
        trusted_worktrees::init(Default::default(), cx);
        file_finder::init_search_everywhere(cx, command_palette::searchable_command_name);
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            "keymaps/default-macos.json",
            cx,
        )?;
        cx.bind_keys(bindings);
        Ok(Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            Some(Default::default()),
            project::LocalProjectFlags {
                init_worktree_trust: true,
                watch_global_configs: false,
            },
            cx,
        ))
    })?;
    let project = add_visual_worktree(project, Path::new("/commerce"), cx)?;
    let project = add_visual_worktree(project, Path::new("/audit"), cx)?;
    let (seed, audit) = cx.update(|cx| -> Result<_> {
        let project = project.read(cx);
        let seed = project
            .find_project_path(SEED, cx)
            .context("Missing Java seed")?;
        let audit = project
            .find_project_path("/audit/lib.rs", cx)
            .context("Missing second root")?;
        let store = project.worktree_store();
        ensure!(project.fs().is_fake() && project.visible_worktrees(cx).count() == 2);
        TrustedWorktrees::try_get_global(cx)
            .context("Missing test trust")?
            .update(cx, |trust, cx| {
                trust.trust(
                    &store,
                    [seed.worktree_id, audit.worktree_id]
                        .map(PathTrust::Worktree)
                        .into_iter()
                        .collect(),
                    cx,
                );
            });
        Ok((seed, audit))
    })?;
    let wide = Preview::new(output, 1090., project.clone(), app_state.clone(), cx)?;
    let tree = seed.worktree_id;
    let open = wide.handle.update(cx, |multi, window, cx| {
        multi.workspace().update(cx, |workspace, cx| {
            workspace.open_path(seed, None, true, window, cx)
        })
    })?;
    cx.foreground_executor.block_test(open)?;
    spring::wait_for(cx, 12, "mock Java import", |cx| {
        Ok(matches!(
            project.read(cx).java_semantic_state(tree, None),
            JavaSemanticState::Ready(_)
        )
        .then_some(()))
    })?;
    let _peer = peers.try_recv().context("Expected simulated JDT")?;
    cx.read(|cx| -> Result<()> {
        let model = project
            .read(cx)
            .java_project(tree)
            .and_then(|state| state.snapshot())
            .context("Model")?;
        ensure!(
            model
                .modules()
                .filter(|module| module.name.as_deref() == Some("core"))
                .count()
                == 2
        );
        ensure!(
            model
                .source_ownership(Path::new("/commerce/common/Ambiguous.java"))
                .is_none()
        );
        ensure!(
            model
                .source_ownership(Path::new("/commerce/orders/generated/Generated.java"))
                .is_some_and(|(_, source)| source.is_some_and(|source| source.generated.is_some()))
        );
        Ok(())
    })?;
    wide.search("Dispatch", cx)?;
    wide.capture("01-project", cx)?;
    let orders = "home down down down down";
    wide.choose(orders, Some("02-modules"), cx)?;
    wide.capture("03-orders", cx)?;
    wide.jump(ORDERS, cx)?;
    wide.capture("04-jump", cx)?;
    wide.search("ServerLedger", cx)?;
    wide.choose(orders, None, cx)?;
    cx.dispatch_action(wide.handle.into(), picker::TogglePreview);
    wide.settle(cx)?;
    ensure!(
        cx.read(|cx| {
            let project = project.read(cx);
            project
                .find_project_path(SERVICE, cx)
                .is_some_and(|path| project.get_open_buffer(&path, cx).is_some())
        }),
        "Missing server-only preview"
    );
    wide.capture("05-server", cx)?;
    wide.jump(SERVICE, cx)?;
    wide.capture("06-server-jump", cx)?;
    wide.search("Dispatch", cx)?;
    wide.choose(orders, None, cx)?;
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_local_settings(
            tree,
            settings::LocalSettingsPath::InWorktree(util::rel_path::rel_path("orders").into()),
            settings::LocalSettingsKind::Settings,
            Some(r#"{"private_files":["**/orders"]}"#),
            cx,
        )
    })
    .map_err(|error| anyhow::anyhow!("Fixture settings: {error:?}"))?;
    wide.capture("06a-redacted", cx)?;
    cx.simulate_keystrokes(wide.handle.into(), "enter");
    wide.settle(cx)?;
    ensure!(
        wide.handle.update(cx, |multi, window, cx| {
            multi
                .workspace()
                .update(cx, |workspace, cx| workspace.has_active_modal(window, cx))
        })?,
        "A restricted module permitted a jump"
    );
    wide.choose("home", Some("06b-reopened"), cx)?;
    cx.simulate_keystrokes(wide.handle.into(), "escape");
    let narrow = Preview::new(output, 470., project.clone(), app_state, cx)?;
    narrow.search("Dispatch", cx)?;
    narrow.choose("home down down down", Some("07-narrow-menu"), cx)?;
    narrow.capture("08-audit", cx)?;
    project.update(cx, |project, cx| {
        project.remove_worktree(audit.worktree_id, cx)
    });
    narrow.capture("09-expired", cx)?;
    cx.simulate_keystrokes(narrow.handle.into(), "enter");
    narrow.settle(cx)?;
    ensure!(
        narrow.handle.update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                workspace.has_active_modal(window, cx)
                    && workspace.active_project_path(cx).is_none()
            })
        })?,
        "Removed root fell back to another scope"
    );
    for handle in [narrow.handle, wide.handle] {
        handle.update(cx, |_, window, _| window.remove_window())?;
    }
    cx.run_until_parked();
    Ok(())
}
