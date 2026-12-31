//! The Java import replays a JDT LS capture. Spring Tools indexes the isolated
//! Spring Guides sources and answers all bean queries in a real child process.

use std::{
    fs,
    path::{Component, Path},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use editor::{
    Editor, SelectionEffects,
    actions::{FindSpringInjections, GoToSpringBean, ShowSpringBeans},
    scroll::Autoscroll,
};
use gpui::{
    App, AppContext as _, Bounds, Entity, Focusable as _, VisualTestAppContext, WindowBounds,
    WindowHandle, WindowOptions, point, px, size,
};
use language::{Language, LanguageConfig, LanguageMatcher, Point, ToPointUtf16 as _, point_to_lsp};
use project::{
    LocalProjectFlags, Project, WorktreeId,
    java_project::JavaImportStatus,
    spring::{
        SpringStatus,
        fixture::{APPLICATION, BEAN_PROBE, PROPERTIES, SERVICE, recorded_jdt, selected_path},
    },
    trusted_worktrees::{self, PathTrust, TrustedWorktrees},
};
use workspace::{AppState, MultiWorkspace, Workspace};

use super::{add_visual_worktree, open_visual_window, run_visual_tests};

pub(super) fn run_isolated(output: &Path) -> Result<()> {
    ensure!(
        output.is_absolute() && !output.components().any(|part| part == Component::ParentDir),
        "LUMA_SPRING_VISUAL must be an absolute directory without '..'"
    );
    let fixture = selected_path("LUMA_TEST_SPRING_ROOT")?;
    let persistence = std::env::var_os("LUMA_ORM_PROBE").is_some();
    let microservices = std::env::var_os("LUMA_MICROSERVICES_PROBE").is_some();
    let parent = output
        .ancestors()
        .find(|path| path.exists())
        .context("Missing screenshot parent")?
        .canonicalize()?;
    ensure!(
        !parent.starts_with(&fixture)
            && !parent.starts_with(selected_path("MAVEN_REPO_LOCAL")?)
            && !parent.starts_with(selected_path("JAVA_8_HOME")?)
            && !parent.starts_with(selected_path("LUMA_TEST_SPRING_JDK")?),
        "Keep screenshots outside the fixture, Maven repository and JDKs"
    );
    let isolated = tempfile::Builder::new()
        .prefix("luma-spring-visual-")
        .tempdir_in("/private/tmp")?;
    let home = isolated.path().join("home");
    let tmp = isolated.path().join("tmp");
    let root = isolated.path().join("complete");
    fs::create_dir_all(home.join("bin"))?;
    fs::create_dir(&tmp)?;
    // Only trust the public sample's inputs and compiled classes. Leave out
    // workspace settings, wrappers and Maven status files with host paths.
    for file in [
        "pom.xml",
        "application/pom.xml",
        "library/pom.xml",
        APPLICATION,
        SERVICE,
        PROPERTIES,
        "library/src/main/java/com/example/multimodule/service/ServiceProperties.java",
        "library/src/test/java/com/example/multimodule/service/MyServiceTest.java",
        "application/src/test/java/com/example/multimodule/application/DemoApplicationTest.java",
        "application/target/classes/application.properties",
        "application/target/classes/com/example/multimodule/application/DemoApplication.class",
        "application/target/test-classes/com/example/multimodule/application/DemoApplicationTest.class",
        "library/target/classes/com/example/multimodule/service/MyService.class",
        "library/target/classes/com/example/multimodule/service/ServiceProperties.class",
        "library/target/test-classes/com/example/multimodule/service/MyServiceTest.class",
        "library/target/test-classes/com/example/multimodule/service/MyServiceTest$TestConfiguration.class",
    ].into_iter().filter(|file| !(persistence || microservices) || file.ends_with("pom.xml")) {
        let source = fixture.join(file);
        ensure!(
            source.is_file() && source.canonicalize()? == source,
            "Missing or linked Spring Guides fixture file: {file}"
        );
        let destination = root.join(file);
        fs::create_dir_all(destination.parent().context("Missing fixture directory")?)?;
        fs::copy(source, destination)?;
    }
    if std::env::var_os("LUMA_SPRING_BEAN_PROBE").is_some() {
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../project/src/spring/fixtures/bean_graph/BeanProbe.java");
        let destination = root.join(BEAN_PROBE);
        fs::create_dir_all(destination.parent().context("Missing source directory")?)?;
        fs::copy(source, destination)?;
    }
    if std::env::var_os("LUMA_SPRING_ENDPOINT_PROBE").is_some() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../project/src/spring/fixtures/endpoints");
        for (scope, source) in [
            ("library", "ItemApi"),
            ("library", "Lookup"),
            ("application", "ItemController"),
            ("application", "ReportController"),
            ("conflict", "ConflictController"),
        ] {
            let module = if scope == "conflict" {
                "application"
            } else {
                scope
            };
            let relative = format!("src/main/java/sample/{source}.java");
            let destination = root.join(module).join(&relative);
            fs::create_dir_all(destination.parent().context("Missing Java directory")?)?;
            fs::copy(fixture.join(scope).join(relative), destination)?;
        }
    }
    if std::env::var_os("LUMA_SPRING_CONFIGURATION_PROBE").is_some() {
        let samples = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../project/src/spring/fixtures/configuration");
        for path in [
            "library/src/main/java/sample/ClientProperties.java",
            "application/src/main/java/sample/ClientConfiguration.java",
            "application/src/main/resources/application.yml",
            "application/src/main/resources/application.properties",
            "application/src/main/resources/application-dev.yaml",
            "application/src/main/resources/application-prod.properties",
            "application/src/main/resources/application-blue.yml",
            "application/src/main/resources/client-defaults.properties",
            "application/src/main/resources/META-INF/additional-spring-configuration-metadata.json",
        ] {
            let destination = root.join(path);
            fs::create_dir_all(
                destination
                    .parent()
                    .context("Missing configuration directory")?,
            )?;
            fs::copy(samples.join(path), destination)?;
        }
    }
    if std::env::var_os("LUMA_JVM_PROBE").is_some() {
        super::jvm::fixtures(&root, &selected_path("LUMA_JVM_PROBE")?)?;
    }
    if std::env::var_os("LUMA_APT_PROBE").is_some() {
        super::annotation_processing::fixtures(&root, &selected_path("LUMA_APT_PROBE")?)?;
    }
    if persistence {
        let prepared = selected_path("LUMA_ORM_PROBE")?;
        super::java_orm::fixtures(&root, &prepared)?;
        if std::env::var_os("LUMA_RELATED_PROBE").is_some() {
            let catalog = prepared.join("customers.sqlite");
            ensure!(
                catalog.canonicalize()? == catalog
                    && catalog.is_file()
                    && catalog.metadata()?.len() < 256 * 1024
                    && catalog.metadata()?.permissions().readonly(),
                "Expected a read-only catalog fixture"
            );
            fs::copy(catalog, home.join("customers.sqlite"))?;
        }
    }
    if microservices {
        super::microservices::fixtures(&root)?;
    }
    let keys = std::env::vars_os().map(|(key, _)| key).collect::<Vec<_>>();
    // SAFETY: main runs this before starting GPUI or its executors. Never
    // inherit user shell settings, credentials or extra JVM arguments.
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
                        | "LUMA_SPRING_VISUAL"
                        | "LUMA_SPRING_BEAN_PROBE"
                        | "LUMA_SPRING_ENDPOINT_PROBE"
                        | "LUMA_SPRING_CONFIGURATION_PROBE"
                        | "LUMA_JVM_PROBE"
                        | "LUMA_APT_PROBE"
                        | "LUMA_ORM_PROBE"
                        | "LUMA_RELATED_PROBE"
                        | "LUMA_MICROSERVICES_PROBE"
                        | "JAVA_25_HOME"
                        | "LUMA_BEAN_COMPACT"
                        | "LUMA_BOOT_DASHBOARD"
                        | "LUMA_BOOT_JDT_RECORDING"
                        | "LUMA_BOOT_JDK"
                        | "LUMA_TEST_SPRING_ROOT"
                        | "LUMA_TEST_SPRING_JAR"
                        | "LUMA_TEST_SPRING_JDK"
                        | "JAVA_8_HOME"
                        | "MAVEN_REPO_LOCAL"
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
        "Expected isolated Spring settings and data directories"
    );
    if persistence && std::env::var_os("LUMA_RELATED_PROBE").is_some() {
        // The visual harness uses an in-memory application database. Mirror
        // init_paths for the real SQLite metadata requests and their audit.
        fs::create_dir_all(paths::database_dir())?;
    }
    fs::create_dir_all(output)?;
    ui::i18n::init(ui::i18n::Locale::SimplifiedChinese);
    run_visual_tests(root, false)
}

pub(super) fn wait_for<T>(
    cx: &VisualTestAppContext,
    seconds: u64,
    state: &str,
    mut ready: impl FnMut(&App) -> Result<Option<T>>,
) -> Result<T> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        cx.run_until_parked();
        if let Some(value) = cx.read(&mut ready)? {
            return Ok(value);
        }
        ensure!(Instant::now() < deadline, "Timed out waiting for {state}");
        // RealFs and the language server run outside GPUI's test clock.
        cx.advance_clock(Duration::from_millis(10));
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn local_java_project(
    app_state: &AppState,
    cx: &mut VisualTestAppContext,
) -> Entity<Project> {
    cx.update(|cx| {
        trusted_worktrees::init(Default::default(), cx);
        Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            Some(Default::default()),
            LocalProjectFlags {
                init_worktree_trust: true,
                watch_global_configs: false,
            },
            cx,
        )
    })
}

pub(super) fn server(
    project: &Project,
    tree: WorktreeId,
    cx: &App,
) -> Option<Arc<lsp::LanguageServer>> {
    let id = project.spring_project(tree)?.server_id()?;
    project.lsp_store().read(cx).language_server_for_id(id)
}

pub(super) fn selected(
    workspace: &Workspace,
    path: &Path,
    position: lsp::Position,
    symbol: &str,
    cx: &App,
) -> Option<Entity<Editor>> {
    let editor = workspace.active_item_as::<Editor>(cx)?;
    let selection = editor.read(cx).selections.newest_anchor();
    let buffer = editor.read(cx).buffer().read(cx);
    let (source, start) = buffer.text_anchor_for_position(selection.start, cx)?;
    let (target, end) = buffer.text_anchor_for_position(selection.end, cx)?;
    let text = source.read(cx);
    (source == target
        && text.file()?.as_local()?.abs_path(cx) == path
        && point_to_lsp(start.to_point_utf16(text)) == position
        && text.text_for_range(start..end).collect::<String>() == symbol)
        .then_some(editor)
}

fn navigate(
    handle: WindowHandle<MultiWorkspace>,
    root: &Path,
    output: &Path,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let workspace = handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx);
        multi.workspace().clone()
    })?;
    let has_modal = |cx: &mut VisualTestAppContext| {
        cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| workspace.has_active_modal(window, cx))
        })
    };
    let capture = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.update_window(handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let mut screenshot = tempfile::NamedTempFile::new_in(output)?;
        cx.capture_screenshot(handle.into())?
            .write_to(&mut screenshot, image::ImageFormat::Png)?;
        screenshot.persist(output.join(format!("{name}.png")))?;
        println!("Captured {name} (Spring Tools, recorded JDT LS)");
        Ok(())
    };
    let confirm = |picker: &str,
                   location: &str,
                   file: &str,
                   position,
                   symbol: &str,
                   cx: &mut VisualTestAppContext|
     -> Result<_> {
        ensure!(has_modal(cx)?, "Expected the {picker} picker");
        capture(picker, cx)?;
        cx.dispatch_action(handle.into(), menu::Confirm);
        let path = root.join(file);
        let editor = wait_for(cx, 10, location, |cx| {
            Ok(selected(workspace.read(cx), &path, position, symbol, cx))
        })?;
        ensure!(!has_modal(cx)?, "The {picker} picker did not dismiss");
        capture(location, cx)?;
        Ok(editor)
    };
    cx.capture_screenshot(handle.into())?;
    cx.dispatch_action(handle.into(), ShowSpringBeans);
    let application = confirm(
        "01-beans",
        "02-main",
        APPLICATION,
        lsp::Position::new(23, 20),
        "main",
        cx,
    )?;
    cx.update_window(handle.into(), |_, window, cx| {
        application.update(cx, |editor, cx| {
            let caret = Point::new(14, 35);
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::center()),
                window,
                cx,
                |selections| selections.select_ranges([caret..caret]),
            );
        });
        window.focus(&application.focus_handle(cx), cx);
        window.refresh();
    })?;
    cx.run_until_parked();
    cx.capture_screenshot(handle.into())?;
    cx.dispatch_action(handle.into(), GoToSpringBean);
    confirm(
        "03-candidates",
        "04-service",
        SERVICE,
        lsp::Position::new(7, 13),
        "MyService",
        cx,
    )?;
    // Leave the declaration selected to exercise reverse navigation from
    // the editor's actual selection, including its half-open end position.
    cx.dispatch_action(handle.into(), FindSpringInjections);
    confirm(
        "05-injections",
        "06-constructor",
        APPLICATION,
        lsp::Position::new(14, 34),
        "myService",
        cx,
    )?;
    Ok(())
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let fixture = selected_path("LUMA_TEST_SPRING_ROOT")?;
    let jvm = std::env::var_os("LUMA_JVM_PROBE").is_some();
    let processing = std::env::var_os("LUMA_APT_PROBE").is_some();
    let persistence = std::env::var_os("LUMA_ORM_PROBE").is_some();
    let microservices = std::env::var_os("LUMA_MICROSERVICES_PROBE").is_some();
    let java_only = jvm || processing || persistence;
    let jar = if java_only {
        None
    } else {
        Some(selected_path("LUMA_TEST_SPRING_JAR")?)
    };
    let launcher = selected_path("LUMA_TEST_SPRING_JDK")?;
    let sdk = selected_path("JAVA_8_HOME")?;
    let mut settings = serde_json::json!({
        "code_quality": {"automatic": false},
        "maven": {"auto_import": false, "offline": true},
        "lsp": {"spring-boot": {"settings": {"server_jar": jar}}},
        "jdk": {"projects": {(root.to_str().context("UTF-8 worktree")?): {"sdk": sdk, "spring": launcher}}}
    });
    if processing {
        settings["maven"]["local_repository"] =
            serde_json::json!(selected_path("LUMA_APT_PROBE")?.join("repository"));
    }
    if persistence || microservices {
        settings["maven"]["local_repository"] =
            serde_json::json!(selected_path("MAVEN_REPO_LOCAL")?);
    }
    let related_theme =
        std::env::var_os("LUMA_RELATED_PROBE").map(|_| super::related::theme_name(output));
    if let Some(name) = related_theme {
        // Project and worktree initialization can reapply the settings theme
        // after an explicit change to GlobalTheme, before the first screenshot.
        settings["theme"] = serde_json::json!(name);
    }
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    if let Some(name) = related_theme {
        use theme::ActiveTheme as _;
        cx.update(|cx| -> Result<()> {
            let themes = theme::ThemeRegistry::global(cx);
            theme_settings::load_user_theme(
                &themes,
                include_bytes!("../../../../assets/themes/luma/luma.json"),
            )?;
            theme::GlobalTheme::update_theme(cx, themes.get(name)?);
            app_state.languages.set_theme(cx.theme().clone());
            cx.clear_key_bindings();
            for asset in [
                settings::DEFAULT_KEYMAP_PATH,
                settings::SPECIFIC_OVERRIDES_KEYMAP_PATH,
            ] {
                let mut bindings =
                    settings::KeymapFile::load_asset_allow_partial_failure(asset, cx)?;
                for binding in &mut bindings {
                    binding.set_meta(settings::KeybindSource::Default.meta());
                }
                cx.bind_keys(bindings);
            }
            Ok(())
        })?;
        ensure!(
            cx.read(|cx| cx.theme().name.as_ref() == name),
            "Unexpected theme"
        );
    }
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
    let project = local_java_project(&app_state, cx);
    let dashboard = std::env::var_os("LUMA_BOOT_DASHBOARD").is_some();
    if dashboard || jvm || processing || microservices {
        cx.update(debugger_ui::init);
    }
    let project = add_visual_worktree(project, root, cx)?;
    let (tree, store, trust) = cx.read(|cx| -> Result<_> {
        let project = project.read(cx);
        Ok((
            project
                .find_project_path(
                    root.join(if persistence {
                        super::java_orm::MAPPER
                    } else if microservices {
                        super::microservices::ORDER
                    } else {
                        APPLICATION
                    }),
                    cx,
                )
                .context("Missing Spring worktree")?
                .worktree_id,
            project.worktree_store(),
            TrustedWorktrees::try_get_global(cx).context("Missing worktree trust")?,
        ))
    })?;
    let paths = collections::HashSet::from_iter([PathTrust::Worktree(tree)]);
    trust.update(cx, |trust, cx| trust.trust(&store, paths.clone(), cx));
    let handle = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(
                    px(if std::env::var_os("LUMA_BEAN_COMPACT").is_some() {
                        if persistence { 560. } else { 690. }
                    } else {
                        1280.
                    }),
                    px(800.),
                ),
            })),
            focus: false,
            show: false,
            ..Default::default()
        },
        {
            let project = project.clone();
            move |window, cx| {
                let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
                if persistence {
                    workspace.update(cx, |workspace, cx| {
                        database_ui::add_to_workspace(workspace, window, cx)
                    });
                }
                cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
            }
        },
    )?;
    let jdt = cx.update(|cx| recorded_jdt(root, &fixture, &sdk, &project, tree, cx))?;
    if jvm {
        super::jvm::fixture_symbols(&jdt, root);
    }
    if microservices {
        super::microservices::fixture_symbols(&jdt, root)?;
    }
    let stage = if java_only {
        "recorded JDT import"
    } else {
        "Spring Tools index"
    };
    let result = wait_for(cx, 65, stage, |cx| {
        let project = project.read(cx);
        let java = project.java_project(tree).context("Missing JDT import")?;
        ensure!(
            matches!(
                java.status(),
                JavaImportStatus::Loading | JavaImportStatus::Ready
            ),
            "JDT import failed: {:?}",
            java.status()
        );
        if java_only {
            return Ok((java.status() == &JavaImportStatus::Ready).then_some(()));
        }
        let Some(slot) = project.spring_project(tree) else {
            return Ok(None);
        };
        match &slot.status {
            SpringStatus::Starting | SpringStatus::Importing | SpringStatus::Indexing => {
                return Ok(None);
            }
            SpringStatus::Incomplete if !slot.pending_modules.is_empty() => return Ok(None),
            SpringStatus::Ready => {}
            other => anyhow::bail!("Spring import {other:?}, issues {:?}", slot.issues),
        }
        let server = server(project, tree, cx).context("Missing Spring Tools server")?;
        ensure!(
            server.process_id().is_some()
                && server.binary().path.parent().and_then(Path::parent) == Some(launcher.as_path())
                && slot.modules.len() == 2
                && slot.main_classes.len() == if microservices { 2 } else { 1 },
            "Unexpected Spring Tools fixture, {} modules and {} Boot mains",
            slot.modules.len(),
            slot.main_classes.len()
        );
        Ok(Some(()))
    })
    .and_then(|()| {
        if std::env::var("LUMA_RELATED_PROBE").as_deref() == Ok("links") {
            super::related::preview(handle, root, output, cx)
        } else if persistence {
            super::java_orm::preview(handle, root, output, cx)
        } else if microservices {
            super::microservices::preview(handle, output, cx)
        } else if processing {
            super::annotation_processing::preview(handle, root, output, &jdt, tree, cx)
        } else if jvm {
            super::jvm::preview(handle, root, output, cx)
        } else if std::env::var_os("LUMA_SPRING_BEAN_PROBE").is_some() {
            bean_explorer(handle, root, output, cx)
        } else if std::env::var_os("LUMA_SPRING_ENDPOINT_PROBE").is_some() {
            endpoint_explorer(handle, output, cx)
        } else if std::env::var_os("LUMA_SPRING_CONFIGURATION_PROBE").is_some() {
            configuration_explorer(handle, output, cx)
        } else if dashboard {
            boot_dashboard(handle, output, cx)
        } else {
            navigate(handle, root, output, cx)
        }
    });
    let spring = cx.read(|cx| server(project.read(cx), tree, cx));
    trust.update(cx, |trust, cx| trust.restrict(store.downgrade(), paths, cx));
    cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
    cx.run_until_parked();
    if let Some(spring) = spring {
        wait_for(cx, 10, "Spring Tools shutdown", |_| {
            Ok((spring.process_id().is_none() && !spring.is_connected()).then_some(()))
        })?;
    }
    result
}

fn boot_dashboard(
    handle: WindowHandle<MultiWorkspace>,
    output: &Path,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    use debugger_ui::spring_dashboard::{self as ui, Drive};
    use project::spring::dashboard::{BootConfig, BootKey, BootState, Health};
    let workspace = handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx);
        multi.workspace().clone()
    })?;
    let capture = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.update_window(handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let mut screenshot = tempfile::NamedTempFile::new_in(output)?;
        cx.capture_screenshot(handle.into())?
            .write_to(&mut screenshot, image::ImageFormat::Png)?;
        screenshot.persist(output.join(format!("{name}.png")))?;
        println!("Captured {name}");
        Ok(())
    };
    let drive = |key: &BootKey, command: Drive, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                ui::drive(workspace, key, command, window, cx)
            })
        })??;
        cx.run_until_parked();
        Ok(())
    };
    cx.dispatch_action(handle.into(), ui::ShowBootDashboard);
    let key = wait_for(cx, 20, "Boot application", |cx| {
        Ok(ui::apps(workspace.read(cx), cx)?
            .into_iter()
            .next()
            .map(|app| app.key))
    })?;
    drive(&key, Drive::Select, cx)?;
    capture("01-application", cx)?;
    let blue = BootConfig {
        profiles: vec!["development".into()],
        port: Some(0),
        jdk: Some(selected_path("LUMA_BOOT_JDK")?),
        cwd: Some("application".into()),
        vm_args: vec!["-Xmx256m".into()],
        args: vec![
            "--server.address=127.0.0.1".into(),
            "--spring.application.name=orders".into(),
        ],
        ..Default::default()
    };
    let green = BootConfig {
        profiles: vec!["staging".into()],
        jdk: Some(selected_path("LUMA_TEST_SPRING_JDK")?),
        ..blue.clone()
    };
    drive(&key, Drive::Configure(green), cx)?;
    capture("02-configuration", cx)?;
    drive(&key, Drive::SaveAs("Orders Staging".into()), cx)?;
    let other = wait_for(cx, 8, "saved configuration", |cx| {
        ui::selected(workspace.read(cx), cx)?;
        Ok(ui::apps(workspace.read(cx), cx)?
            .into_iter()
            .find(|app| app.key.name == "Orders Staging")
            .map(|app| app.key))
    })?;
    capture("03-saved", cx)?;
    drive(&key, Drive::Configure(blue.clone()), cx)?;
    drive(&key, Drive::Run, cx)?;
    drive(&other, Drive::Run, cx)?;
    capture("04-starting", cx)?;
    let (first, second) = wait_for(cx, 55, "two live services", |cx| {
        ui::selected(workspace.read(cx), cx)?;
        let apps = ui::apps(workspace.read(cx), cx)?;
        for app in &apps {
            ensure!(
                !matches!(app.state, BootState::Failed | BootState::Exited(_)),
                "Launch failed {:?} {:?}",
                app.state,
                app.message
            );
        }
        let port = |key: &BootKey| {
            apps.iter()
                .find(|app| app.key == *key)
                .and_then(|app| app.ports.first().copied())
        };
        Ok(port(&key).zip(port(&other)))
    })?;
    ensure!(first != second, "Two services share the application port");
    drive(&other, Drive::Logs, cx)?;
    capture("05-parallel-logs", cx)?;
    let project = cx.read(|cx| workspace.read(cx).project().clone());
    let dashboard = project.update(cx, |project, cx| project.spring_dashboard(cx));
    // The visual driver has no native prompt responder. Target only the
    // verified port of the service this isolated test launched itself.
    dashboard.update(cx, |dashboard, cx| {
        dashboard.check_health(&other, second, cx)
    })?;
    wait_for(cx, 15, "Actuator", |cx| {
        let app = ui::selected(workspace.read(cx), cx)?.context("Missing selection")?;
        if app.health == Health::Checking {
            return Ok(None);
        }
        ensure!(
            app.health == Health::Available("UP".into()),
            "Actuator status {:?}",
            app.health
        );
        Ok(Some(()))
    })?;
    cx.simulate_keystrokes(handle.into(), "left");
    capture("06-health", cx)?;
    drive(&key, Drive::Stop, cx)?;
    let stopped = |key: &BootKey, cx: &VisualTestAppContext| {
        wait_for(cx, 15, "service stop", |cx| {
            Ok(ui::apps(workspace.read(cx), cx)?
                .iter()
                .any(|app| app.key == *key && app.state == BootState::Stopped)
                .then_some(()))
        })
    };
    stopped(&key, cx)?;
    let mut conflict = blue;
    conflict.port = Some(second);
    drive(&key, Drive::Configure(conflict), cx)?;
    drive(&key, Drive::Run, cx)?;
    wait_for(cx, 10, "port conflict", |cx| {
        Ok(ui::apps(workspace.read(cx), cx)?
            .iter()
            .any(|app| {
                app.key == key
                    && app.state == BootState::Failed
                    && app
                        .message
                        .as_ref()
                        .is_some_and(|message| message.contains("already in use"))
            })
            .then_some(()))
    })?;
    capture("07-port-conflict", cx)?;
    drive(&other, Drive::Stop, cx)?;
    stopped(&other, cx)?;
    drive(&other, Drive::Select, cx)?;
    capture("08-stopped", cx)
}

fn bean_explorer(
    handle: WindowHandle<MultiWorkspace>,
    root: &Path,
    output: &Path,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    use editor::actions::ShowSpringBeanGraph;
    use lsp_locations::spring::bean_explorer::{self as ui, Drive, Snapshot};
    use project::spring::graph::{
        Availability, BeanGraph, Confidence, Filter, InjectionKind, Origin,
    };
    let workspace = handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx);
        multi.workspace().clone()
    })?;
    let capture = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.update_window(handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let mut screenshot = tempfile::NamedTempFile::new_in(output)?;
        cx.capture_screenshot(handle.into())?
            .write_to(&mut screenshot, image::ImageFormat::Png)?;
        screenshot.persist(output.join(format!("{name}.png")))?;
        println!("Captured {name}");
        Ok(())
    };
    let drive = |command: Drive, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                ui::drive(workspace, command, window, cx)
            })
        })??;
        cx.run_until_parked();
        Ok(())
    };
    let ready = |cx: &VisualTestAppContext| {
        wait_for(cx, 20, "Bean dependencies", |cx| {
            ui::ready(workspace.read(cx), cx)
        })
    };
    let show = |cx: &mut VisualTestAppContext| -> Result<Snapshot> {
        cx.dispatch_action(handle.into(), ShowSpringBeanGraph);
        ready(cx)
    };
    let snapshot = show(cx)?;
    let graph = &snapshot.graph;
    let bean = |name: &str| {
        graph
            .index
            .beans
            .iter()
            .position(|bean| bean.name == name)
            .with_context(|| format!("Missing bean {name}"))
    };
    let client = bean("routeClient")?;
    let factory = bean("routeSummary")?;
    let primary = bean("primaryRoute")?;
    let developer = bean("devRoute")?;
    let enabled = bean("enabledRoute")?;
    let config = bean("beanProbe")?;
    let path = root.join(BEAN_PROBE);
    println!(
        "Spring Tools indexed {} beans, {} edges",
        graph.nodes.len(),
        graph.edges.len()
    );
    ensure!(
        graph.index.omitted == 0
            && !graph.truncated
            && graph.index.beans[client].location.path == path,
        "Incomplete Bean index"
    );
    let select = |node: usize, cx: &mut VisualTestAppContext| -> Result<Snapshot> {
        drive(Drive::Select(node), cx)?;
        let result = ready(cx)?;
        ensure!(result.selected == Some(node), "Wrong selected bean");
        Ok(result)
    };
    let neighborhood = select(bean("myService")?, cx)?;
    ensure!(
        neighborhood.incoming.len() == 1
            && neighborhood.outgoing.len() == 1
            && neighborhood
                .incoming
                .iter()
                .chain(&neighborhood.outgoing)
                .all(|&id| graph.site(id) == InjectionKind::Constructor),
        "Cross-module JDT constructor sites missing"
    );
    capture("01-neighborhood", cx)?;
    let summary = select(client, cx)?;
    ensure!(
        summary.outgoing.len() == 3 && graph.outgoing(client).len() > 6,
        "Expected paginated route candidates"
    );
    capture("02-consumer", cx)?;
    drive(Drive::Expand(true), cx)?;
    let expanded = ready(cx)?;
    ensure!(
        expanded.outgoing.len() == 6,
        "Expand should reveal 6 candidates"
    );
    capture("03-expanded", cx)?;
    let edge = *expanded
        .outgoing
        .iter()
        .find(|&&id| {
            graph.edges[id].to == Some(primary) && graph.edges[id].confidence == Confidence::Strong
        })
        .context("Primary candidate missing")?;
    ensure!(
        graph.site(edge) == InjectionKind::Constructor,
        "Expected constructor injection"
    );
    let visit = |command: Drive,
                 location: &project::spring::beans::Location,
                 text: &str,
                 name: &str,
                 cx: &mut VisualTestAppContext|
     -> Result<()> {
        drive(command, cx)?;
        wait_for(cx, 10, name, |cx| {
            Ok(selected(
                workspace.read(cx),
                &location.path,
                location.range.start,
                text,
                cx,
            ))
        })?;
        capture(name, cx)
    };
    let injection = &graph.index.beans[client].injections[graph.edges[edge].injection];
    visit(
        Drive::Injection(edge),
        &injection.location,
        "direct",
        "04-injection",
        cx,
    )?;
    ensure!(
        show(cx)?.selected == Some(client),
        "Injection did not return to its consumer"
    );
    drive(Drive::Follow(edge), cx)?;
    let reverse = ready(cx)?;
    ensure!(
        reverse.selected == Some(primary) && reverse.incoming.contains(&edge),
        "Candidate lost its reverse edge"
    );
    capture("05-reverse", cx)?;
    visit(
        Drive::Definition,
        &graph.index.beans[primary].location,
        "PrimaryRoute",
        "06-definition",
        cx,
    )?;
    ensure!(
        show(cx)?.selected == Some(primary),
        "Definition did not select its Bean"
    );
    let provider = select(factory, cx)?;
    ensure!(
        provider.graph.nodes[factory].configuration == Some(config),
        "Missing configuration owner"
    );
    capture("07-factory", cx)?;
    visit(
        Drive::Configuration,
        &graph.index.beans[config].location,
        "BeanProbe",
        "08-configuration",
        cx,
    )?;
    let source_editor = cx
        .read(|cx| workspace.read(cx).active_item_as::<Editor>(cx))
        .context("No source editor")?;
    cx.update_window(handle.into(), |_, window, cx| {
        source_editor.update(cx, |editor, cx| {
            let caret = Point::new(34, 25);
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::center()),
                window,
                cx,
                |selections| selections.select_ranges([caret..caret]),
            );
        });
        window.focus(&source_editor.focus_handle(cx), cx);
    })?;
    ensure!(
        show(cx)?.selected == Some(factory),
        "Java factory method did not select its named Bean"
    );
    println!("Resolved buildSummary method to routeSummary by JDT range");
    select(enabled, cx)?;
    drive(Drive::Apply("dev".into(), "probe.enabled=true".into()), cx)?;
    let active = ready(cx)?;
    ensure!(
        active.graph.nodes[developer].availability == Availability::Included
            && active.graph.nodes[enabled].availability == Availability::Included,
        "Expected dev and property candidates"
    );
    capture("09-enabled", cx)?;
    drive(Drive::Apply("dev".into(), "!probe.enabled".into()), cx)?;
    ensure!(
        ready(cx)?
            .graph
            .nodes
            .get(enabled)
            .is_some_and(|node| node.availability == Availability::Excluded),
        "Explicit absence must honor matchIfMissing"
    );
    capture("09-absent", cx)?;
    drive(Drive::Apply("dev".into(), String::new()), cx)?;
    ensure!(
        ready(cx)?
            .graph
            .nodes
            .get(enabled)
            .is_some_and(|node| node.availability == Availability::Unknown),
        "An unprovided property remains unknown"
    );
    capture("09-unknown", cx)?;
    drive(
        Drive::Apply("prod".into(), "probe.enabled=false".into()),
        cx,
    )?;
    let inactive = ready(cx)?;
    ensure!(
        inactive.graph.nodes[developer].availability == Availability::Excluded
            && inactive.graph.nodes[enabled].availability == Availability::Excluded,
        "Stale conditional candidates"
    );
    capture("10-excluded", cx)?;
    select(bean("ambiguousClient")?, cx)?;
    capture("11-ambiguous", cx)?;
    let product = select(bean("dynamicFactory")?, cx)?;
    ensure!(
        product.graph.nodes[bean("dynamicFactory")?].origin == Origin::FactoryBean,
        "FactoryBean not distinguished"
    );
    capture("12-unknown", cx)?;
    drive(Drive::Filter(Filter::Cycles), cx)?;
    let cycle = ready(cx)?;
    ensure!(
        cycle.matches == 2 && cycle.graph.cycles.len() == 1,
        "Expected exactly one pair of mutually injected Beans"
    );
    capture("13-cycle", cx)?;
    drive(Drive::Search("no-such-bean".into()), cx)?;
    ensure!(ready(cx)?.matches == 0, "Expected empty search");
    capture("14-empty", cx)?;

    let begin = Instant::now();
    let fixture = BeanGraph::synthetic(20_000);
    let construction = begin.elapsed();
    let measure =
        |command: Drive, cx: &mut VisualTestAppContext| -> Result<(Snapshot, Duration, Duration)> {
            let start = Instant::now();
            drive(command, cx)?;
            let state = ready(cx)?;
            let action = start.elapsed();
            let render = Instant::now();
            cx.update_window(handle.into(), |_, window, _| window.refresh())?;
            cx.run_until_parked();
            let pixels = cx.capture_screenshot(handle.into())?;
            ensure!(pixels.width() > 0, "Missing graph pixels");
            Ok((state, action, render.elapsed()))
        };
    let (large, open, frame) = measure(Drive::Synthetic(fixture.clone()), cx)?;
    ensure!(
        large.matches == 20_000 && large.selected == Some(0) && large.outgoing.len() == 3,
        "Unexpected large graph selection"
    );
    capture("15-large", cx)?;
    let (expanded, expand, expand_frame) = measure(Drive::Expand(true), cx)?;
    ensure!(expanded.outgoing.len() == 6, "Expected a bounded page");
    capture("16-large-expanded", cx)?;
    let edge = *expanded
        .outgoing
        .last()
        .context("Missing large graph edge")?;
    let (followed, follow, follow_frame) = measure(Drive::Follow(edge), cx)?;
    ensure!(
        followed.selected == fixture.edges[edge].to,
        "Large graph edge lost target"
    );
    let (found, search, search_frame) = measure(Drive::Search("bean12345".into()), cx)?;
    ensure!(
        found.matches == 1 && found.selected == Some(12345),
        "Large graph search returned wrong bean"
    );
    capture("17-large-search", cx)?;
    let metrics = serde_json::json!({
        "beans":fixture.nodes.len(),"edges":fixture.edges.len(),"cycles":fixture.cycles.len(),
        "construction_us":construction.as_micros(),
        "actions_us":{"open":open.as_micros(),"expand":expand.as_micros(),"follow":follow.as_micros(),"search":search.as_micros()},
        "refresh_and_readback_us":{"open":frame.as_micros(),"expand":expand_frame.as_micros(),"follow":follow_frame.as_micros(),"search":search_frame.as_micros()}
    });
    fs::write(
        output.join("performance.json"),
        serde_json::to_vec_pretty(&metrics)?,
    )?;
    println!("Large graph {metrics}");
    Ok(())
}

fn endpoint_explorer(
    handle: WindowHandle<MultiWorkspace>,
    output: &Path,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    use editor::actions::ShowSpringEndpoints;
    use lsp_locations::spring::endpoint_explorer::{self as ui, Drive, Snapshot};
    use project::spring::endpoints::{EndpointIndex, Filter, Origin};

    let workspace = handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx);
        multi.workspace().clone()
    })?;
    let drive = |command: Drive, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                ui::drive(workspace, command, window, cx)
            })
        })??;
        cx.run_until_parked();
        Ok(())
    };
    let ready = |cx: &VisualTestAppContext| {
        wait_for(cx, 35, "REST mappings", |cx| {
            ui::ready(workspace.read(cx), cx)
        })
    };
    let change = |command, cx: &mut VisualTestAppContext| -> Result<Snapshot> {
        drive(command, cx)?;
        ready(cx)
    };
    let show = |cx: &mut VisualTestAppContext| {
        cx.dispatch_action(handle.into(), ShowSpringEndpoints);
        ready(cx)
    };
    let capture = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.update_window(handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let mut screenshot = tempfile::NamedTempFile::new_in(output)?;
        cx.capture_screenshot(handle.into())?
            .write_to(&mut screenshot, image::ImageFormat::Png)?;
        screenshot.persist(output.join(format!("{name}.png")))?;
        println!("Captured {name}");
        Ok(())
    };
    let first = show(cx)?;
    let index = &first.index;
    println!(
        "Spring endpoint index: {} rows, omitted {}, limited {}",
        first.matches, index.omitted, index.limited
    );
    ensure!(
        first.matches == 28 && index.omitted == 0 && !index.limited,
        "Incomplete REST endpoint model"
    );
    let find = |method: &str, path: &str| {
        index
            .endpoints
            .iter()
            .position(|row| row.method == method && row.path == path)
            .context("Required route missing")
    };
    let get = find("details", "/api/items/{id}/summary")?;
    let detail = change(Drive::Select(get), cx)?;
    ensure!(
        detail.selected == Some(get) && index.endpoints[get].parameters.len() == 2,
        "Missing path and query parameters"
    );
    capture("01-explorer", cx)?;
    let typed = change(
        Drive::Search("ItemController /v2/items/42/summary".into()),
        cx,
    )?;
    ensure!(
        typed.matches == 2
            && typed
                .visible
                .iter()
                .all(|&id| index.endpoints[id].conflicts.is_empty()),
        "Parameterized routes confused"
    );
    capture("02-url", cx)?;
    change(Drive::Search("ItemController".into()), cx)?;
    let filtered = change(Drive::Method(Some("PATCH".into())), cx)?;
    ensure!(filtered.matches == 2, "Expected both PATCH URLs");
    change(Drive::Select(find("update", "/api/items/{id}")?), cx)?;
    capture("03-method", cx)?;
    change(Drive::Method(None), cx)?;
    change(Drive::Search(String::new()), cx)?;
    let conflicts = change(Drive::Filter(Filter::Conflicts), cx)?;
    ensure!(conflicts.matches == 2, "Expected the duplicate pair only");
    let download = find("download", "/reports/download")?;
    change(Drive::Select(download), cx)?;
    capture("04-conflicts", cx)?;
    let duplicate = find("duplicate", "/reports/download")?;
    ensure!(
        change(Drive::Follow(duplicate), cx)?.selected == Some(duplicate),
        "Conflict link missed its target"
    );
    capture("05-follow", cx)?;
    change(Drive::Filter(Filter::All), cx)?;
    let composed = find("lookup", "/v2/items/lookup")?;
    ensure!(
        index.endpoints[composed].origin == Origin::Composed,
        "Missing composed mapping"
    );
    change(Drive::Select(composed), cx)?;
    capture("06-composed", cx)?;
    let inherited = change(Drive::Filter(Filter::Inherited), cx)?;
    ensure!(
        inherited.matches == 2,
        "Inherited path alternatives missing"
    );
    let history = find("history", "/api/items/history/{id}")?;
    let alternate = find("history", "/v2/items/history/{id}")?;
    change(Drive::Select(history), cx)?;
    ensure!(
        change(Drive::Follow(alternate), cx)?.selected == Some(alternate),
        "Alternate link missed its handler"
    );
    capture("07-inherited", cx)?;
    let endpoint = &index.endpoints[history];
    let visit = |command: Drive,
                 location: &project::spring::beans::Location,
                 symbol: &str,
                 name: &str,
                 cx: &mut VisualTestAppContext|
     -> Result<()> {
        drive(command, cx)?;
        wait_for(cx, 10, name, |cx| {
            Ok(selected(
                workspace.read(cx),
                &location.path,
                location.range.start,
                symbol,
                cx,
            ))
        })?;
        capture(name, cx)?;
        let from_source = show(cx)?;
        ensure!(
            from_source
                .selected
                .is_some_and(|id| index.endpoints[id].method == "history"),
            "Source lost the handler"
        );
        Ok(())
    };
    visit(
        Drive::Definition,
        &endpoint.location,
        "history",
        "08-handler",
        cx,
    )?;
    capture("09-reverse", cx)?;
    visit(
        Drive::Mapping,
        &endpoint.mapping,
        r#"@RequestMapping(path = "/history/{id}", method = {RequestMethod.GET, RequestMethod.HEAD})"#,
        "10-contract",
        cx,
    )?;
    capture("11-interface", cx)?;
    let missing = change(Drive::Search("/runtime/only".into()), cx)?;
    ensure!(missing.matches == 0, "Unregistered dynamic path included");
    capture("12-empty", cx)?;
    let begin = Instant::now();
    let synthetic = EndpointIndex::synthetic(20_000);
    let construction = begin.elapsed();
    let open = Instant::now();
    ensure!(
        change(Drive::Synthetic(synthetic), cx)?.matches == 20000,
        "Incomplete large route set"
    );
    let open = open.elapsed();
    capture("13-large", cx)?;
    let search = Instant::now();
    let results = change(Drive::Search("/api/items/12345".into()), cx)?;
    ensure!(
        results.matches == 1
            && results
                .selected
                .and_then(|id| results.index.endpoints.get(id))
                .is_some_and(|row| row.method == "item12345"
                    && row.path == "/api/items/12345"
                    && row.methods == ["POST"]),
        "Large search returned wrong handler"
    );
    let search = search.elapsed();
    let frame = Instant::now();
    cx.update_window(handle.into(), |_, window, _| window.refresh())?;
    cx.run_until_parked();
    ensure!(
        cx.capture_screenshot(handle.into())?.width() > 0,
        "Missing REST pixels"
    );
    let frame = frame.elapsed();
    capture("14-search", cx)?;
    let metrics = serde_json::json!({"rows":20000,"construction_us":construction.as_micros(),"open_us":open.as_micros(),"search_us":search.as_micros(),"refresh_and_readback_us":frame.as_micros()});
    fs::write(
        output.join("performance.json"),
        serde_json::to_vec_pretty(&metrics)?,
    )?;
    println!("REST search {metrics}");
    Ok(())
}

fn configuration_explorer(
    handle: WindowHandle<MultiWorkspace>,
    output: &Path,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    use editor::actions::ShowSpringConfiguration;
    use lsp_locations::spring::configuration_explorer::Filter;
    use lsp_locations::spring::configuration_explorer::{self as ui, Drive, Snapshot};
    use project::spring::configuration::{BindingKind, ConfigurationIndex, Setting};

    let workspace = handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx);
        multi.workspace().clone()
    })?;
    let drive = |command: Drive, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                ui::drive(workspace, command, window, cx)
            })
        })??;
        cx.run_until_parked();
        Ok(())
    };
    let ready = |cx: &VisualTestAppContext| {
        wait_for(cx, 35, "Spring configuration", |cx| {
            ui::ready(workspace.read(cx), cx)
        })
    };
    let change = |command, cx: &mut VisualTestAppContext| -> Result<Snapshot> {
        drive(command, cx)?;
        ready(cx)
    };
    let show = |cx: &mut VisualTestAppContext| {
        cx.dispatch_action(handle.into(), ShowSpringConfiguration);
        ready(cx)
    };
    let capture = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.update_window(handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let mut screenshot = tempfile::NamedTempFile::new_in(output)?;
        cx.capture_screenshot(handle.into())?
            .write_to(&mut screenshot, image::ImageFormat::Png)?;
        screenshot.persist(output.join(format!("{name}.png")))?;
        println!("Captured {name}");
        Ok(())
    };

    let first = show(cx)?;
    let app = "multi-module-application-complete";
    println!(
        "Spring configuration: {} keys in {} modules, omitted {}, limited {}",
        first.settings.len(),
        first.index.modules.len(),
        first.index.omitted,
        first.index.limited
    );
    ensure!(
        !first.index.limited && first.index.modules.len() == 2,
        "Missing Spring configuration"
    );
    if first.module != app {
        change(Drive::Module(app.into()), cx)?;
    }
    fn selected_setting(s: &Snapshot) -> Result<&Setting> {
        s.selected
            .and_then(|id| s.settings.get(id))
            .context("Missing selected key")
    }
    let display = "demo.client.display-name";
    let select = |key: &str, cx: &mut VisualTestAppContext| change(Drive::Select(key.into()), cx);
    let port = select("server.port", cx)?;
    ensure!(
        selected_setting(&port)?.default_value.as_deref() == Some("8080"),
        "Missing standard metadata"
    );
    capture("01-metadata", cx)?;
    change(
        Drive::Compare("dev".into(), "prod".into(), String::new()),
        cx,
    )?;
    change(Drive::Filter(Filter::Changed), cx)?;
    let compared = select(display, cx)?;
    let item = selected_setting(&compared)?;
    ensure!(
        item.changed
            && item
                .before
                .first()
                .is_some_and(|s| s.name == "application-dev.yaml")
            && item
                .after
                .first()
                .is_some_and(|s| s.name == "application-prod.properties"),
        "Incorrect profile comparison"
    );
    capture("02-differences", cx)?;
    change(
        Drive::Compare(
            "dev".into(),
            "prod,dev".into(),
            "DEMO_CLIENT_DISPLAYNAME".into(),
        ),
        cx,
    )?;
    let environment = select(display, cx)?;
    ensure!(
        selected_setting(&environment)?
            .after
            .first()
            .is_some_and(|s| s.location.is_none() && s.name == "DEMO_CLIENT_DISPLAYNAME"),
        "Environment layer missing"
    );
    capture("03-environment", cx)?;
    change(Drive::Filter(Filter::All), cx)?;
    change(Drive::Compare("".into(), "dev".into(), String::new()), cx)?;
    let hosts = select("demo.client.hosts[1]", cx)?;
    ensure!(
        selected_setting(&hosts)?.after.is_empty(),
        "List tail survived a Profile replacement"
    );
    capture("04-list", cx)?;
    change(Drive::Search("transport".into()), cx)?;
    let nested = select("demo.client.transport.port", cx)?;
    ensure!(
        selected_setting(&nested)?
            .after
            .first()
            .is_some_and(|s| s.document == 2),
        "Wrong YAML document"
    );
    capture("05-nested", cx)?;
    change(Drive::Search(String::new()), cx)?;
    let custom = select("demo.client.banner", cx)?;
    ensure!(
        selected_setting(&custom)?
            .bindings
            .iter()
            .any(|b| b.kind == BindingKind::PropertySource),
        "Missing property source"
    );
    capture("06-property-source", cx)?;
    change(Drive::Filter(Filter::Deprecated), cx)?;
    let deprecated = select("server.use-forward-headers", cx)?;
    ensure!(
        selected_setting(&deprecated)?.replacement.as_deref()
            == Some("server.forward-headers-strategy"),
        "Missing replacement"
    );
    capture("07-deprecated", cx)?;
    change(Drive::Filter(Filter::All), cx)?;
    let display_row = select(display, cx)?;
    let item = selected_setting(&display_row)?;
    let field = item
        .bindings
        .iter()
        .position(|b| b.kind == BindingKind::Field)
        .context("Missing bound field")?;
    let visit = |command,
                 location: &project::spring::beans::Location,
                 token: &str,
                 name: &str,
                 cx: &mut VisualTestAppContext|
     -> Result<Snapshot> {
        drive(command, cx)?;
        wait_for(cx, 12, name, |cx| {
            Ok(selected(
                workspace.read(cx),
                &location.path,
                location.range.start,
                token,
                cx,
            ))
        })?;
        capture(name, cx)?;
        let from_source = show(cx)?;
        ensure!(
            selected_setting(&from_source)?.key == display,
            "Lost key during reverse navigation"
        );
        Ok(from_source)
    };
    let from_field = visit(
        Drive::Binding(field),
        &item.bindings[field].location,
        "displayName",
        "08-java",
        cx,
    )?;
    capture("09-reverse", cx)?;
    let source = selected_setting(&from_field)?
        .before
        .iter()
        .position(|s| s.name == "application.yml")
        .context("Missing YAML")?;
    let location = selected_setting(&from_field)?
        .before
        .get(source)
        .and_then(|s| s.location.as_ref())
        .context("Missing YAML site")?;
    visit(
        Drive::Source(false, source),
        location,
        "displayName",
        "10-yaml",
        cx,
    )?;
    capture("11-from-yaml", cx)?;
    let none = change(Drive::Search("absent-key-example".into()), cx)?;
    ensure!(none.matches == 0, "Unexpected property match");
    capture("12-empty", cx)?;
    let begin = Instant::now();
    let large = ConfigurationIndex::synthetic(10_000);
    let construction = begin.elapsed();
    let open = Instant::now();
    let list = change(Drive::Synthetic(large), cx)?;
    ensure!(list.matches == 10000, "Large view omitted keys");
    let open = open.elapsed();
    let compare = Instant::now();
    change(
        Drive::Compare(String::new(), "dev".into(), String::new()),
        cx,
    )?;
    let diff = change(Drive::Filter(Filter::Changed), cx)?;
    ensure!(diff.matches == 5000, "Incorrect large difference count");
    let compare = compare.elapsed();
    capture("13-large", cx)?;
    let search = Instant::now();
    let result = change(Drive::Search("sample.item-9876".into()), cx)?;
    ensure!(
        result.matches == 1 && selected_setting(&result)?.key == "sample.item-9876",
        "Large search lost target"
    );
    let search = search.elapsed();
    let frame = Instant::now();
    cx.update_window(handle.into(), |_, window, _| window.refresh())?;
    cx.run_until_parked();
    ensure!(
        cx.capture_screenshot(handle.into())?.width() > 0,
        "Missing pixels"
    );
    let frame = frame.elapsed();
    capture("14-search", cx)?;
    let metrics = serde_json::json!({"keys":10000,"diff":5000,"construction_us":construction.as_micros(),"open_us":open.as_micros(),"compare_filter_us":compare.as_micros(),"search_us":search.as_micros(),"refresh_and_readback_us":frame.as_micros()});
    fs::write(
        output.join("performance.json"),
        serde_json::to_vec_pretty(&metrics)?,
    )?;
    println!("Spring configuration timings {metrics}");
    Ok(())
}
