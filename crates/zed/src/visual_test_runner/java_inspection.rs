use std::{
    collections::BTreeMap,
    fs,
    path::{Component, Path, PathBuf},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use editor::{
    Editor, SelectionEffects,
    actions::{OpenInspections, PreviewOrganizeImports},
    scroll::Autoscroll,
};
use gpui::{
    App, AppContext as _, Bounds, Entity, Focusable as _, VisualTestAppContext, WindowBounds,
    WindowHandle, WindowOptions, point, px, size,
};
use language::{Buffer, FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use lsp::{CodeActionKind, Diagnostic, Position, Range, Uri, notification, request};
use project::{
    ProjectPath,
    trusted_worktrees::{self, PathTrust, TrustedWorktrees},
};
use serde_json::json;
use settings::{Settings as _, SettingsStore, UiLanguage, UiLanguageSetting};
use workspace::{AppState, MultiWorkspace, Workspace, dock::PanelSizeState};

use super::{create_project_with_worktree, open_visual_window, run_visual_tests};

const PACKAGE: &str = "src/main/java/org/springframework/samples/petclinic/model";
const PERSON: &str = "Person.java";
const BASE: &str = "BaseEntity.java";

pub(super) fn run_isolated(output: &Path) -> Result<()> {
    ensure!(
        output.is_absolute() && !output.components().any(|part| part == Component::ParentDir),
        "LUMA_JAVA_INSPECTION_VISUAL must be an absolute directory without '..'"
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
        .context("Missing screenshot parent")?
        .canonicalize()?;
    ensure!(
        !parent.starts_with(&fixture),
        "Keep screenshots outside PetClinic"
    );
    let isolated = tempfile::Builder::new()
        .prefix("luma-java-inspections-")
        .tempdir_in("/private/tmp")?;
    let home = isolated.path().join("home");
    let tmp = isolated.path().join("tmp");
    let root = isolated.path().join("petclinic");
    fs::create_dir_all(home.join("bin"))?;
    fs::create_dir(&tmp)?;
    fs::create_dir_all(root.join(PACKAGE))?;
    for file in [BASE, PERSON] {
        let source = fixture.join(PACKAGE).join(file);
        ensure!(
            source.is_file()
                && !source.is_symlink()
                && source.canonicalize()?.starts_with(&fixture),
            "Missing or external PetClinic source: {file}"
        );
        fs::copy(source, root.join(PACKAGE).join(file))?;
    }

    let keys: Vec<_> = std::env::vars_os().map(|(key, _)| key).collect();
    // SAFETY: main has not started GPUI or any workers. No installed analyzers,
    // extensions or shell configuration should reach this test workspace.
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
                        | "LUMA_JAVA_INSPECTION_VISUAL"
                        | "LUMA_JAVA_INSPECTION_LANGUAGE"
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
    run_visual_tests(root, false)
}

pub(super) fn configure(cx: &mut VisualTestAppContext) -> Result<()> {
    let mut settings = json!({"code_quality": {"automatic": false}});
    if let Ok(language) = std::env::var("LUMA_JAVA_INSPECTION_LANGUAGE") {
        ensure!(
            matches!(language.as_str(), "en" | "zh-CN"),
            "Expected en or zh-CN"
        );
        settings["ui_language"] = language.into();
    }
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    ui::i18n::init(cx.read(|cx| match UiLanguageSetting::get_global(cx).0 {
        UiLanguage::English => ui::i18n::Locale::English,
        UiLanguage::SimplifiedChinese => ui::i18n::Locale::SimplifiedChinese,
    }));
    Ok(())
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
        cx.advance_clock(Duration::from_millis(10));
        // RealFs runs outside the simulated GPUI scheduler.
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct OpenFile {
    path: ProjectPath,
    uri: Uri,
    buffer: Entity<Buffer>,
    original: String,
    unsaved: String,
    diagnostics: Vec<Diagnostic>,
    removal: Range,
}

fn open_file(
    source: &Path,
    other: &Path,
    workspace: &Entity<Workspace>,
    handle: WindowHandle<MultiWorkspace>,
    cx: &mut VisualTestAppContext,
) -> Result<OpenFile> {
    let project = cx.read(|cx| workspace.read(cx).project().clone());
    let path = cx
        .read(|cx| project.read(cx).find_project_path(source, cx))
        .context("Missing PetClinic source")?;
    let task = cx.update_window(handle.into(), |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.open_path(path.clone(), None, true, window, cx)
        })
    })?;
    cx.background_executor.allow_parking();
    let item = cx.foreground_executor.block_test(task);
    cx.background_executor.forbid_parking();
    let editor = item?.downcast::<Editor>().context("Expected Java editor")?;
    let buffer = cx
        .read(|cx| editor.read(cx).active_buffer(cx))
        .context("Missing Java buffer")?;
    let original = fs::read_to_string(source)?;
    let mut unsaved = cx.read(|cx| buffer.read(cx).text());
    let offset = unsaved.find("import ").context("Missing imports")?;
    let start = u32::try_from(unsaved[..offset].lines().count())?;
    let mut extra = String::new();
    let mut diagnostics = Vec::new();
    // Borrow imports verbatim from the other model. Neither on-disk file
    // contains these unused imports, even while both previews are open.
    for line in fs::read_to_string(other)?
        .lines()
        .filter(|line| line.starts_with("import ") && !unsaved.contains(line))
        .take(2)
    {
        let name = line
            .strip_prefix("import ")
            .and_then(|rest| rest.strip_suffix(';'))
            .context("Expected a single import per line")?;
        let row = start + u32::try_from(diagnostics.len())?;
        diagnostics.push(Diagnostic {
            range: Range::new(
                Position::new(row, 7),
                Position::new(row, 7 + u32::try_from(name.encode_utf16().count())?),
            ),
            severity: Some(lsp::DiagnosticSeverity::WARNING),
            code: Some(lsp::NumberOrString::String("268435844".into())),
            source: Some("Java".into()),
            tags: Some(vec![lsp::DiagnosticTag::UNNECESSARY]),
            message: format!("The import {name} is never used").into(),
            ..Default::default()
        });
        extra.push_str(line);
        extra.push('\n');
    }
    ensure!(
        diagnostics.len() == 2,
        "Expected two distinct PetClinic imports"
    );
    unsaved.insert_str(offset, &extra);
    buffer
        .update(cx, |buffer, cx| {
            buffer.edit([(offset..offset, extra)], None, cx)
        })
        .context("Could not stage unsaved imports")?;
    wait_for(cx, "JDT LS document sync", |cx| {
        let store = project.read(cx).lsp_store();
        let store = store.read(cx);
        store
            .relevant_server_ids_for_capability_check(&buffer, cx)
            .into_iter()
            .any(|id| {
                store
                    .current_document_version(buffer.read(cx), id)
                    .is_some()
            })
    })?;
    cx.update_window(handle.into(), |_, window, cx| {
        editor.update(cx, |editor, cx| {
            let caret = language::Point::new(start, 0);
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::top_relative(2.0)),
                window,
                cx,
                |selections| selections.select_ranges([caret..caret]),
            );
        });
        window.focus(&editor.focus_handle(cx), cx);
    })?;
    Ok(OpenFile {
        path,
        uri: Uri::from_file_path(source)
            .ok()
            .context("Invalid PetClinic URI")?,
        buffer,
        original,
        unsaved,
        diagnostics,
        removal: Range::new(Position::new(start, 0), Position::new(start + 2, 0)),
    })
}

fn simulate_jdtls(server: &lsp::FakeLanguageServer, files: &[OpenFile]) -> mpsc::Receiver<Uri> {
    let (sent, received) = mpsc::channel();
    let mut removals = BTreeMap::new();
    for file in files {
        server.notify::<notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
            uri: file.uri.clone(),
            version: None,
            diagnostics: file.diagnostics.clone(),
        });
        removals.insert(file.uri.as_str().to_owned(), file.removal);
    }
    server.set_request_handler::<request::CodeActionRequest, _, _>(move |params, _| {
        let uri = params.text_document.uri;
        let removal = removals.get(uri.as_str()).copied();
        let sent = sent.clone();
        async move {
            if params.context.only.as_deref() != Some(&[CodeActionKind::SOURCE_ORGANIZE_IMPORTS]) {
                return Ok(None);
            }
            ensure!(
                params.context.diagnostics.is_empty(),
                "Unexpected diagnostic in batch"
            );
            let removal = removal.context("Unexpected Java document")?;
            let action = serde_json::from_value(json!([{
                "title": "Organize imports",
                "kind": "source.organizeImports",
                "edit": {"changes": {uri.as_str(): [{"range": removal, "newText": ""}]}}
            }]))?;
            sent.send(uri)?;
            Ok(Some(action))
        }
    });
    received
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    cx.update(diagnostics::init);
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
    let mut servers = app_state.languages.register_fake_lsp(
        "Java",
        FakeLspAdapter {
            name: "jdtls",
            capabilities: lsp::ServerCapabilities {
                code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                    lsp::TextDocumentSyncKind::INCREMENTAL,
                )),
                ..Default::default()
            },
            initializer: Some(Box::new(|server| {
                server.set_request_handler::<request::ExecuteCommand, _, _>(|_, _| async {
                    Ok(Some(json!([])))
                });
                server.set_request_handler::<request::CodeActionRequest, _, _>(|_, _| async {
                    Ok(None)
                });
            })),
            ..Default::default()
        },
    );
    let project = create_project_with_worktree(root, &app_state, cx)?;
    cx.update(|cx| -> Result<()> {
        trusted_worktrees::init(Default::default(), cx);
        let store = project.read(cx).worktree_store();
        trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
        let id = project
            .read(cx)
            .worktrees(cx)
            .next()
            .context("Missing PetClinic worktree")?
            .read(cx)
            .id();
        let trusted = TrustedWorktrees::try_get_global(cx).context("Missing trust store")?;
        trusted.update(cx, |trusted, cx| {
            trusted.trust(&store, [PathTrust::Worktree(id)].into_iter().collect(), cx)
        });
        Ok(())
    })?;
    let handle = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(1230.), px(800.)),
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
    let person = root.join(PACKAGE).join(PERSON);
    let base = root.join(PACKAGE).join(BASE);
    let files = [
        open_file(&person, &base, &workspace, handle, cx)?,
        open_file(&base, &person, &workspace, handle, cx)?,
    ];
    let server = servers.try_recv().context("Expected simulated JDT LS")?;
    let requests = simulate_jdtls(&server, &files);
    wait_for(cx, "four JDT diagnostics", |cx| {
        let store = workspace.read(cx).project().read(cx).lsp_store();
        files.iter().all(|file| {
            store.read(cx).java_inspection_diagnostics(&file.path).len() == file.diagnostics.len()
        })
    })?;
    cx.capture_screenshot(handle.into())?;
    cx.dispatch_action(handle.into(), OpenInspections);
    cx.update(|cx| -> Result<()> {
        let dock = workspace.read(cx).bottom_dock().clone();
        let panel = dock
            .read(cx)
            .visible_panel()
            .filter(|panel| panel.persistent_name() == "CodeQualityPanel")
            .context("Java inspections did not open the Code Quality dock")?
            .clone();
        dock.update(cx, |dock, cx| {
            dock.set_panel_size_state(
                panel.as_ref(),
                PanelSizeState {
                    size: Some(px(350.)),
                    flex: None,
                },
                cx,
            )
        });
        Ok(())
    })?;
    let capture = |name: &str, cx: &mut VisualTestAppContext| -> Result<_> {
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let path = output.join(format!("{name}.png"));
        ensure!(!path.is_symlink(), "Unexpected screenshot link");
        let frame = cx.capture_screenshot(handle.into())?;
        frame.save(path)?;
        println!("Captured {name} (simulated JDT LS)");
        let height = frame.height() / 3;
        Ok(
            image::imageops::crop_imm(&frame, 0, frame.height() - height, frame.width(), height)
                .to_image(),
        )
    };

    cx.advance_clock(Duration::from_millis(100));
    let list = capture("01-inspections", cx)?;
    cx.simulate_keystrokes(handle.into(), "space");
    let details = capture("02-details", cx)?;
    ensure!(list != details, "Space did not reveal inspection details");
    cx.simulate_keystrokes(handle.into(), "down");
    ensure!(
        details != capture("03-next-finding", cx)?,
        "Down did not change selection"
    );

    cx.dispatch_action(handle.into(), PreviewOrganizeImports);
    let preview = capture("04-organize-imports", cx)?;
    let requested = requests.try_iter().collect::<Vec<_>>();
    ensure!(
        requested.len() == files.len() && files.iter().all(|file| requested.contains(&file.uri)),
        "Expected one organize-imports request for each open file"
    );
    cx.simulate_keystrokes(handle.into(), "escape");
    let cancelled = capture("05-cancelled", cx)?;
    ensure!(preview != cancelled, "Escape did not dismiss the preview");
    ensure!(
        cancelled == list,
        "Escape did not restore the findings list"
    );
    for file in &files {
        ensure!(
            cx.read(|cx| file.buffer.read(cx).text()) == file.unsaved
                && fs::read_to_string(file.uri.to_file_path().ok().context("Invalid Java path")?)?
                    == file.original,
            "Cancelled preview changed a document"
        );
    }

    let [person, _] = &files;
    cx.simulate_keystrokes(handle.into(), "end enter");
    wait_for(cx, "navigation to Person.java", |cx| {
        workspace
            .read(cx)
            .active_item_as::<Editor>(cx)
            .and_then(|editor| editor.read(cx).active_buffer(cx))
            .is_some_and(|buffer| buffer == person.buffer)
    })?;
    let target = person
        .diagnostics
        .last()
        .context("Missing navigation target")?
        .range;
    let editor = cx
        .read(|cx| workspace.read(cx).active_item_as::<Editor>(cx))
        .context("Missing Java editor after navigation")?;
    editor.update(cx, |editor, cx| -> Result<()> {
        let selected = editor
            .selections
            .newest::<language::Point>(&editor.display_snapshot(cx))
            .range();
        let buffer = person.buffer.read(cx);
        ensure!(
            selected.start == buffer.point_utf16_to_point(language::point_from_lsp(target.start).0)
                && selected.end
                    == buffer.point_utf16_to_point(language::point_from_lsp(target.end).0),
            "Enter selected the wrong diagnostic range"
        );
        Ok(())
    })?;
    capture("06-location", cx)?;
    cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
    cx.run_until_parked();
    Ok(())
}
