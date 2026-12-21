use super::*;
use fs::{FakeFs, Fs as _};
use gpui::{KeyUpEvent, Keystroke, TestAppContext};
use serde_json::json;

async fn project(cx: &mut TestAppContext) -> (Entity<Project>, Arc<FakeFs>) {
    cx.update(|cx| {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        menu::init();
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project", json!({"api": {"Main.java": ""}}))
        .await;
    fs.insert_tree("/tools", json!({"App.java": ""})).await;
    let project = Project::test(fs.clone(), ["/project".as_ref(), "/tools".as_ref()], cx).await;
    (project, fs)
}

#[gpui::test]
async fn opening_and_navigating_the_manager_is_read_only(cx: &mut TestAppContext) {
    let (project, fs) = project(cx).await;
    let (manager, cx) = cx.add_window_view(|window, cx| {
        window.activate_window();
        JdkManager::new(project, window, cx)
    });
    cx.simulate_resize(gpui::size(px(410.), px(520.)));
    cx.update(|window, cx| window.focus(&manager.focus_handle(cx), cx));
    cx.simulate_keystrokes("tab tab enter");
    cx.simulate_event(KeyUpEvent {
        keystroke: Keystroke::parse("enter").expect("valid key"),
    });
    manager.read_with(cx, |manager, _| {
        assert!(manager.page == Page::Project);
        assert!(
            manager.scroll.max_offset().y > px(0.),
            "project rows should overflow the viewport: {:?}",
            manager.scroll
        );
        assert!(manager.inventory.is_some());
        assert!(
            manager
                .excluded_roots
                .iter()
                .any(|path| path.ends_with("project"))
        );
        assert!(
            manager
                .excluded_roots
                .iter()
                .any(|path| path.ends_with("tools"))
        );
    });
    cx.simulate_keystrokes("tab enter");
    cx.simulate_event(KeyUpEvent {
        keystroke: Keystroke::parse("enter").expect("valid key"),
    });
    manager.read_with(cx, |manager, _| {
        assert!(manager.page == Page::Download);
        assert!(manager.transfer.is_none() && manager.release.is_none());
        assert!(!manager.saving);
    });
    assert!(!fs.is_file(paths::settings_file()).await);
}

#[gpui::test]
async fn tab_reveals_service_controls_in_narrow_windows(cx: &mut TestAppContext) {
    let (project, _) = project(cx).await;
    let (manager, cx) = cx.add_window_view(|window, cx| {
        // GPUI omits the focus path for inactive test windows.
        window.activate_window();
        let mut manager = JdkManager::new(project, window, cx);
        manager.page = Page::Project;
        manager
    });
    cx.simulate_accessibility_activation();
    cx.simulate_resize(gpui::size(px(410.), px(520.)));
    cx.update(|window, cx| window.focus(&manager.focus_handle(cx), cx));
    cx.simulate_keystrokes("tab tab tab tab tab tab tab tab tab tab tab");
    cx.run_until_parked();
    cx.update(|window, cx| {
        let focus = manager.focus_handle(cx);
        assert!(window.is_window_active());
        assert!(focus.contains_focused(window, cx));
        assert!(!focus.is_focused(window));
        let tree: serde_json::Value = serde_json::from_str(
            &window
                .debug_a11y_tree_json()
                .expect("active accessibility tree"),
        )
        .expect("accessibility JSON");
        let focused = tree["gpui_focus"].as_str().expect("focused control");
        assert_eq!(
            tree["nodes"][focused]["aria"]["label"],
            role_name(JdkRole::Jdtls, false)
        );
    });
    manager.read_with(cx, |manager, _| {
        assert!(
            manager.scroll.offset().y < px(0.),
            "Tab should reveal the service controls: {:?}",
            manager.scroll
        );
    });
    #[cfg(debug_assertions)]
    {
        let viewport = manager.read_with(cx, |manager, _| manager.scroll.bounds());
        let service = cx
            .debug_bounds("jdk-binding-jdtls")
            .expect("JDT LS control");
        assert!(
            service.top() >= viewport.top() && service.bottom() <= viewport.bottom(),
            "JDT LS {service:?} should be visible in {viewport:?}, scroll {:?}",
            manager.read_with(cx, |manager, _| manager.scroll.clone())
        );
    }
    cx.simulate_keystrokes("tab tab");
    cx.run_until_parked();
    cx.update(|window, _| {
        let tree: serde_json::Value = serde_json::from_str(
            &window
                .debug_a11y_tree_json()
                .expect("active accessibility tree"),
        )
        .expect("accessibility JSON");
        let focused = tree["gpui_focus"].as_str().expect("focused Gradle JVM");
        assert_eq!(
            tree["nodes"][focused]["aria"]["label"],
            role_name(JdkRole::Gradle, false)
        );
    });
    #[cfg(debug_assertions)]
    {
        let viewport = manager.read_with(cx, |manager, _| manager.scroll.bounds());
        let gradle = cx
            .debug_bounds("jdk-binding-gradle")
            .expect("Gradle JVM control");
        assert!(gradle.top() >= viewport.top() && gradle.bottom() <= viewport.bottom());
    }
}

#[gpui::test]
async fn gradle_jvm_is_saved_independently(cx: &mut TestAppContext) {
    let (project, fs) = project(cx).await;
    fs.insert_tree(paths::config_dir(), json!({"settings.json": "{}"}))
        .await;
    let (manager, cx) = cx.add_window_view(|window, cx| JdkManager::new(project, window, cx));
    let root = std::env::temp_dir().join("gradle-tools");
    let scope = Scope {
        root: root.clone(),
        module: None,
        run: None,
    };
    let sdk = std::env::temp_dir().join("project-17");
    let launcher = std::env::temp_dir().join("gradle-21");
    for (role, home) in [(JdkRole::Project, &sdk), (JdkRole::Gradle, &launcher)] {
        manager.update(cx, |manager, cx| {
            manager.assign(Some((scope.clone(), role)), Some(home.clone()), cx)
        });
        cx.run_until_parked();
    }
    manager.read_with(cx, |_, cx| {
        let config = jdk_settings(cx);
        let resolve = |role| resolve_jdk(&config, &root, None, role, None).home;
        assert_eq!(resolve(JdkRole::Gradle), Some(launcher));
        assert_eq!(resolve(JdkRole::Project), Some(sdk));
        assert_eq!(resolve(JdkRole::MavenRunner), None);
    });
}

#[gpui::test]
async fn launcher_changes_report_restart_after_success(cx: &mut TestAppContext) {
    let (project, fs) = project(cx).await;
    fs.insert_tree(paths::config_dir(), json!({"settings.json": "{}"}))
        .await;
    let (manager, cx) = cx.add_window_view(|window, cx| JdkManager::new(project, window, cx));
    let root = std::env::temp_dir().join("launcher-project");
    for (role, version, service) in [
        (JdkRole::Jdtls, 25, "JDT LS"),
        (JdkRole::Spring, 21, "Spring Tools"),
    ] {
        let home = std::env::temp_dir().join(format!("test-jdk-{version}"));
        manager.update(cx, |manager, cx| {
            let scope = Scope {
                root: root.clone(),
                module: None,
                run: None,
            };
            manager.assign(Some((scope, role)), Some(home.clone()), cx);
            assert!(manager.saving && manager.status.is_none());
        });
        cx.run_until_parked();
        manager.read_with(cx, |manager, cx| {
            assert_eq!(
                resolve_jdk(&jdk_settings(cx), &root, None, role, None).home,
                Some(home)
            );
            assert!(
                manager
                    .status
                    .as_ref()
                    .is_some_and(|(text, _)| text.contains(service))
            );
        });
    }
}

#[gpui::test]
async fn settings_changes_preserve_other_edits_and_report_io_errors(cx: &mut TestAppContext) {
    let (project, fs) = project(cx).await;
    let (manager, cx) = cx.add_window_view(|window, cx| JdkManager::new(project, window, cx));
    let home = std::env::temp_dir().join("jdk-manager-missing-home");
    fs.insert_tree(
        paths::config_dir(),
        json!({"settings.json": r#"{"buffer_font_size": 16}"#}),
    )
    .await;
    manager.update(cx, |manager, cx| {
        let home = home.clone();
        manager.assign(None, Some(home), cx);
    });
    cx.run_until_parked();
    manager.read_with(cx, |manager, cx| {
        assert_eq!(
            manager.settings.default.as_deref().map(Path::new),
            Some(home.as_path())
        );
        assert_eq!(manager.settings, jdk_settings(cx));
        assert!(!manager.saving);
        assert!(manager.status.is_none());
    });
    let saved = fs
        .load(paths::settings_file())
        .await
        .expect("saved settings");
    assert!(saved.contains("buffer_font_size") && saved.contains("jdk-manager-missing-home"));
    manager.update(cx, |manager, cx| {
        let home = home.clone();
        manager.save(cx, None, move |settings| settings.remove(&home));
    });
    cx.run_until_parked();
    manager.read_with(cx, |manager, _| {
        assert!(matches!(manager.status, Some((_, Color::Error))));
        assert_eq!(
            manager.settings.default.as_deref().map(Path::new),
            Some(home.as_path())
        );
    });
    fs.insert_file(paths::settings_file(), vec![0xff]).await;
    manager.update(cx, |manager, cx| manager.assign(None, None, cx));
    cx.run_until_parked();
    manager.read_with(cx, |manager, cx| {
        assert!(matches!(manager.status, Some((_, Color::Error))));
        assert!(!manager.saving);
        assert_eq!(manager.settings, jdk_settings(cx));
        assert_eq!(
            manager.settings.default.as_deref().map(Path::new),
            Some(home.as_path())
        );
    });
    assert_eq!(
        fs.load_bytes(paths::settings_file())
            .await
            .expect("unchanged file"),
        vec![0xff]
    );
}

#[test]
fn relative_modules_and_named_runs_reset_independently() -> Result<()> {
    let root = std::env::temp_dir().join("java-project");
    for input in ["", " ", ".", "../api", "api/../core"] {
        assert!(module_path(&root, input).is_err());
    }
    assert!(module_path(&root, &root.to_string_lossy()).is_err());
    let module = module_path(&root, "  services/api  ")?;
    let sdk = std::env::temp_dir().join("jdk21");
    let run_jdk = std::env::temp_dir().join("jdk25");
    let mut settings = JdkSettingsContent::default();
    let module_scope = Scope {
        root: root.clone(),
        module: Some(module.clone()),
        run: None,
    };
    let run_scope = Scope {
        root: root.clone(),
        module: None,
        run: Some("Run API".to_owned()),
    };
    module_scope.assign(&mut settings, JdkRole::Module, Some(&sdk))?;
    run_scope.assign(&mut settings, JdkRole::Run, Some(&run_jdk))?;
    assert_eq!(
        resolve_jdk(&settings, &root, Some(&module), JdkRole::Module, None).home,
        Some(sdk)
    );
    module_scope.assign(&mut settings, JdkRole::Module, None)?;
    assert_eq!(
        resolve_jdk(&settings, &root, Some(&module), JdkRole::Module, None).home,
        None
    );
    assert_eq!(
        resolve_jdk(&settings, &root, None, JdkRole::Run, Some("Run API")).home,
        Some(run_jdk)
    );
    run_scope.assign(&mut settings, JdkRole::Run, None)?;
    assert!(settings.projects.is_none());
    Ok(())
}

#[test]
fn incompatibility_feedback_includes_the_selected_and_required_versions() {
    let mut jdk = JdkInstallation {
        home: std::env::temp_dir().join("fixture-jdk"),
        major: 17,
        version: "17.0.10".to_string(),
        vendor: "Fixture".to_string(),
        architecture: std::env::consts::ARCH.to_string(),
        source: JdkSource::Manual,
        os: None,
    };
    for (role, level, required) in [
        (JdkRole::Compiler, Some(21), "21"),
        (JdkRole::Spring, None, "21"),
        (JdkRole::Jdtls, None, "25"),
    ] {
        let message = conflict_message(&jdk, role, level).expect("incompatible JDK");
        assert!(message.contains(required) && message.contains("17"));
        assert!(!message.contains('{'));
    }
    assert!(conflict_message(&jdk, JdkRole::MavenRunner, Some(21)).is_none());
    jdk.major = 21;
    assert!(conflict_message(&jdk, JdkRole::Spring, None).is_none());
    jdk.major = 25;
    assert!(conflict_message(&jdk, JdkRole::Jdtls, None).is_none());
}
