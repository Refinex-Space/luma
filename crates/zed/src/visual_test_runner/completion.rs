use super::*;
use anyhow::ensure;
use editor::{Editor, SelectionEffects, scroll::Autoscroll};
use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher, Point};
use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
use serde::Deserialize;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use theme::ActiveTheme as _;

const ROOT: &str = "/fixture";
const SOURCE: &str = "/fixture/workspace/src/shop/Order.java";
const SELECT: &str = "java.completion.onDidSelect";

pub(super) fn requested(output: &Path) -> bool {
    output.ends_with("completion-dark") || output.ends_with("completion-light")
}

#[derive(Deserialize)]
struct Reply<T> {
    params: lsp::TextDocumentPositionParams,
    result: T,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Example {
    name: String,
    initial: String,
    expected: String,
    identifier_end: usize,
    target: String,
    response: lsp::CompletionResponse,
    resolved: Vec<lsp::CompletionItem>,
    signature: Option<Reply<lsp::SignatureHelp>>,
    hover: Reply<lsp::Hover>,
    recovered: Option<lsp::Hover>,
}

fn position(prefix: &str) -> Result<lsp::Position> {
    let line = prefix.matches('\n').count().try_into()?;
    let last = prefix.rsplit('\n').next().context("Missing line")?;
    Ok(lsp::Position::new(
        line,
        last.encode_utf16().count().try_into()?,
    ))
}

pub(super) fn java() -> Result<Arc<Language>> {
    let path =
        PathBuf::from(std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").context("Java grammar path")?);
    let grammar_name = path
        .file_stem()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("tree-sitter-"))
        .context("Java grammar name")?;
    let bytes = std::fs::read(path.as_path())?;
    let grammar = language::with_parser(|parser| -> Result<_> {
        let mut store = parser.take_wasm_store().context("Missing parser store")?;
        let result = store.load_language(grammar_name, &bytes);
        parser.set_wasm_store(store)?;
        Ok(result?)
    })?;
    Ok(Arc::new(Language::new(
        LanguageConfig {
            name: "Java".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["java".into()],
                ..Default::default()
            }),
            ..Default::default()
        },
        Some(grammar),
    )))
}

#[derive(Clone, Copy, Debug)]
enum Surface<'a> {
    Editor,
    Menu,
    Signatures,
    Documentation(&'a str),
}

struct Preview<'a> {
    handle: WindowHandle<MultiWorkspace>,
    editor: Entity<Editor>,
    output: &'a Path,
}

impl<'a> Preview<'a> {
    fn new(
        output: &'a Path,
        narrow: bool,
        project: Entity<Project>,
        app_state: Arc<AppState>,
        cx: &mut VisualTestAppContext,
    ) -> Result<Self> {
        let (width, height) = if narrow { (520., 660.) } else { (1160., 810.) };
        let source = cx
            .read(|cx| project.read(cx).find_project_path(SOURCE, cx))
            .context("Java document")?;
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
            move |window, cx| {
                let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
                cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
            },
        )?;
        let open = handle.update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                workspace.open_path(source, None, true, window, cx)
            })
        })?;
        let editor = cx
            .foreground_executor
            .block_test(open)?
            .downcast::<Editor>()
            .context("Java editor")?;
        let this = Self {
            handle,
            editor,
            output,
        };
        this.settle(cx)?;
        Ok(this)
    }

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
        println!("Keys {keys}");
        cx.simulate_keystrokes(self.handle.into(), keys);
        self.settle(cx)
    }

    fn prepare(
        &self,
        text: &str,
        cursor: lsp::Position,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        self.handle.update(cx, |_, window, cx| {
            self.editor.update(cx, |editor, cx| -> Result<()> {
                if editor.text(cx) != text {
                    editor.set_text(text, window, cx);
                }
                let buffer = editor.active_buffer(cx).context("Java buffer")?;
                let caret = buffer
                    .read(cx)
                    .point_utf16_to_point(language::point_from_lsp(cursor).0);
                editor.change_selections(
                    SelectionEffects::scroll(Autoscroll::center()).nav_history(false),
                    window,
                    cx,
                    |selections| selections.select_ranges([caret..caret]),
                );
                editor
                    .buffer()
                    .update(cx, |buffer, cx| buffer.finalize_last_transaction(cx));
                Ok(())
            })
        })??;
        self.settle(cx)
    }

    fn frame(
        &self,
        name: &str,
        text: &str,
        cursor: lsp::Position,
        surface: Surface<'_>,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        self.settle(cx)?;
        let mut file = tempfile::NamedTempFile::new_in(self.output)?;
        cx.capture_screenshot(self.handle.into())?
            .write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(self.output.join(format!("{name}.png")))?;
        self.handle.update(cx, |multi, window, cx| -> Result<()> {
            ensure!(!window.is_window_active(), "{name} took foreground focus");
            ensure!(
                multi
                    .workspace()
                    .read(cx)
                    .active_item_as::<Editor>(cx)
                    .as_ref()
                    == Some(&self.editor)
            );
            ensure!(
                self.editor.focus_handle(cx).is_focused(window),
                "Editor lost keyboard focus at {name}"
            );
            self.editor.update(cx, |editor, cx| -> Result<()> {
                let context = editor.key_context(window, cx);
                ensure!(
                    context.contains("showing_completions") == matches!(surface, Surface::Menu),
                    "Unexpected completion menu at {name}"
                );
                ensure!(
                    context.contains("showing_signature_help")
                        == matches!(surface, Surface::Signatures),
                    "Unexpected signature controls at {name}"
                );
                ensure!(
                    editor.hover_state.visible() == matches!(surface, Surface::Documentation(_)),
                    "Unexpected hover at {name}"
                );
                if let Surface::Documentation(declaration) = surface {
                    let info = editor
                        .hover_state
                        .info_popovers
                        .first()
                        .context("No documentation")?;
                    let markdown = info
                        .parsed_content
                        .as_ref()
                        .context("Missing parsed documentation")?;
                    ensure!(
                        markdown.read(cx).source().contains(declaration),
                        "Wrong declaration at {name}"
                    );
                    let bounds = info.last_bounds.get().context("Unpainted documentation")?;
                    ensure!(
                        bounds.left() >= px(0.)
                            && bounds.top() >= px(0.)
                            && bounds.right() <= window.viewport_size().width
                            && bounds.bottom() <= window.viewport_size().height,
                        "Clipped hover {bounds:?} at {name}"
                    );
                    println!("Document {name} {bounds:?}");
                }
                ensure!(editor.text(cx) == text, "Unexpected text at {name}");
                let buffer = editor.active_buffer(cx).context("Active buffer")?;
                let caret = buffer
                    .read(cx)
                    .point_utf16_to_point(language::point_from_lsp(cursor).0);
                let snapshot = editor.display_snapshot(cx);
                let selection = editor.selections.newest::<Point>(&snapshot);
                ensure!(
                    selection.start == caret && selection.end == caret,
                    "Unexpected selection {selection:?} at {name}, expected {caret:?}"
                );
                Ok(())
            })?;
            println!(
                "Capture {name} {:?} active=false focus=editor cursor={cursor:?}",
                window.viewport_size()
            );
            Ok(())
        })??;
        Ok(())
    }

    fn complete(
        &self,
        example: &Example,
        server: &lsp::FakeLanguageServer,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        let (prefix, suffix) = example.initial.split_once('ˇ').context("Missing caret")?;
        let cursor = position(prefix)?;
        let text = format!("{prefix}{suffix}");
        if example.name == "qualified-alternative" {
            ensure!(text.lines().any(|line| line == "import java.sql.Date;"));
            let before = prefix.strip_suffix("Dat").context("Date prefix")?;
            ensure!(example.expected == format!("{before}java.util.Date{suffix}"));
        }
        self.prepare(&text, cursor, cx)?;
        let response = example.response.clone();
        server.set_request_handler::<lsp::request::Completion, _, _>(move |request, _| {
            let response = response.clone();
            async move {
                ensure!(request.text_document_position.position == cursor);
                Ok(Some(response))
            }
        });
        let resolved = example.resolved.clone();
        server.set_request_handler::<lsp::request::ResolveCompletionItem, _, _>(move |item, _| {
            let reply = resolved
                .iter()
                .find(|reply| reply.command == item.command)
                .cloned()
                .unwrap_or(item);
            async move { Ok(reply) }
        });
        // Overloads often produce the same edit. Check the candidate actually selected
        // by the keyboard against JDT's per-proposal command arguments.
        let lsp::CompletionResponse::List(list) = &example.response else {
            anyhow::bail!("Expected the original JDT completion list")
        };
        let item = list
            .items
            .iter()
            .find(|item| item.detail.as_ref() == Some(&example.target))
            .context("Missing JDT proposal")?;
        let data = item.data.as_ref().context("Missing JDT proposal data")?;
        let identifier = |key: &str| {
            data.get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|value| {
                    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
                })
                .context("Missing JDT proposal identifier")
        };
        let arguments = vec![json!(identifier("rid")?), json!(identifier("pid")?)];
        let command = item.command.as_ref().context("Missing target command")?;
        ensure!(command.command == SELECT && command.arguments.as_ref() == Some(&arguments));
        let resolved_command = example
            .resolved
            .iter()
            .find(|item| item.detail.as_ref() == Some(&example.target))
            .and_then(|item| item.command.as_ref())
            .context("Missing target command")?;
        ensure!(
            command == resolved_command,
            "Selection command changed on resolve"
        );
        let count = Arc::new(AtomicUsize::new(0));
        server.set_request_handler::<lsp::request::ExecuteCommand, _, _>({
            let count = count.clone();
            move |request, _| {
                let matches = request.command == SELECT && request.arguments == arguments;
                let count = count.clone();
                async move {
                    ensure!(matches, "Wrong JDT proposal");
                    println!("Verified {SELECT} {:?}", request.arguments);
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok(None)
                }
            }
        });
        let name = &example.name;
        self.press("ctrl-space", cx)?;
        self.frame(&format!("{name}-menu"), &text, cursor, Surface::Menu, cx)?;
        if name == "value-long" {
            self.press("down", cx)?;
            self.frame("value-long-other", &text, cursor, Surface::Menu, cx)?;
            self.press("up", cx)?;
        }
        self.press(
            if name == "imports" {
                "enter"
            } else {
                "shift-enter"
            },
            cx,
        )?;
        let inserted = position(
            example
                .expected
                .get(..example.identifier_end)
                .context("Insertion endpoint")?,
        )?;
        self.frame(
            &format!("{name}-insert"),
            &example.expected,
            inserted,
            Surface::Editor,
            cx,
        )?;
        ensure!(
            count.load(Ordering::SeqCst) == 1,
            "Expected one selection of {}",
            example.target
        );
        self.press("cmd-z", cx)?;
        self.frame(&format!("{name}-undo"), &text, cursor, Surface::Editor, cx)?;
        ensure!(
            count.load(Ordering::SeqCst) == 1,
            "Repeated selection of {name}"
        );
        println!("Restored {name} after selecting {}", example.target);
        Ok(())
    }

    fn signatures(
        &self,
        example: &Example,
        server: &lsp::FakeLanguageServer,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        let reply = example
            .signature
            .as_ref()
            .context("Missing signature request")?;
        let cursor = reply.params.position;
        let text = &example.expected;
        self.prepare(text, cursor, cx)?;
        let result = reply.result.clone();
        server.set_request_handler::<lsp::request::SignatureHelpRequest, _, _>(
            move |request, _| {
                let result = result.clone();
                async move {
                    ensure!(request.text_document_position_params.position == cursor);
                    Ok(Some(result))
                }
            },
        );
        self.press("cmd-i", cx)?;
        self.frame(
            &format!("{}-signature", example.name),
            text,
            cursor,
            Surface::Signatures,
            cx,
        )?;
        if example.name == "value-long" {
            self.press("down", cx)?;
            self.frame("value-long-next", text, cursor, Surface::Signatures, cx)?;
            self.press("up", cx)?;
            let next = self.handle.update(cx, |_, window, cx| {
                let surface =
                    gpui::Background::from(cx.theme().colors().elevated_surface_background);
                let scale = window.scale_factor();
                window
                    .painted_quads()
                    .into_iter()
                    .find_map(|quad| {
                        let bounds = quad.bounds.map(|value| px(value.0 / scale));
                        (quad.background == surface
                            && bounds.size.width > px(140.)
                            && (px(54.)..px(130.)).contains(&bounds.size.height))
                        .then(|| {
                            println!("Signature surface {bounds:?}");
                            point(bounds.left() + px(15.), bounds.bottom() - px(13.))
                        })
                    })
                    .context("Missing signature surface")
            })??;
            cx.simulate_mouse_move(self.handle.into(), next, None, Modifiers::none());
            cx.run_until_parked();
            cx.advance_clock(Duration::from_millis(900));
            self.frame("value-long-tooltip", text, cursor, Surface::Signatures, cx)?;
            cx.simulate_click(self.handle.into(), next, Modifiers::none());
            self.frame("value-long-click", text, cursor, Surface::Signatures, cx)?;
            cx.simulate_mouse_move(
                self.handle.into(),
                point(px(5.), px(5.)),
                None,
                Modifiers::none(),
            );
        }
        self.press("escape", cx)?;
        self.frame(
            &format!("{}-dismiss", example.name),
            text,
            cursor,
            Surface::Editor,
            cx,
        )
    }

    fn delayed(
        &self,
        example: &Example,
        server: &lsp::FakeLanguageServer,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        let reply = example.signature.as_ref().context("Delayed signature")?;
        let cursor = reply.params.position;
        let text = &example.expected;
        self.prepare(text, cursor, cx)?;
        let result = reply.result.clone();
        let (release, response) = futures::channel::oneshot::channel();
        let mut pending = Some(response);
        let calls = Arc::new(AtomicUsize::new(0));
        server.set_request_handler::<lsp::request::SignatureHelpRequest, _, _>({
            let calls = calls.clone();
            move |request, _| {
                let result = result.clone();
                let response = pending.take();
                let calls = calls.clone();
                async move {
                    let Some(response) = response else {
                        return Ok(None);
                    };
                    ensure!(request.text_document_position_params.position == cursor);
                    calls.fetch_add(1, Ordering::SeqCst);
                    response.await?;
                    Ok(Some(result))
                }
            }
        });
        self.press("cmd-i", cx)?;
        ensure!(
            calls.load(Ordering::SeqCst) == 1,
            "Delayed request not started"
        );
        self.press("cmd-right", cx)?;
        if release.send(()).is_err() {
            println!("Pending signature cancelled by the editor");
        } else {
            println!("Released signature after leaving the call");
        }
        let prefix = text.split_once("; }").context("End of method")?.0;
        self.frame(
            "signature-expired",
            text,
            position(&format!("{prefix}; }}"))?,
            Surface::Editor,
            cx,
        )
    }

    fn documentation(
        &self,
        example: &Example,
        recover: bool,
        server: &lsp::FakeLanguageServer,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        let cursor = example.hover.params.position;
        let text = &example.expected;
        self.prepare(text, cursor, cx)?;
        let first = example.hover.result.clone();
        let retry = example.recovered.clone();
        let count = Arc::new(AtomicUsize::new(0));
        server.set_request_handler::<lsp::request::HoverRequest, _, _>({
            let count = count.clone();
            move |request, _| {
                let attempt = count.fetch_add(1, Ordering::SeqCst);
                let result = if attempt == 0 || !recover {
                    first.clone()
                } else {
                    retry.clone().unwrap_or_else(|| first.clone())
                };
                async move {
                    ensure!(request.text_document_position_params.position == cursor);
                    Ok(Some(result))
                }
            }
        });
        let name = &example.name;
        self.press("cmd-k cmd-i", cx)?;
        ensure!(
            count.load(Ordering::SeqCst) == if example.recovered.is_some() { 2 } else { 1 },
            "Unexpected hover count for {name}"
        );
        if !recover {
            return self.frame("private-peer-stale", text, cursor, Surface::Editor, cx);
        }
        let shown = example.recovered.as_ref().unwrap_or(&example.hover.result);
        let lsp::HoverContents::Array(contents) = &shown.contents else {
            anyhow::bail!("Expected Java declaration")
        };
        let Some(lsp::MarkedString::LanguageString(header)) = contents.first() else {
            anyhow::bail!("Expected Java source")
        };
        self.frame(
            &format!("{name}-hover"),
            text,
            cursor,
            Surface::Documentation(&header.value),
            cx,
        )?;
        self.press("escape", cx)?;
        self.frame(&format!("{name}-hide"), text, cursor, Surface::Editor, cx)
    }

    fn close(self, cx: &mut VisualTestAppContext) -> Result<()> {
        self.handle
            .update(cx, |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        Ok(())
    }
}

pub(super) fn preview(
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    std::fs::create_dir_all(output)?;
    let captures = std::env::var_os("LUMA_JDT_COMPLETION_REPLAY").context("Missing JDT replay")?;
    let examples: Vec<Example> = serde_json::from_slice(&std::fs::read(captures)?)?;
    let example = |name: &str| {
        examples
            .iter()
            .find(|row| row.name == name)
            .with_context(|| format!("Missing {name}"))
    };
    let theme = if output.ends_with("completion-dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let settings = json!({
        "theme":theme,"ui_language":"zh-CN","load_direnv":"disabled","soft_wrap":"editor_width",
        "code_quality":{"automatic":false},"title_bar":{"show_sign_in":false},
        "git":{"auto_fetch":{"enabled":false}}
    });
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    let fs = app_state.fs.as_fake();
    cx.foreground_executor.block_test(fs.insert_tree(ROOT,json!({
        "workspace":{"src":{"shop":{"Order.java":example("value-long")?.initial.replace('ˇ',"")}}}
    })));
    let writes = fs.write_count_for_path(Path::new(SOURCE));
    app_state.languages.add(java()?);
    let mut servers = app_state.languages.register_fake_lsp(
        "Java",
        FakeLspAdapter {
            name: "jdtls",
            capabilities: lsp::ServerCapabilities {
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                    lsp::TextDocumentSyncKind::INCREMENTAL,
                )),
                completion_provider: Some(lsp::CompletionOptions {
                    resolve_provider: Some(true),
                    ..Default::default()
                }),
                execute_command_provider: Some(lsp::ExecuteCommandOptions {
                    commands: vec![SELECT.to_owned()],
                    ..Default::default()
                }),
                signature_help_provider: Some(lsp::SignatureHelpOptions::default()),
                hover_provider: Some(lsp::HoverProviderCapability::Simple(true)),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let project = cx.update(|cx| -> Result<_> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        app_state.languages.set_theme(cx.theme().clone());
        trusted_worktrees::init(Default::default(), cx);
        for path in [
            "keymaps/default-macos.json",
            "keymaps/specific-overrides-macos.json",
        ] {
            let mut bindings = settings::KeymapFile::load_asset_allow_partial_failure(path, cx)?;
            for binding in &mut bindings {
                binding.set_meta(settings::KeybindSource::Default.meta());
            }
            cx.bind_keys(bindings);
        }
        println!(
            "Signature controls {} / {}",
            ui::t("Previous Signature"),
            ui::t("Next Signature")
        );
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
    let project = add_visual_worktree(project, Path::new(ROOT), cx)?;
    cx.update(|cx| -> Result<()> {
        let project = project.read(cx);
        let source = project
            .find_project_path(SOURCE, cx)
            .context("Missing Java source")?;
        ensure!(project.fs().is_fake() && project.visible_worktrees(cx).count() == 1);
        let store = project.worktree_store();
        TrustedWorktrees::try_get_global(cx)
            .context("Missing test trust store")?
            .update(cx, |trust, cx| {
                trust.trust(
                    &store,
                    [PathTrust::Worktree(source.worktree_id)]
                        .into_iter()
                        .collect(),
                    cx,
                );
            });
        Ok(())
    })?;
    let wide = Preview::new(output, false, project.clone(), app_state.clone(), cx)?;
    let server = servers.try_recv().context("Missing Java service")?;
    let long = example("value-long")?;
    wide.complete(long, &server, cx)?;
    wide.complete(example("imports")?, &server, cx)?;
    wide.complete(example("qualified-alternative")?, &server, cx)?;
    wide.signatures(long, &server, cx)?;
    wide.delayed(long, &server, cx)?;
    wide.documentation(long, true, &server, cx)?;
    wide.signatures(example("list-escaped")?, &server, cx)?;
    let peer = example("private-peer")?;
    ensure!(peer.recovered.is_some());
    wide.documentation(peer, false, &server, cx)?;
    wide.documentation(peer, true, &server, cx)?;
    let narrow = Preview::new(output, true, project.clone(), app_state, cx)?;
    narrow.complete(example("open-trailing")?, &server, cx)?;
    narrow.signatures(example("map-pairs")?, &server, cx)?;
    narrow.signatures(example("many-varargs")?, &server, cx)?;
    narrow.documentation(example("generic-map")?, true, &server, cx)?;
    narrow.close(cx)?;
    wide.close(cx)?;
    ensure!(fs.write_count_for_path(Path::new(SOURCE)) == writes);
    println!("Java preview left the fixture unchanged");
    Ok(())
}
