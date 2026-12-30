use super::*;
use gpui::TestAppContext;
use project::{
    FakeFs, Project,
    maven::{MavenPlugin, MavenProfile},
};
use std::time::Duration;
use workspace::MultiWorkspace;

pub(super) fn dependency(name: &str) -> MavenDependency {
    MavenDependency {
        coordinate: format!("org.example:{name}:1"),
        scope: "compile".into(),
        optional: false,
        exclusions: Vec::new(),
        declaration: None,
        declaration_line: None,
        origin: None,
        origin_line: None,
        children: Vec::new(),
    }
}

pub(super) fn module() -> MavenModule {
    let mut managed = dependency("api");
    managed.origin = Some("org.example:bom:2".into());
    let mut direct = dependency("api");
    direct.exclusions.push("org.example:excluded".into());
    direct.scope = "test".into();
    direct.optional = true;
    let mut transitive = dependency("library");
    transitive.children.push(dependency("nested"));
    let mut tree = dependency("api");
    tree.children.push(transitive);
    MavenModule {
        group_id: "org.example".into(),
        artifact_id: "app".into(),
        version: "1".into(),
        packaging: "pom".into(),
        parent: Some("org.example:parent:1".into()),
        modules: vec!["core".into()],
        repositories: vec!["central".into()],
        managed: vec![managed],
        dependencies: vec![direct],
        tree: vec![tree],
        plugins: vec![MavenPlugin {
            coordinate: "org.example:foo-maven-plugin:3".into(),
            goals: vec!["check".into()],
        }],
        annotation_processing: Vec::new(),
        source_directory: None,
        test_source_directory: None,
        test_output_directory: None,
        resources: Vec::new(),
        test_resources: Vec::new(),
        output_directory: None,
    }
}

#[test]
fn collapsing_one_project_keeps_its_siblings_and_their_modules_visible() {
    let model = MavenModel {
        modules: vec![module()],
        graph: None,
        profiles: Vec::new(),
    };
    let mut rows = Vec::new();
    ProjectRow::append_project(&mut rows, Path::new("first"), Some(&model), 1, None, true);
    ProjectRow::append_project(&mut rows, Path::new("second"), Some(&model), 2, None, false);
    ProjectRow::append_project(&mut rows, Path::new("discovered"), None, 0, None, false);
    assert_eq!(
        rows.iter()
            .map(|row| row.label.as_str())
            .collect::<Vec<_>>(),
        ["first", "second", "app", "discovered"]
    );
    let child = rows
        .iter()
        .find(|row| row.module.is_some())
        .expect("expanded module");
    assert_eq!(child.module.as_deref(), Some("org.example:app"));
    assert_eq!(child.directory, Path::new("second"));
}

#[test]
fn dependency_disclosure_preserves_management_exclusions_and_sibling_groups() {
    let module = module();
    let mut rows = Rows::build(View::Dependencies, None, Some(&module));
    let visible = |rows: &Rows, value: &str| {
        rows.visible.iter().any(|index| {
            rows.items
                .get(*index)
                .is_some_and(|row| row.label == value || row.detail == value)
        })
    };
    assert!(visible(&rows, "org.example:library:1"));
    assert!(!visible(&rows, "org.example:nested:1"));
    assert!(
        rows.items
            .iter()
            .any(|row| row.detail == format!("test · {}", ui::t("Optional")))
    );
    rows.collapsed.clear();
    rows.update_visible();
    assert!(visible(&rows, "org.example:nested:1"));
    rows.collapsed.insert(0);
    rows.update_visible();
    assert!(!visible(&rows, "org.example:library:1"));
    assert!(visible(&rows, "org.example:bom:2"));
    assert!(visible(&rows, "org.example:excluded"));
}

#[test]
fn effective_model_distinguishes_parent_and_aggregation_and_scopes_plugin_goals() {
    let module = module();
    assert_eq!(module_id(&module), "org.example:app");
    let pom = Rows::build(View::EffectivePom, None, Some(&module));
    assert!(
        pom.items
            .iter()
            .any(|row| row.detail == "org.example:app:1")
    );
    assert!(
        pom.items
            .iter()
            .any(|row| row.detail == "org.example:parent:1" && row.depth == 0)
    );
    assert!(
        pom.items
            .iter()
            .any(|row| row.label == "core" && row.depth == 1)
    );
    let plugins = Rows::build(View::Plugins, None, Some(&module));
    assert!(plugins.items.iter().any(|row| row.action == RowAction::Goal("org.example:foo-maven-plugin:3:check".into())));
}

#[test]
fn profiles_keep_per_module_activation_and_source() {
    let model = MavenModel {
        modules: Vec::new(),
        graph: None,
        profiles: ["org.example:a:1", "org.example:b:1"]
            .into_iter()
            .map(|module| MavenProfile {
                id: "local".into(),
                active: module == "org.example:a:1",
                source: "pom".into(),
                module: Some(module.into()),
            })
            .collect(),
    };
    let rows = Rows::build(View::Profiles, Some(&model), None);
    assert_eq!(rows.visible.len(), 2);
    assert!(
        rows.items
            .iter()
            .any(|row| row.action == RowAction::Profile("local".into(), true)
                && row.detail.contains("org.example:a:1"))
    );
    assert!(rows.items.iter().any(
        |row| row.action == RowAction::Profile("local".into(), false)
            && row.detail.contains("org.example:b:1")
    ));
}

#[gpui::test]
async fn non_maven_workspace_has_no_maven_status_icon(cx: &mut TestAppContext) {
    crate::tests::init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(util::path!("/repo"), serde_json::json!({"README.md": ""}))
        .await;
    let project = Project::test(fs, [util::path!("/repo").as_ref()], cx).await;
    let (multi, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    cx.update(|window, cx| {
        let panel = multi
            .read(cx)
            .workspace()
            .read(cx)
            .panel::<MavenPanel>(cx)
            .expect("Maven command is available");
        assert!(panel.read(cx).icon(window, cx).is_none());
    });
}

#[gpui::test]
async fn maven_icon_ignores_fixtures_and_tracks_real_modules(cx: &mut TestAppContext) {
    use project::Fs as _;

    crate::tests::init_test(cx);
    let root = Path::new(util::path!("/repo"));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        root,
        serde_json::json!({
            "Cargo.toml": "",
            "crates": {"cli": {"tests": {"fixtures": {"app": {"pom.xml": "<project/>"}}}}},
            "tooling": {"fixtures": {"reports": {"pom.xml": "<project/>"}}},
            "examples": {"demo": {"pom.xml": "<project/>"}},
            "services": {"inventory": {"build.gradle.kts": ""}}
        }),
    )
    .await;
    let project = Project::test(fs.clone(), [root], cx).await;
    let (_, cx) = cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let check_icon = |visible, cx: &mut gpui::VisualTestContext| {
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("ICON-Maven").is_some(), visible);
    };
    check_icon(false, cx);
    let pom = root.join("services/inventory/pom.xml");
    fs.insert_file(&pom, b"<project/>".to_vec()).await;
    check_icon(true, cx);
    fs.remove_file(&pom, Default::default())
        .await
        .expect("remove POM");
    check_icon(false, cx);
}

#[gpui::test]
async fn pom_reload_button_tracks_discovery_and_exclusions(cx: &mut TestAppContext) {
    crate::tests::init_test(cx);
    let root = Path::new(util::path!("/repo"));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(root, serde_json::json!({"pom.xml": "<project/>"}))
        .await;
    let project = Project::test(fs, [root], cx).await;
    let (multi, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi.read_with(&*cx, |multi, _| multi.workspace().clone());
    let path = project.read_with(&*cx, |project, cx| {
        project
            .find_project_path(root.join("pom.xml"), cx)
            .expect("POM")
    });
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(path, None, true, window, cx)
        })
        .await
        .expect("open POM");
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(cx.debug_bounds("maven-reload-pom").is_some());
    cx.dispatch_action(ToggleFocus);
    cx.run_until_parked();
    for ignored in [true, false] {
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .project
                    .maven
                    .get_or_insert_default()
                    .ignored_projects = ignored.then(|| vec![root.to_owned()]);
            });
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("maven-reload-pom").is_some(), !ignored);
        let row = cx.debug_bounds("maven-tree-0").expect("root POM").center();
        cx.simulate_mouse_down(row, gpui::MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(row, gpui::MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            cx.debug_bounds("MENU_ITEM-Unignore project").is_some()
                || cx.debug_bounds("MENU_ITEM-取消忽略项目").is_some(),
            ignored
        );
        assert_eq!(
            cx.debug_bounds("MENU_ITEM-Sync project").is_some()
                || cx.debug_bounds("MENU_ITEM-同步项目").is_some(),
            !ignored
        );
        cx.simulate_click(gpui::point(px(90.), px(230.)), gpui::Modifiers::none());
        cx.run_until_parked();
        project.read_with(&*cx, |project, cx| {
            let store = project.maven_store().expect("store").read(cx);
            assert!(store.running().is_none());
            assert!(store.roots().all(|root| root.build.is_none()));
        });
    }
}

#[gpui::test]
async fn maven_toolbar_exposes_overflow_without_running_a_goal(cx: &mut TestAppContext) {
    crate::tests::init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        util::path!("/repo"),
        serde_json::json!({"pom.xml": "<project/>"}),
    )
    .await;
    let project = Project::test(fs, [util::path!("/repo").as_ref()], cx).await;
    let (multi, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi.read_with(&*cx, |multi, _| multi.workspace().clone());
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    let panel = workspace.update_in(cx, |workspace, window, cx| {
        workspace
            .focus_panel::<MavenPanel>(window, cx)
            .expect("Maven")
    });
    let dock = workspace.read_with(&*cx, |workspace, _| workspace.right_dock().clone());
    for width in [px(222.), px(300.), px(430.)] {
        dock.update(cx, |dock, cx| {
            assert!(dock.set_panel_size_state(
                &panel,
                workspace::dock::PanelSizeState {
                    size: Some(width),
                    flex: None
                },
                cx
            ));
        });
        cx.run_until_parked();
        let rail = cx
            .debug_bounds("right-tool-windows")
            .expect("right sidebar");
        if let Some(collapse) = cx.debug_bounds("ICON-ListCollapse") {
            assert!(
                collapse.right() < rail.left(),
                "clipped at {width:?}, {collapse:?} vs {rail:?}"
            );
            assert!(width >= px(300.));
        } else {
            let more = cx
                .debug_bounds("maven-more-actions")
                .expect("overflow button");
            assert!(more.right() < rail.left());
            cx.simulate_click(more.center(), gpui::Modifiers::none());
            for _ in 0..2 {
                cx.update(|window, cx| window.simulate_next_frame(cx));
                cx.run_until_parked();
            }
            assert!(cx.debug_bounds("MENU_ITEM-Collapse All").is_some());
            assert!(cx.debug_bounds("MENU_ITEM-Expand projects").is_some());
            cx.dispatch_action(menu::Cancel);
            cx.run_until_parked();
        }
        panel.read_with(&*cx, |panel, cx| assert!(!panel.busy(cx)));
    }
}

#[gpui::test]
async fn restoring_selecting_and_filling_a_goal_never_executes_maven(cx: &mut TestAppContext) {
    crate::tests::init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        util::path!("/repo"),
        serde_json::json!({
            "app": {"pom.xml": "<project/>"},
            "server": {"pom.xml": "<project/>"},
        }),
    )
    .await;
    let project = Project::test(fs, [util::path!("/repo").as_ref()], cx).await;
    let (multi, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi.read_with(&*cx, |multi, _| multi.workspace().clone());
    cx.simulate_resize(gpui::size(px(1440.), px(840.)));
    cx.simulate_accessibility_activation();
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    let maven = cx.debug_bounds("ICON-Maven").expect("Maven tool").center();
    assert!(maven.x > px(1400.) && maven.y < px(420.));
    cx.simulate_click(maven, gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(cx.debug_bounds("maven-sidebar-header").is_some());
    let check_toolbar = |cx: &mut gpui::VisualTestContext| {
        cx.update(|window, _| {
            let tree = window
                .debug_a11y_tree_json()
                .expect("toolbar accessibility");
            let tree: serde_json::Value = serde_json::from_str(&tree).expect("valid tree");
            let nodes = tree["nodes"].as_object().expect("nodes");
            for (role, title) in [("Toolbar", "Maven"), ("Button", ui::t("Hide Tool Window"))] {
                assert_eq!(
                    nodes
                        .values()
                        .filter(|node| {
                            node["aria"]["role"] == role && node["aria"]["label"] == title
                        })
                        .count(),
                    1,
                    "{role} {title}"
                );
            }
        });
    };
    check_toolbar(cx);
    let lifecycle = cx
        .debug_bounds("ICON-ListTodo")
        .expect("Lifecycle")
        .center();
    cx.simulate_click(lifecycle, gpui::Modifiers::none());
    cx.run_until_parked();
    check_toolbar(cx);
    workspace.read_with(&*cx, |workspace, cx| {
        let panel = workspace.panel::<MavenPanel>(cx).expect("panel");
        assert!(panel.read(cx).view == View::Lifecycle);
        assert!(!panel.read(cx).busy(cx));
    });
    cx.simulate_click(maven, gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(cx.debug_bounds("maven-sidebar-header").is_none());
    cx.dispatch_action(OpenDependencyAnalyzer);
    cx.run_until_parked();
    let panel = workspace
        .read_with(&*cx, |workspace, cx| workspace.panel::<MavenPanel>(cx))
        .expect("panel");
    panel.read_with(&*cx, |panel, cx| {
        assert!(panel.view == View::Analyzer);
        assert!(panel.store.read(cx).running().is_none());
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.close_panel::<MavenPanel>(window, cx)
    });
    cx.run_until_parked();
    cx.dispatch_action(ToggleFocus);
    cx.run_until_parked();
    let panel = workspace
        .read_with(&*cx, |workspace, cx| workspace.panel::<MavenPanel>(cx))
        .expect("Maven panel");
    panel.update_in(cx, |panel, window, cx| {
        assert!(panel.active);
        assert_eq!(panel.position(window, cx), DockPosition::Right);
        for position in [
            DockPosition::Left,
            DockPosition::Right,
            DockPosition::Bottom,
        ] {
            assert!(panel.position_is_valid(position));
        }
        assert_eq!(panel.icon(window, cx), Some(IconName::Maven));
        assert_eq!(panel.projects.len(), 2);
        let target = panel.projects.last().expect("second project").clone();
        panel.select_project(&target, window, cx);
        assert_eq!(panel.directory.as_ref(), Some(&target.directory));
        panel.show(View::Lifecycle, cx);
        panel.activate(0, window, cx);
        assert_eq!(
            panel.goals.as_ref().expect("goal editor").read(cx).text(cx),
            "clean"
        );
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("maven-sidebar-header").is_some());
    assert!(cx.debug_bounds("maven-project-tree").is_some());
    assert!(
        cx.debug_bounds("maven-goals")
            .expect("goal field")
            .size
            .width
            > px(100.)
    );
    for (sidebars, dock, expected) in [
        (false, None, DockPosition::Bottom),
        (
            false,
            Some(settings::DockPosition::Left),
            DockPosition::Left,
        ),
        (
            true,
            Some(settings::DockPosition::Bottom),
            DockPosition::Bottom,
        ),
        (true, None, DockPosition::Right),
    ] {
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                let tools = settings.workspace.tool_windows.get_or_insert_default();
                tools.sidebars = Some(sidebars);
                tools.maven_dock = dock;
            });
        });
        cx.run_until_parked();
        panel.update_in(cx, |panel, window, cx| {
            assert_eq!(panel.position(window, cx), expected);
            assert!(panel.active);
            assert!(panel.store.read(cx).running().is_none());
            assert_eq!(
                panel.goals.as_ref().expect("goal editor").read(cx).text(cx),
                "clean"
            );
        });
        assert_eq!(
            cx.debug_bounds("maven-project-column").is_some(),
            expected == DockPosition::Bottom
        );
    }
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.close_panel::<MavenPanel>(window, cx)
    });
    cx.simulate_resize(gpui::size(px(480.), px(600.)));
    workspace.update_in(cx, |workspace, window, cx| {
        workspace
            .focus_panel::<MavenPanel>(window, cx)
            .expect("restored panel");
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("maven-project-column").is_none());
    assert!(cx.debug_bounds("maven-goals").is_some());
    panel.update_in(cx, |panel, window, cx| {
        assert!(panel.store.read(cx).running().is_none());
        assert!(
            panel
                .store
                .read(cx)
                .roots()
                .all(|project| project.status == MavenStatus::Discovered
                    && project.console.is_empty())
        );
        let editor = panel.goals.as_ref().expect("goal editor");
        editor.update(cx, |editor, cx| {
            editor.set_text("--invalid-option", window, cx)
        });
        window.focus(&editor.focus_handle(cx), cx);
    });
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    panel.read_with(&*cx, |panel, cx| {
        assert!(panel.view == View::Console);
        assert!(!panel.busy(cx));
        let project = panel.current(cx).expect("selected project");
        assert!(matches!(project.status, MavenStatus::Failed(_)));
        assert!(!project.console.is_empty());
        assert!(
            project
                .console
                .iter()
                .all(|line| !line.contains("--invalid-option"))
        );
    });
}
