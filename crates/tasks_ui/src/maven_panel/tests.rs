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
        output_directory: None,
    }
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
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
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
        assert_eq!(panel.icon(window, cx), Some(IconName::Box));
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
    assert!(cx.debug_bounds("maven-project-column").is_some());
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
