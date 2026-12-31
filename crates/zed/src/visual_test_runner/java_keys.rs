use super::*;
use anyhow::ensure;
use editor::{Editor, java_refactoring};
use language::{FakeLspAdapter, Point};
use lsp::request;
use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
use serde::Deserialize;
use serde_json::{Value, json};
use theme::ActiveTheme as _;

pub(super) fn requested(output: &Path) -> bool {
    output.ends_with("java-keys-dark") || output.ends_with("java-keys-light")
}

// The completion exercise is separate from the captured, unmodified JDT document.
const RECEIPT: &str = concat!(
    "class Receipt {\n",
    "    int getCount() { return 2; }\n",
    "    String getTitle() { return \"Receipt\"; }\n",
    "    void getNone() {}\n\n",
    "    String title() {\n",
    "        return get;\n",
    "    }\n\n",
    "    void print() {\n",
    "        System.out.println(getTitle()\n",
    "    }\n",
    "}\n",
);

#[derive(Deserialize)]
struct Capture {
    source: String,
    params: lsp::CodeActionParams,
    full: Vec<Value>,
    generated: Generated,
}

#[derive(Deserialize)]
struct Generated {
    #[serde(rename = "generateToString")]
    to_string: Generation,
}

#[derive(Deserialize)]
struct Generation {
    status: Value,
    input: Value,
    edit: Value,
}

enum MemberStatus {}
impl request::Request for MemberStatus {
    type Params = lsp::CodeActionParams;
    type Result = Value;
    const METHOD: &'static str = "java/checkToStringStatus";
}

enum Generate {}
impl request::Request for Generate {
    type Params = Value;
    type Result = Value;
    const METHOD: &'static str = "java/generateToString";
}

fn adapter(root: &Path, capture: Arc<Capture>) -> Result<FakeLspAdapter> {
    let root_uri = lsp::Uri::from_file_path(root).ok().context("Fixture URI")?;
    let sources = root.join("src");
    let receipt = lsp::Uri::from_file_path(sources.join("Receipt.java"))
        .ok()
        .context("Receipt URI")?;
    let actions = serde_json::from_value::<Vec<lsp::CodeActionOrCommand>>(json!(capture.full))?;
    Ok(FakeLspAdapter {
        name: "jdtls",
        capabilities: lsp::ServerCapabilities {
            text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                lsp::TextDocumentSyncKind::INCREMENTAL,
            )),
            code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
            completion_provider: Some(lsp::CompletionOptions {
                resolve_provider: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        initializer: Some(Box::new(move |server| {
            let (uri, sources) = (root_uri.clone(), sources.clone());
            server.set_request_handler::<request::ExecuteCommand, _, _>(move |params, _| {
                let reply = match params.command.as_str() {
                    "java.project.getAll" => json!([uri.as_str()]),
                    "java.project.listSourcePaths" => json!({
                        "status":true,"data":[{"projectName":"workspace","path":sources}]
                    }),
                    "java.project.getSettings" => json!({
                        "org.eclipse.jdt.ls.core.natureIds":["org.eclipse.jdt.core.javanature"],
                        "org.eclipse.jdt.ls.core.classpathEntries":[{"kind":3,"path":sources}]
                    }),
                    _ => Value::Null,
                };
                async move { Ok(Some(reply)) }
            });
            let receipt = receipt.clone();
            server.set_request_handler::<request::Completion, _, _>(move |params, _| {
                let requested = params.text_document_position;
                let matches = requested.text_document.uri == receipt
                    && requested.position == lsp::Position::new(6, 18);
                async move {
                    ensure!(
                        matches,
                        "Completion requested at the wrong document or caret"
                    );
                    let items = [
                        ("getCount", "int"),
                        ("getTitle", "String"),
                        ("getNone", "void"),
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(index, (label, result))| lsp::CompletionItem {
                        label: label.to_owned(),
                        kind: Some(lsp::CompletionItemKind::METHOD),
                        detail: Some(format!("Receipt.{label}() : {result}")),
                        label_details: Some(lsp::CompletionItemLabelDetails {
                            detail: Some("()".to_owned()),
                            description: Some(result.to_owned()),
                        }),
                        sort_text: Some(index.to_string()),
                        preselect: Some(index == 0),
                        insert_text: Some(format!("{label}()")),
                        ..Default::default()
                    })
                    .collect();
                    Ok(Some(lsp::CompletionResponse::Array(items)))
                }
            });
            server.set_request_handler::<request::ResolveCompletionItem, _, _>(
                |item, _| async move { Ok(item) },
            );
            let expected = capture.params.clone();
            let actions = actions.clone();
            server.set_request_handler::<request::CodeActionRequest, _, _>(move |params, _| {
                // Ordinary editor lightbulb queries must not receive Generate's response.
                let reply = (params == expected).then(|| actions.clone());
                async move { Ok(reply) }
            });
            let status = capture.clone();
            server.set_request_handler::<MemberStatus, _, _>(move |params, _| {
                let status = status.clone();
                async move {
                    ensure!(params == status.params, "Changed JDT member query");
                    Ok(status.generated.to_string.status.clone())
                }
            });
            let capture = capture.clone();
            server.set_request_handler::<Generate, _, _>(move |params, _| {
                let capture = capture.clone();
                async move {
                    let recorded = &capture.generated.to_string;
                    ensure!(
                        params == recorded.input,
                        "Changed JDT context or member selection"
                    );
                    Ok(recorded.edit.clone())
                }
            });
        })),
        ..Default::default()
    })
}

#[derive(Clone, Copy, Debug)]
enum Surface<'a> {
    Editor,
    Completion(&'a [&'a str]),
    Generate,
    Members(&'a [usize]),
    Preview,
}

struct Replay {
    handle: WindowHandle<MultiWorkspace>,
    output: PathBuf,
}

impl Replay {
    fn settle(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.run_until_parked();
        cx.advance_clock(Duration::from_millis(350));
        for _ in 0..3 {
            self.handle.update(cx, |_, window, cx| {
                window.simulate_next_frame(cx);
                window.refresh();
            })?;
            cx.run_until_parked();
        }
        Ok(())
    }

    fn press(&self, keys: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        println!("Java keys {keys}");
        cx.simulate_keystrokes(self.handle.into(), keys);
        self.settle(cx)
    }

    fn open(&self, path: &Path, cx: &mut VisualTestAppContext) -> Result<Entity<Editor>> {
        let task = self.handle.update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                let source = workspace
                    .project()
                    .read(cx)
                    .find_project_path(path, cx)
                    .context("Missing Java key fixture")?;
                anyhow::Ok(workspace.open_path(source, None, true, window, cx))
            })
        })??;
        let editor = cx
            .foreground_executor
            .block_test(task)?
            .downcast::<Editor>()
            .context("Expected a Java editor")?;
        self.settle(cx)?;
        Ok(editor)
    }

    fn place(
        &self,
        editor: &Entity<Editor>,
        point: Point,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        self.handle.update(cx, |_, window, cx| {
            editor.update(cx, |editor, cx| {
                editor.go_to_singleton_buffer_point_silently(point, window, cx);
                editor.finalize_last_transaction(cx);
            });
        })?;
        self.settle(cx)
    }

    fn frame(
        &self,
        name: &str,
        editor: &Entity<Editor>,
        text: &str,
        caret: Point,
        surface: Surface<'_>,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        self.handle.update(cx, |multi, window, cx| -> Result<()> {
            ensure!(!window.is_window_active(), "{name} activated the window");
            let has_modal = multi
                .workspace()
                .update(cx, |workspace, cx| workspace.has_active_modal(window, cx));
            let workspace = multi.workspace().read(cx);
            ensure!(
                workspace.active_item_as::<Editor>(cx).as_ref() == Some(editor),
                "{name} changed editor"
            );
            let dialog = matches!(
                surface,
                Surface::Generate | Surface::Members(_) | Surface::Preview
            );
            let in_dialog = window
                .context_stack()
                .iter()
                .any(|context| context.contains("JavaRefactoring"));
            ensure!(
                has_modal == dialog
                    && window.focused(cx).is_some()
                    && in_dialog == dialog
                    && editor.focus_handle(cx).is_focused(window) != dialog,
                "Wrong focus at {name}"
            );
            if let Some(error) = java_refactoring::error(workspace, cx) {
                anyhow::bail!("Generate failed at {name}: {error}");
            }
            match surface {
                Surface::Generate => ensure!(
                    java_refactoring::menu_ready(workspace, cx),
                    "{name} missing Generate menu"
                ),
                Surface::Members(indices) => ensure!(
                    java_refactoring::selected_members(workspace, cx).as_deref() == Some(indices),
                    "{name} incorrect member selection"
                ),
                Surface::Preview => ensure!(
                    java_refactoring::preview_ready(workspace, cx),
                    "{name} missing review"
                ),
                Surface::Editor | Surface::Completion(_) => {}
            }
            editor.update(cx, |editor, cx| -> Result<()> {
                ensure!(editor.text(cx) == text, "Unexpected Java content at {name}");
                let selection = editor
                    .selections
                    .newest::<Point>(&editor.display_snapshot(cx));
                ensure!(
                    selection.start == caret && selection.end == caret,
                    "{name} unexpected selection {selection:?} vs {caret:?}"
                );
                ensure!(
                    editor.has_visible_completions_menu()
                        == matches!(surface, Surface::Completion(_)),
                    "{name} unexpected completion visibility"
                );
                if let Surface::Completion(expected) = surface {
                    let labels = editor.visible_completion_labels();
                    ensure!(
                        labels.len() == expected.len()
                            && expected
                                .iter()
                                .all(|item| labels.iter().any(|label| label.as_str() == *item)),
                        "{name} wrong candidates {labels:?}"
                    );
                }
                Ok(())
            })?;
            println!(
                "Frame {name} {surface:?} {:?} active=false caret={caret:?}",
                window.viewport_size()
            );
            Ok(())
        })??;
        let image = cx.capture_screenshot(self.handle.into())?;
        let mut file = tempfile::NamedTempFile::new_in(&self.output)?;
        image.write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(self.output.join(format!("{name}.png")))?;
        if matches!(surface, Surface::Preview) {
            self.check_notices(&image, cx)?;
        }
        Ok(())
    }

    fn check_notices(&self, image: &RgbaImage, cx: &mut VisualTestAppContext) -> Result<()> {
        self.handle.update(cx, |_, window, cx| {
            // Native windows don't expose TestWindow selectors. The diff and
            // both notices share a content edge, even when the tree is hidden.
            let quads = window.painted_quads();
            let colors = cx.theme().colors();
            let dialog = quads
                .iter()
                .find(|quad| {
                    quad.background == gpui::Background::from(colors.elevated_surface_background)
                        && quad.bounds.size.width.0 > image.width() as f32 * 0.8
                        && (0.60..0.82)
                            .contains(&(quad.bounds.size.height.0 / image.height() as f32))
                })
                .context("Missing painted Generate dialog")?
                .bounds;
            let diff = quads
                .iter()
                .find(|quad| {
                    quad.background == gpui::Background::from(colors.editor_background)
                        && quad.bounds.top() > dialog.top()
                        && quad.bounds.bottom() < dialog.bottom()
                        && quad.bounds.right() < dialog.right()
                        && quad.bounds.size.width.0 > dialog.size.width.0 * 0.5
                        && (0.2..0.7).contains(&(quad.bounds.size.height.0 / dialog.size.height.0))
                })
                .context("Missing painted Generate diff")?
                .bounds;
            let scale = window.scale_factor();
            // Exclude the leading icons and the row of action buttons. A
            // clipped glyph either hits the content edge or spills past it.
            let left = (dialog.left().0 + 38. * scale).ceil() as u32;
            let bottom = (dialog.bottom().0 - 32. * scale).floor() as u32;
            let notice = |label: &str, color: gpui::Hsla| -> Result<_> {
                let rgb = color.to_rgb();
                let ink = [rgb.r, rgb.g, rgb.b].map(|c| (c * 255.).round() as u8);
                let (mut first, mut last, mut right) = (bottom, 0, 0);
                for y in diff.bottom().0.ceil() as u32..bottom {
                    for x in left..dialog.right().0.floor() as u32 {
                        let pixel = image
                            .get_pixel_checked(x, y)
                            .context("Preview exceeds viewport")?;
                        if pixel
                            .0
                            .iter()
                            .zip(ink)
                            .all(|(actual, target)| actual.abs_diff(target) <= 18)
                        {
                            first = first.min(y);
                            last = last.max(y);
                            right = right.max(x);
                        }
                    }
                }
                ensure!(first < last, "No visible {label} notice");
                println!(
                    "Generate {label} ink y={first}..{last} right={right} edge={:?}",
                    diff.right()
                );
                Ok((first, last, right))
            };
            let (risk_top, risk_bottom, risk_right) = notice("risk", cx.theme().status().warning)?;
            let (save_top, save_bottom, save_right) = notice("save", colors.text_muted)?;
            ensure!(
                risk_bottom < save_top,
                "Preview notices overlap: {risk_top}..{risk_bottom}, {save_top}..{save_bottom}"
            );
            ensure!(
                risk_right.max(save_right) as f32 + scale < diff.right().0,
                "Generate notices clipped (risk {risk_right}, save {save_right}, edge {:?})",
                diff.right()
            );
            Ok(())
        })?
    }

    fn run(
        &self,
        root: &Path,
        source: &Path,
        capture: &Capture,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        use Surface::*;
        let receipt = self.open(&root.join("src/Receipt.java"), cx)?;
        let statement = Point::new(10, 37);
        self.place(&receipt, statement, cx)?;
        self.frame("01-statement", &receipt, RECEIPT, statement, Editor, cx)?;
        self.press("cmd-shift-enter", cx)?;
        self.frame(
            "02-finished",
            &receipt,
            &RECEIPT.replace("println(getTitle()", "println(getTitle());"),
            Point::new(10, 39),
            Editor,
            cx,
        )?;
        self.press("cmd-z", cx)?;
        self.frame(
            "03-statement-undo",
            &receipt,
            RECEIPT,
            statement,
            Editor,
            cx,
        )?;
        let expression = Point::new(6, 18);
        self.place(&receipt, expression, cx)?;
        let regular = Completion(&["getCount", "getTitle", "getNone"]);
        let smart = Completion(&["getTitle"]);
        self.press("ctrl-space", cx)?;
        self.frame("04-completions", &receipt, RECEIPT, expression, regular, cx)?;
        self.press("ctrl-shift-space", cx)?;
        self.frame("05-smart", &receipt, RECEIPT, expression, smart, cx)?;
        self.press("ctrl-space", cx)?;
        self.frame("06-all", &receipt, RECEIPT, expression, regular, cx)?;
        self.press("ctrl-shift-space", cx)?;
        self.press("enter", cx)?;
        self.frame(
            "07-accepted",
            &receipt,
            &RECEIPT.replace("return get;", "return getTitle();"),
            Point::new(6, 25),
            Editor,
            cx,
        )?;
        self.press("cmd-z", cx)?;
        self.frame(
            "08-completion-undo",
            &receipt,
            RECEIPT,
            expression,
            Editor,
            cx,
        )?;

        let document = self.open(source, cx)?;
        let position = capture.params.range.start;
        let caret = cx
            .read(|cx| {
                let buffer = document.read(cx).active_buffer(cx)?;
                Some(
                    buffer
                        .read(cx)
                        .point_utf16_to_point(language::point_from_lsp(position).0),
                )
            })
            .context("Missing JDT document")?;
        self.place(&document, caret, cx)?;
        let count = capture.generated.to_string.status["fields"]
            .as_array()
            .context("Missing JDT members")?
            .len();
        let all = (0..count).collect::<Vec<_>>();
        let frame = |name, surface, cx: &mut VisualTestAppContext| {
            self.frame(name, &document, &capture.source, caret, surface, cx)
        };
        frame("09-source", Editor, cx)?;
        self.press("cmd-n", cx)?;
        frame("10-generate", Surface::Generate, cx)?;
        let index = capture
            .full
            .iter()
            .position(|action| action["kind"] == "source.generate.toString")
            .context("Missing toString candidate")?;
        for _ in 0..index {
            self.press("down", cx)?;
        }
        self.press("enter", cx)?;
        frame("11-fields", Members(&[0]), cx)?;
        self.press("down space", cx)?;
        frame("12-multiple", Members(&[0, 1]), cx)?;
        self.press("cmd-a", cx)?;
        frame("13-all", Members(&all), cx)?;
        self.press("cmd-a", cx)?;
        frame("14-cleared", Members(&[]), cx)?;
        self.press("home space", cx)?;
        frame("15-selected", Members(&[0]), cx)?;
        self.press("enter", cx)?;
        frame("16-preview", Preview, cx)?;
        self.press("escape", cx)?;
        frame("17-cancelled", Editor, cx)
    }
}

pub(super) fn preview(
    output: &Path,
    app: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    ensure!(
        app.fs.is_fake() && requested(output),
        "Expected the isolated Java keyboard preview"
    );
    let locale = if ui::is_chinese() { "zh-CN" } else { "en" };
    ensure!(
        output.parent().is_some_and(|path| path.ends_with(locale)),
        "Unexpected Java preview locale"
    );
    let theme = if output.ends_with("java-keys-dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let settings = json!({
        "theme":theme, "ui_language":locale, "autosave":"off","load_direnv":"disabled",
        "soft_wrap":"editor_width","code_quality":{"automatic":false},
        "git":{"auto_fetch":{"enabled":false}},"title_bar":{"show_sign_in":false}
    });
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    cx.update(|cx| -> Result<()> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        app.languages.set_theme(cx.theme().clone());
        trusted_worktrees::init(Default::default(), cx);
        cx.clear_key_bindings();
        for path in [
            settings::DEFAULT_KEYMAP_PATH,
            settings::SPECIFIC_OVERRIDES_KEYMAP_PATH,
        ] {
            let mut bindings = settings::KeymapFile::load_asset_allow_partial_failure(path, cx)?;
            for binding in &mut bindings {
                binding.set_meta(settings::KeybindSource::Default.meta());
            }
            cx.bind_keys(bindings);
        }
        Ok(())
    })?;
    let file = PathBuf::from(
        std::env::var_os("LUMA_JAVA_KEYS_CAPTURE").context("Missing JDT Generate capture")?,
    );
    ensure!(
        file.is_absolute() && file.extension().is_some_and(|ext| ext == "json"),
        "Expected an absolute JDT JSON fixture"
    );
    let capture = Arc::new(serde_json::from_slice::<Capture>(&std::fs::read(file)?)?);
    let source = capture
        .params
        .text_document
        .uri
        .to_file_path()
        .ok()
        .context("JDT document path")?;
    let directory = source.parent().context("JDT package folder")?;
    let root = directory
        .ancestors()
        .find(|path| path.ends_with("src"))
        .and_then(Path::parent)
        .context("JDT source root")?;
    ensure!(root.starts_with("/fixture") && capture.params.range.start == capture.params.range.end);
    let receipt = root.join("src/Receipt.java");
    let fs = app.fs.as_fake();
    cx.foreground_executor
        .block_test(app.fs.create_dir(directory))?;
    cx.foreground_executor
        .block_test(fs.insert_file(&source, capture.source.as_bytes().to_vec()));
    cx.foreground_executor
        .block_test(fs.insert_file(&receipt, RECEIPT.as_bytes().to_vec()));
    let paths = [source.as_path(), receipt.as_path()];
    let writes = paths.map(|path| fs.write_count_for_path(path));
    app.languages.add(completion::java()?);
    let mut servers = app
        .languages
        .register_fake_lsp("Java", adapter(root, capture.clone())?);
    for (view, width, height) in [("wide", 1120., 770.), ("narrow", 510., 660.)] {
        let project = cx.update(|cx| {
            Project::local(
                app.client.clone(),
                app.managed_resources.clone(),
                app.user_store.clone(),
                app.languages.clone(),
                app.fs.clone(),
                Some(Default::default()),
                project::LocalProjectFlags {
                    init_worktree_trust: true,
                    watch_global_configs: false,
                },
                cx,
            )
        });
        let project = add_visual_worktree(project, root, cx)?;
        cx.update(|cx| -> Result<()> {
            let owner = project.read(cx);
            let path = owner
                .find_project_path(&source, cx)
                .context("JDT source path")?;
            ensure!(owner.fs().is_fake() && owner.visible_worktrees(cx).count() == 1);
            let store = owner.worktree_store();
            TrustedWorktrees::try_get_global(cx)
                .context("Test trust store")?
                .update(cx, |trust, cx| {
                    trust.trust(
                        &store,
                        [PathTrust::Worktree(path.worktree_id)]
                            .into_iter()
                            .collect(),
                        cx,
                    );
                });
            Ok(())
        })?;
        let store = cx.read(|cx| project.read(cx).lsp_store());
        let directory = output.join(view);
        std::fs::create_dir_all(&directory)?;
        let handle = open_visual_window(
            cx,
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.), px(0.)),
                    size: size(px(width), px(height)),
                })),
                focus: false,
                show: false,
                ..Default::default()
            },
            {
                let app = app.clone();
                move |window, cx| {
                    let workspace = cx.new(|cx| Workspace::new(None, project, app, window, cx));
                    cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
                }
            },
        )?;
        let replay = Replay {
            handle,
            output: directory,
        };
        let result = replay.run(root, &source, &capture, cx);
        let server = servers.try_recv().context("Missing in-memory JDT server")?;
        let mut shutdown =
            server.set_request_handler::<request::Shutdown, _, _>(|_, _| async { Ok(()) });
        let endpoint = Arc::downgrade(&server.server);
        let mut exits = server.handle_notification::<lsp::notification::Exit, _>(move |_, _| {
            if let Some(endpoint) = endpoint.upgrade() {
                drop(endpoint.shutdown());
            }
        });
        let stop = store.update(cx, |store, cx| store.shutdown_all_language_servers(cx));
        cx.foreground_executor.block_test(stop);
        cx.run_until_parked();
        handle.update(cx, |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        result.with_context(|| format!("Java keys {locale}/{theme}/{view}"))?;
        shutdown.try_recv().context("Missing JDT shutdown")?;
        exits.try_recv().context("Missing JDT exit")?;
        ensure!(
            paths.map(|path| fs.write_count_for_path(path)) == writes,
            "A keyboard preview wrote a Java file"
        );
        ensure!(cx.foreground_executor.block_test(app.fs.load(&source))? == capture.source);
        ensure!(cx.foreground_executor.block_test(app.fs.load(&receipt))? == RECEIPT);
        println!(
            "Verified Java keys {locale}/{theme}/{view} cancelled without writes and closed JDT"
        );
    }
    Ok(())
}
