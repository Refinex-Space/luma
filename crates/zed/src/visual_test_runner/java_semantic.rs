//! Real editor and dock rendering against a simulated JDT LS. The separate JDT LS
//! integration probe verifies server semantics and performance.

use std::{
    fs,
    path::{Component, Path, PathBuf},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use editor::{
    Editor, SelectionEffects,
    actions::{FindUsages, ShowSubtypes, ShowSupertypes},
    scroll::Autoscroll,
};
use gpui::{
    App, AppContext as _, Bounds, Focusable as _, VisualTestAppContext, WindowBounds,
    WindowOptions, point, px, size,
};
use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use lsp::{Location, Position, Range, TypeHierarchyItem, Uri, request};
use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
use serde_json::json;
use theme::ActiveTheme as _;
use workspace::{AppState, MultiWorkspace, Workspace, dock::PanelSizeState};

use super::{create_project_with_worktree, open_visual_window, run_visual_tests};

const PACKAGE: &str = "src/main/java/org/springframework/samples/petclinic";
const SOURCE: &str = "model/NamedEntity.java";
const PARENT: &str = "model/BaseEntity.java";
const CHILDREN: [&str; 3] = ["owner/Pet.java", "owner/PetType.java", "vet/Specialty.java"];

pub(super) fn run_isolated(output: &Path) -> Result<()> {
    ensure!(
        output.is_absolute() && !output.components().any(|part| part == Component::ParentDir),
        "LUMA_JAVA_SEMANTIC_VISUAL must be an absolute directory without '..'"
    );
    let fixture = std::env::var_os("LUMA_JAVA_SEMANTIC_FIXTURE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/java-integration/petclinic/project")
        })
        .canonicalize()
        .context("Set LUMA_JAVA_SEMANTIC_FIXTURE to a local Spring PetClinic checkout")?;
    let parent = output
        .ancestors()
        .find(|path| path.exists())
        .context("Missing Java screenshot parent")?
        .canonicalize()?;
    ensure!(
        !parent.starts_with(&fixture),
        "Screenshots must stay outside the fixture"
    );
    let isolated = tempfile::Builder::new()
        .prefix("luma-java-semantic-")
        .tempdir_in("/private/tmp")?;
    let home = isolated.path().join("home");
    let tmp = isolated.path().join("tmp");
    let root = isolated.path().join("petclinic");
    fs::create_dir_all(home.join("bin"))?;
    fs::create_dir(&tmp)?;
    for file in [SOURCE, PARENT].into_iter().chain(CHILDREN) {
        let source = fixture.join(PACKAGE).join(file);
        ensure!(
            source.is_file()
                && !source.is_symlink()
                && source.canonicalize()?.starts_with(&fixture),
            "Missing or external PetClinic source: {file}"
        );
        let destination = root.join(PACKAGE).join(file);
        fs::create_dir_all(destination.parent().context("Missing package directory")?)?;
        fs::copy(source, destination)?;
    }

    let keys: Vec<_> = std::env::vars_os().map(|(key, _)| key).collect();
    // SAFETY: main runs this before starting GPUI. Do not inherit Java installations,
    // shell configuration, extensions or provider credentials in the test app.
    unsafe {
        for key in keys {
            if !matches!(
                key.to_str(),
                Some(
                    "LANG"
                        | "LC_ALL"
                        | "ZED_STATELESS"
                        | "XPC_SERVICE_NAME"
                        | "XPC_FLAGS"
                        | "__CF_USER_TEXT_ENCODING"
                        | "LUMA_JAVA_SEMANTIC_VISUAL"
                )
            ) {
                std::env::remove_var(key);
            }
        }
        std::env::set_var("HOME", &home);
        std::env::set_var("TMPDIR", &tmp);
        std::env::set_var("PATH", home.join("bin"));
    }
    ensure!(
        paths::home_dir() == &home
            && paths::settings_file().starts_with(&home)
            && paths::data_dir().starts_with(&home),
        "Expected isolated Java settings and data directories"
    );
    fs::create_dir_all(output)?;
    ui::i18n::init(if output.ends_with("dark") {
        ui::i18n::Locale::English
    } else {
        ui::i18n::Locale::SimplifiedChinese
    });
    run_visual_tests(root, false)
}

fn symbol_range(text: &str, marker: &str, symbol: &str) -> Result<Range> {
    let (row, line) = text
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains(marker))
        .with_context(|| format!("Missing PetClinic fixture marker: {marker}"))?;
    let (prefix, _) = line.split_once(symbol).context("Missing fixture symbol")?;
    let row = u32::try_from(row)?;
    let column = prefix.encode_utf16().count();
    Ok(Range::new(
        Position::new(row, column.try_into()?),
        Position::new(row, (column + symbol.encode_utf16().count()).try_into()?),
    ))
}

fn class(root: &Path, file: &str) -> Result<TypeHierarchyItem> {
    let path = root.join(PACKAGE).join(file);
    let text = fs::read_to_string(&path)?;
    let (package, name) = file
        .strip_suffix(".java")
        .and_then(|file| file.split_once('/'))
        .context("Invalid PetClinic source path")?;
    let selection_range = symbol_range(&text, &format!("class {name} "), name)?;
    Ok(TypeHierarchyItem {
        name: name.to_owned(),
        kind: lsp::SymbolKind::CLASS,
        tags: None,
        detail: Some(format!("org.springframework.samples.petclinic.{package}")),
        uri: Uri::from_file_path(path)
            .ok()
            .context("Invalid Java source URI")?,
        range: Range::new(
            Position::new(selection_range.start.line, 0),
            selection_range.end,
        ),
        selection_range,
        data: Some(json!({"element": file})),
    })
}

fn simulate_jdtls(
    server: &lsp::FakeLanguageServer,
    root: &Path,
    source: &TypeHierarchyItem,
) -> Result<mpsc::Receiver<&'static str>> {
    let (sent, received) = mpsc::channel();
    server.set_request_handler::<request::TypeHierarchyPrepare, _, _>({
        let source = source.clone();
        move |params, _| {
            let source = source.clone();
            async move {
                let target = params.text_document_position_params;
                ensure!(
                    target.text_document.uri == source.uri
                        && target.position == source.selection_range.start,
                    "Expected hierarchy at NamedEntity"
                );
                Ok(Some(vec![source]))
            }
        }
    });
    server.set_request_handler::<request::TypeHierarchySupertypes, _, _>({
        let source = source.clone();
        let parent = class(root, PARENT)?;
        let sent = sent.clone();
        move |params, _| {
            let valid = params.item == source;
            let parent = parent.clone();
            let sent = sent.clone();
            async move {
                ensure!(valid, "Expected original JDT LS item for supertypes");
                sent.send("supertypes")?;
                Ok(Some(vec![parent]))
            }
        }
    });
    let mut children = Vec::new();
    let mut usages = Vec::new();
    for file in CHILDREN {
        let child = class(root, file)?;
        let text = fs::read_to_string(root.join(PACKAGE).join(file))?;
        for marker in [
            "import org.springframework.samples.petclinic.model.NamedEntity;",
            "extends NamedEntity",
        ] {
            usages.push(Location::new(
                child.uri.clone(),
                symbol_range(&text, marker, &source.name)?,
            ));
        }
        children.push(child);
    }
    server.set_request_handler::<request::TypeHierarchySubtypes, _, _>({
        let source = source.clone();
        let sent = sent.clone();
        move |params, _| {
            let valid = params.item == source;
            let children = children.clone();
            let sent = sent.clone();
            async move {
                ensure!(valid, "Expected original JDT LS item for subtypes");
                sent.send("subtypes")?;
                Ok(Some(children))
            }
        }
    });
    server.set_request_handler::<request::References, _, _>({
        let source = source.clone();
        move |params, _| {
            let source = source.clone();
            let sent = sent.clone();
            let usages = usages.clone();
            async move {
                let target = params.text_document_position;
                ensure!(
                    !params.context.include_declaration && target.text_document.uri == source.uri,
                    "Expected references to NamedEntity without declarations"
                );
                let range = source.selection_range;
                ensure!(
                    (range.start.character..=range.end.character)
                        .contains(&target.position.character),
                    "Expected cursor on NamedEntity"
                );
                let request = match target.position.line.checked_sub(range.start.line) {
                    Some(0) => "usages",
                    Some(1) => "refreshed-usages",
                    _ => anyhow::bail!("Unexpected NamedEntity line"),
                };
                sent.send(request)?;
                Ok(Some(usages))
            }
        }
    });
    Ok(received)
}

fn wait_for(
    cx: &mut VisualTestAppContext,
    state: &str,
    mut ready: impl FnMut(&App) -> bool,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        if cx.read(&mut ready) {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "Timed out waiting for {state}");
        // The worktree uses RealFs. Let filesystem threads finish while advancing
        // the GPUI clock for debounced requests in the editor.
        cx.advance_clock(Duration::from_millis(10));
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn settle_sources(cx: &mut VisualTestAppContext) {
    // A real filesystem can complete a preview after the deterministic GPUI
    // queue is empty. Pump through the preview debounce and its next frame.
    for _ in 0..12 {
        cx.run_until_parked();
        cx.advance_clock(Duration::from_millis(30));
        std::thread::sleep(Duration::from_millis(6));
    }
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let compact = output.ends_with("compact");
    let theme = if output.ends_with("dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let settings = json!({
        "theme": theme, "ui_language": if ui::is_chinese() {"zh-CN"} else {"en"},
        "code_lens": "on",
        "git": {"auto_fetch":{"enabled":false}},
        "maven":{"auto_import":false,"offline":true},
        "title_bar":{"show_sign_in":false}, "code_quality":{"automatic":false}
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
        app_state.languages.set_theme(cx.theme().clone());
        Ok(())
    })?;
    let source = class(root, SOURCE)?;
    let text = fs::read_to_string(root.join(PACKAGE).join(SOURCE))?;
    let counts = [
        (source.selection_range, CHILDREN.len() * 2),
        (symbol_range(&text, "private String name;", "name")?, 2),
        (
            symbol_range(&text, "public String getName()", "getName")?,
            1,
        ),
        (symbol_range(&text, "public void setName(", "setName")?, 0),
    ];
    let shifted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let line_shift = shifted.clone();
    let source_uri = source.uri.clone();
    cx.update(call_hierarchy::init);
    app_state.languages.add(Arc::new(Language::new(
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
    let root_uri = Uri::from_file_path(root)
        .ok()
        .context("Invalid Java root")?;
    let sources = root.join("src/main/java");
    let mut servers = app_state.languages.register_fake_lsp(
        "Java",
        FakeLspAdapter {
            name: "jdtls",
            capabilities: lsp::ServerCapabilities {
                references_provider: Some(lsp::OneOf::Left(true)),
                code_lens_provider: Some(lsp::CodeLensOptions {
                    resolve_provider: None,
                }),
                ..Default::default()
            },
            initializer: Some(Box::new(move |server| {
                let source_uri = source_uri.clone();
                let line_shift = line_shift.clone();
                server.set_request_handler::<request::CodeLensRequest, _, _>(move |params, _| {
                    let current = params.text_document.uri == source_uri;
                    let delta = u32::from(line_shift.load(std::sync::atomic::Ordering::Acquire));
                    async move {
                        Ok(current.then(|| {
                            counts
                                .into_iter()
                                .map(|(mut range, count)| lsp::CodeLens {
                                    range: {
                                        range.start.line += delta;
                                        range.end.line += delta;
                                        range
                                    },
                                    command: Some(lsp::Command {
                                        command: "java.show.references".into(),
                                        title: if count == 1 {
                                            "1 reference".into()
                                        } else {
                                            format!("{count} references")
                                        },
                                        arguments: None,
                                    }),
                                    data: None,
                                })
                                .collect()
                        }))
                    }
                });
                let sources = sources.clone();
                let root_uri = root_uri.clone();
                server.set_request_handler::<request::ExecuteCommand, _, _>(move |params, _| {
                    let response = match params.command.as_str() {
                        "java.project.getAll" => json!([root_uri.as_str()]),
                        "java.project.listSourcePaths" => json!({"status":true,"data":[{"projectName":"petclinic","path":sources}]}),
                        "java.project.getSettings" => json!({
                            "org.eclipse.jdt.ls.core.natureIds":["org.eclipse.jdt.core.javanature","org.eclipse.m2e.core.maven2Nature"],
                            "org.eclipse.jdt.ls.core.classpathEntries":[{"kind":3,"path":sources}]
                        }),
                        _ => serde_json::Value::Null,
                    };
                    async move { Ok(Some(response)) }
                });
            })),
            ..Default::default()
        },
    );
    let project = create_project_with_worktree(root, &app_state, cx)?;
    let source_path = cx.update(|cx| -> Result<_> {
        trusted_worktrees::init(Default::default(), cx);
        let store = project.read(cx).worktree_store();
        trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
        let (tree, path) = project
            .read(cx)
            .find_worktree(&root.join(PACKAGE).join(SOURCE), cx)
            .context("Missing PetClinic worktree")?;
        let id = tree.read(cx).id();
        let trusted = TrustedWorktrees::try_get_global(cx).context("Missing trust store")?;
        trusted.update(cx, |trusted, cx| {
            trusted.trust(&store, [PathTrust::Worktree(id)].into_iter().collect(), cx)
        });
        Ok((id, path))
    })?;
    let handle = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: if compact {
                    size(px(740.), px(610.))
                } else {
                    size(px(1320.), px(850.))
                },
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
    let open_source = |cx: &mut VisualTestAppContext| -> Result<_> {
        let task = cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.open_path(source_path.clone(), None, true, window, cx)
            })
        })?;
        cx.background_executor.allow_parking();
        let item = cx.foreground_executor.block_test(task);
        cx.background_executor.forbid_parking();
        let editor = item?
            .downcast::<Editor>()
            .context("Expected a Java editor")?;
        let buffer = cx
            .read(|cx| editor.read(cx).active_buffer(cx))
            .context("Missing Java buffer")?;
        wait_for(cx, "JDT LS document registration", |cx| {
            let store = workspace.read(cx).project().read(cx).lsp_store();
            !store
                .read(cx)
                .relevant_server_ids_for_capability_check(&buffer, cx)
                .is_empty()
        })?;
        cx.update_window(handle.into(), |_, window, cx| {
            let caret = buffer
                .read(cx)
                .point_utf16_to_point(language::point_from_lsp(source.selection_range.start).0);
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
        cx.capture_screenshot(handle.into())?;
        Ok(buffer)
    };
    let capture = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let path = output.join(format!("{name}.png"));
        ensure!(!path.is_symlink(), "Unexpected screenshot link");
        cx.capture_screenshot(handle.into())?.save(path)?;
        println!("Captured {name} (simulated JDT LS)");
        Ok(())
    };

    open_source(cx)?;
    let server = servers.try_recv().context("Expected simulated JDT LS")?;
    let responses = simulate_jdtls(&server, root, &source)?;
    let expect_response = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        wait_for(cx, name, |_| responses.try_recv().ok() == Some(name))?;
        cx.run_until_parked();
        Ok(())
    };
    let has_modal = |cx: &mut VisualTestAppContext| {
        cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| workspace.has_active_modal(window, cx))
        })
    };
    let active_file = |name: &str, cx: &App| {
        workspace
            .read(cx)
            .active_item_as::<Editor>(cx)
            .and_then(|editor| editor.read(cx).active_buffer(cx))
            .is_some_and(|buffer| {
                buffer
                    .read(cx)
                    .file()
                    .is_some_and(|file| file.file_name(cx) == name)
            })
    };
    cx.advance_clock(Duration::from_secs(1));
    wait_for(cx, "confirmed Java project", |cx| {
        matches!(
            workspace
                .read(cx)
                .project()
                .read(cx)
                .java_semantic_state(source_path.0, None),
            project::java_project::JavaSemanticState::Ready(_)
        )
    })?;
    capture("00-inline-usages", cx)?;
    let count_position = cx.update_window(handle.into(), |_, window, cx| {
        let editor = workspace
            .read(cx)
            .active_item_as::<Editor>(cx)
            .context("Missing source editor")?;
        editor.update(cx, |editor, cx| {
            let snapshot = editor.snapshot(window, cx);
            let row = editor.selections.newest_display(&snapshot).head().row();
            let end = editor::DisplayPoint::new(row, snapshot.line_len(row));
            let offset = editor
                .display_to_pixel_point(end, &snapshot, window, cx)
                .context("Declaration outside viewport")?;
            let origin = editor
                .last_bounds()
                .context("Missing editor bounds")?
                .origin;
            let style = editor.style(cx);
            let font = cx.text_system().resolve_font(&style.text.font());
            let font_size = style.text.font_size.to_pixels(window.rem_size());
            let gutter = snapshot.gutter_dimensions(font, font_size, style, window, cx);
            let height = style.text.line_height_in_pixels(window.rem_size());
            anyhow::Ok(
                origin + offset + point(gutter.width + gutter.margin + px(28.), height * 0.5),
            )
        })
    })??;
    cx.simulate_mouse_move(handle.into(), count_position, None, gpui::Modifiers::none());
    cx.simulate_click(handle.into(), count_position, gpui::Modifiers::none());
    expect_response("usages", cx)?;
    cx.simulate_keystrokes(handle.into(), "down");
    capture("00-usage-popup", cx)?;
    cx.simulate_keystrokes(handle.into(), "escape");
    cx.dispatch_action(handle.into(), ShowSupertypes);
    expect_response("supertypes", cx)?;
    ensure!(has_modal(cx)?, "Supertype picker did not open");
    capture("01-supertypes", cx)?;
    cx.dispatch_action(handle.into(), menu::Cancel);
    ensure!(!has_modal(cx)?, "Supertype picker did not dismiss");

    open_source(cx)?;
    cx.dispatch_action(handle.into(), ShowSubtypes);
    expect_response("subtypes", cx)?;
    ensure!(has_modal(cx)?, "Subtype picker did not open");
    capture("02-subtypes", cx)?;
    cx.dispatch_action(handle.into(), menu::Confirm);
    wait_for(cx, "navigation to Pet.java", |cx| {
        active_file("Pet.java", cx)
    })?;
    ensure!(
        !has_modal(cx)?,
        "Subtype picker remained open after navigation"
    );
    capture("03-subtype-declaration", cx)?;

    let buffer = open_source(cx)?;
    cx.dispatch_action(handle.into(), FindUsages);
    expect_response("usages", cx)?;
    cx.update(|cx| -> Result<()> {
        let dock = workspace.read(cx).bottom_dock().clone();
        let panel = dock
            .read(cx)
            .visible_panel()
            .filter(|panel| panel.persistent_name() == "JavaUsagesPanel")
            .context("Java usages dock did not open")?
            .clone();
        dock.update(cx, |dock, cx| {
            dock.set_panel_size_state(
                panel.as_ref(),
                PanelSizeState {
                    size: Some(px(if compact { 245. } else { 355. })),
                    flex: None,
                },
                cx,
            )
        });
        Ok(())
    })?;
    settle_sources(cx);
    capture("04-usages", cx)?;
    cx.simulate_keystrokes(handle.into(), "space");
    settle_sources(cx);
    capture("04a-preview", cx)?;
    cx.simulate_keystrokes(handle.into(), "space");
    shifted.store(true, std::sync::atomic::Ordering::Release);
    buffer
        .update(cx, |buffer, cx| buffer.edit([(0..0, "\n")], None, cx))
        .context("Failed to shift NamedEntity in memory")?;
    expect_response("refreshed-usages", cx)?;
    settle_sources(cx);
    capture("05-refreshed-usages", cx)?;
    cx.simulate_keystrokes(handle.into(), "right");
    capture("06-library-usages", cx)?;
    cx.simulate_keystrokes(handle.into(), "left end enter");
    wait_for(cx, "navigation to the last usage", |cx| {
        active_file("Specialty.java", cx)
    })?;
    capture("07-usage-location", cx)?;
    cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
    cx.run_until_parked();
    Ok(())
}
